//! The embedded OpenUI contract (GUI-02, ADR-005): `library.json`,
//! `prompt.md`, and `version.json` from `contracts/openui/`, parsed once
//! and cross-checked at load.
//!
//! Also home to (a) the small JSON Schema validator used for both action
//! args (`action.rs`) and component props, covering exactly the keyword
//! subset the exported registry uses (`type`, `enum`, `const`, `items`,
//! `properties`, `required`, `additionalProperties`, `propertyNames`,
//! string/array length and numeric bounds, `anyOf`/`allOf`/`oneOf`,
//! `$ref`), and (b) validation of complete OpenUI Lang responses
//! ([`OpenUiContract::validate_response`]) before persistence (GUI-06).

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use ishtar_core::{
    ExtractedColumn, ExtractedField, ExtractedForm, ExtractedTable, ResponseValidationError,
    ValidatedResponse,
};
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::error::ContractError;

/// The registry root component every response must start from.
pub const ROOT_COMPONENT: &str = "Stack";

/// Maximum accepted size of one OpenUI Lang response, in bytes.
pub const MAX_RESPONSE_BYTES: usize = 256 * 1024;
/// Maximum syntactic nesting depth of a Lang response (arrays, objects,
/// and component/action calls). Keeps the parser and evaluator bounded
/// on pathological model output.
pub const MAX_RESPONSE_DEPTH: usize = 32;
/// Maximum number of statements in one Lang response.
pub const MAX_RESPONSE_STATEMENTS: usize = 1000;
/// Depth cap for evaluation, which also expands variable references.
const MAX_EVAL_DEPTH: usize = 64;
/// Depth cap inside the schema validator (schema `$ref` chains follow
/// the already depth-capped instance; this guards the schema side).
const MAX_SCHEMA_DEPTH: usize = 100;

/// Positional prop order per component, mirroring the zod object key
/// order in `apps/web/src/features/openui/components/*.tsx` (OpenUI Lang
/// arguments are positional; see `prompt.md`). A load-time drift check
/// asserts these exactly match the prop sets in `library.json`; if the
/// registry gains a prop, this table and the TypeScript schemas change
/// together (with a `REGISTRY_VERSION` bump).
const COMPONENT_PROPS: &[(&str, &[&str])] = &[
    ("Stack", &["children", "gap"]),
    ("Grid", &["children", "columns", "gap"]),
    ("Card", &["children", "title", "description"]),
    ("Text", &["text", "as", "tone"]),
    ("Metric", &["label", "value", "delta", "trend"]),
    ("DataTable", &["id", "columns", "rows", "actions"]),
    ("Chart", &["kind", "x", "series", "height"]),
    ("Form", &["id", "fields", "submitAction"]),
    ("Button", &["label", "action", "variant"]),
    ("Badge", &["label", "tone"]),
    ("Progress", &["value", "max", "label"]),
    ("Tabs", &["tabs"]),
    ("Callout", &["tone", "title", "text"]),
];

/// Positional parameter order per action, mirroring `actions.ts` and the
/// `@Action(...)` signatures in `prompt.md`. Drift-checked against
/// `library.json` at load, like [`COMPONENT_PROPS`].
const ACTION_PARAMS: &[(&str, &[&str])] = &[
    ("FilterTable", &["tableId", "column", "value"]),
    ("RefreshData", &["queryId"]),
    ("ExportTable", &["tableId", "filename"]),
    ("SubmitForm", &["formId", "values"]),
];

/// The committed `contracts/openui/library.json`, embedded at compile
/// time. The relative path is from `crates/ishtar-openui/src/`.
const LIBRARY_JSON: &str = include_str!("../../../contracts/openui/library.json");
const PROMPT_MD: &str = include_str!("../../../contracts/openui/prompt.md");
const VERSION_JSON: &str = include_str!("../../../contracts/openui/version.json");

/// `contracts/openui/version.json`: package and registry versioning.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct RegistryVersion {
    pub package: String,
    pub version: String,
    pub registry_version: String,
    pub hash: String,
    pub generated_at: String,
}

/// Parsed `library.json`: the full exported JSON Schema plus its
/// `registry_hash`. Component schemas live under `$defs[name]`, action
/// params schemas under `actions[name].params`, and the wrapper shapes
/// `{type, params}` for actions under `$defs[name]` too.
#[derive(Clone, Debug)]
pub struct LibrarySpec {
    raw: Value,
    registry_hash: String,
}

impl LibrarySpec {
    pub fn from_value(raw: Value) -> Result<Self, ContractError> {
        let registry_hash = raw
            .get("registry_hash")
            .and_then(Value::as_str)
            .ok_or(ContractError::MissingField {
                file: "library.json",
                field: "registry_hash",
            })?
            .to_owned();
        Ok(Self { raw, registry_hash })
    }

    pub fn raw(&self) -> &Value {
        &self.raw
    }

    pub fn registry_hash(&self) -> &str {
        &self.registry_hash
    }

    /// Registered component names (the top-level `properties` keys),
    /// sorted for determinism.
    pub fn component_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .raw
            .get("properties")
            .and_then(Value::as_object)
            .map(|props| props.keys().cloned().collect())
            .unwrap_or_default();
        names.sort();
        names
    }

    /// Registered backend action names, sorted for determinism.
    pub fn action_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .raw
            .get("actions")
            .and_then(Value::as_object)
            .map(|actions| actions.keys().cloned().collect())
            .unwrap_or_default();
        names.sort();
        names
    }

    pub fn has_component(&self, name: &str) -> bool {
        self.raw
            .get("properties")
            .and_then(Value::as_object)
            .is_some_and(|props| props.contains_key(name))
    }

    pub fn has_action(&self, name: &str) -> bool {
        self.raw
            .get("actions")
            .and_then(Value::as_object)
            .is_some_and(|actions| actions.contains_key(name))
    }

    /// The props schema (`$defs[name]`) for a component.
    pub fn component_schema(&self, name: &str) -> Option<&Value> {
        self.raw.get("$defs").and_then(|defs| defs.get(name))
    }

    /// The params schema (`actions[name].params`) for a backend action.
    pub fn action_params_schema(&self, name: &str) -> Option<&Value> {
        self.raw
            .get("actions")
            .and_then(|actions| actions.get(name))
            .and_then(|action| action.get("params"))
    }

    /// The `{type, params}` wrapper schema (`$defs[name]`) for an action,
    /// matching how a Lang `@Name(...)` step evaluates.
    pub fn action_schema(&self, name: &str) -> Option<&Value> {
        self.raw.get("$defs").and_then(|defs| defs.get(name))
    }

    fn prop_order(&self, component: &str) -> Option<&'static [&'static str]> {
        COMPONENT_PROPS
            .iter()
            .find(|(name, _)| *name == component)
            .map(|(_, props)| *props)
    }

    fn action_param_order(&self, action: &str) -> Option<&'static [&'static str]> {
        ACTION_PARAMS
            .iter()
            .find(|(name, _)| *name == action)
            .map(|(_, params)| *params)
    }
}

/// The OpenUI generation contract embedded from `contracts/openui/`
/// (plan GUI-02 "Contract loading").
#[derive(Clone, Debug)]
pub struct OpenUiContract {
    pub library: LibrarySpec,
    pub prompt: &'static str,
    pub version: RegistryVersion,
}

impl OpenUiContract {
    /// The compile-time embedded contract. Parsing cannot fail for the
    /// committed files (tests pin that), so a failure here is a build
    /// break, surfaced on first use.
    pub fn embedded() -> &'static Self {
        static CONTRACT: OnceLock<OpenUiContract> = OnceLock::new();
        CONTRACT.get_or_init(|| {
            Self::from_parts(LIBRARY_JSON, PROMPT_MD, VERSION_JSON)
                .expect("embedded OpenUI contract must parse and be consistent")
        })
    }

    /// Load a contract from explicit parts (tests, and the embedded
    /// loader). Cross-checks the library/version hashes and the
    /// positional-order tables against the registry in `library_json`.
    pub fn from_parts(
        library_json: &str,
        prompt: &'static str,
        version_json: &str,
    ) -> Result<Self, ContractError> {
        let raw: Value =
            serde_json::from_str(library_json).map_err(|e| ContractError::InvalidJson {
                file: "library.json",
                message: e.to_string(),
            })?;
        let version: RegistryVersion =
            serde_json::from_str(version_json).map_err(|e| ContractError::InvalidJson {
                file: "version.json",
                message: e.to_string(),
            })?;
        let library = LibrarySpec::from_value(raw)?;
        if library.registry_hash != version.hash {
            return Err(ContractError::HashMismatch {
                library_hash: library.registry_hash.clone(),
                version_hash: version.hash.clone(),
            });
        }
        check_registry_drift(&library)?;
        Ok(Self {
            library,
            prompt,
            version,
        })
    }

    /// The embedded registry hash (`sha256:<hex>`).
    pub fn registry_hash(&self) -> &str {
        &self.version.hash
    }

    /// Validate a complete model-generated OpenUI Lang response against
    /// the registry before persistence: the source must parse, define a
    /// `root` Stack call, use only registered components and actions,
    /// satisfy every component's prop schema, reference only defined
    /// variables, and leave no variable unreachable from `root`.
    /// Malformed model output is a typed
    /// [`ResponseValidationError`], never a panic.
    pub fn validate_response(
        &self,
        source: &str,
    ) -> Result<ValidatedResponse, ResponseValidationError> {
        if source.len() > MAX_RESPONSE_BYTES {
            return Err(ResponseValidationError::TooLarge {
                limit_bytes: MAX_RESPONSE_BYTES,
                actual_bytes: source.len(),
            });
        }
        let statements = Parser::new(source).parse_program()?;
        let mut by_name: HashMap<&str, &Expr> = HashMap::new();
        let mut definition_order: Vec<&str> = Vec::new();
        for statement in &statements {
            if by_name.contains_key(statement.name.as_str()) {
                return Err(ResponseValidationError::DuplicateVariable {
                    name: statement.name.clone(),
                });
            }
            definition_order.push(&statement.name);
            by_name.insert(&statement.name, &statement.expr);
        }
        let root_expr = by_name
            .get("root")
            .copied()
            .ok_or(ResponseValidationError::MissingRoot)?;
        match root_expr {
            Expr::Component { name, .. } if name == ROOT_COMPONENT => {}
            _ => {
                return Err(ResponseValidationError::InvalidRoot {
                    message: format!("root must be a {ROOT_COMPONENT}(...) call"),
                });
            }
        }
        let mut evaluator = Evaluator {
            contract: self,
            statements: &by_name,
            memo: HashMap::new(),
            resolving: vec!["root".to_owned()],
            reachable: HashSet::from(["root".to_owned()]),
        };
        evaluator.eval(root_expr, "$.root", 0)?;
        for name in definition_order {
            if !evaluator.reachable.contains(name) {
                return Err(ResponseValidationError::UnreachableVariable {
                    name: name.to_owned(),
                });
            }
        }
        Ok(ValidatedResponse {
            source: source.to_owned(),
            registry_hash: self.version.hash.clone(),
        })
    }

    /// Extract every `DataTable` definition from a generated response
    /// (GUI-04): parse the source, evaluate each statement leniently,
    /// and collect props objects shaped like tables wherever they
    /// appear in the evaluated trees. Unparsable source or a statement
    /// that fails evaluation simply contributes nothing.
    pub fn extract_tables(&self, source: &str) -> Vec<ExtractedTable> {
        let (tables, _) = self.extract_definitions(source);
        tables
    }

    /// Extract every `Form` definition from a generated response
    /// (GUI-04); same lenient contract as [`Self::extract_tables`].
    pub fn extract_forms(&self, source: &str) -> Vec<ExtractedForm> {
        let (_, forms) = self.extract_definitions(source);
        forms
    }

    fn extract_definitions(&self, source: &str) -> (Vec<ExtractedTable>, Vec<ExtractedForm>) {
        let Ok(statements) = Parser::new(source).parse_program() else {
            return (Vec::new(), Vec::new());
        };
        let mut by_name: HashMap<&str, &Expr> = HashMap::new();
        for statement in &statements {
            by_name
                .entry(statement.name.as_str())
                .or_insert(&statement.expr);
        }
        let mut tables: Vec<ExtractedTable> = Vec::new();
        let mut forms: Vec<ExtractedForm> = Vec::new();
        for statement in &statements {
            let mut evaluator = Evaluator {
                contract: self,
                statements: &by_name,
                memo: HashMap::new(),
                resolving: vec![statement.name.clone()],
                reachable: HashSet::from([statement.name.clone()]),
            };
            if let Ok(value) = evaluator.eval(&statement.expr, "$", 0) {
                collect_definitions(&value, &mut tables, &mut forms);
            }
        }
        (tables, forms)
    }
}

/// Walk one evaluated tree collecting DataTable/Form props objects.
fn collect_definitions(
    value: &Value,
    tables: &mut Vec<ExtractedTable>,
    forms: &mut Vec<ExtractedForm>,
) {
    match value {
        Value::Object(object) => {
            if let Some(table) = as_extracted_table(object)
                && !tables.iter().any(|existing| existing.id == table.id)
            {
                tables.push(table);
            }
            if let Some(form) = as_extracted_form(object)
                && !forms.iter().any(|existing| existing.id == form.id)
            {
                forms.push(form);
            }
            for child in object.values() {
                collect_definitions(child, tables, forms);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_definitions(item, tables, forms);
            }
        }
        _ => {}
    }
}

/// A props object shaped like a `DataTable`: string `id`, non-empty
/// `columns` of `{key, label}`, and a `rows` array.
fn as_extracted_table(object: &Map<String, Value>) -> Option<ExtractedTable> {
    let id = object.get("id")?.as_str()?.to_owned();
    let columns_value = object.get("columns")?.as_array()?;
    if columns_value.is_empty() {
        return None;
    }
    let rows = object.get("rows")?.as_array()?.clone();
    let mut columns = Vec::with_capacity(columns_value.len());
    for column in columns_value {
        let column_object = column.as_object()?;
        let key = column_object.get("key")?.as_str()?.to_owned();
        let label = column_object
            .get("label")
            .and_then(Value::as_str)
            .unwrap_or(&key)
            .to_owned();
        columns.push(ExtractedColumn { key, label });
    }
    Some(ExtractedTable { id, columns, rows })
}

/// A props object shaped like a `Form`: string `id` and a non-empty
/// `fields` array of `{name, kind?, required?}`.
fn as_extracted_form(object: &Map<String, Value>) -> Option<ExtractedForm> {
    let id = object.get("id")?.as_str()?.to_owned();
    let fields_value = object.get("fields")?.as_array()?;
    if fields_value.is_empty() {
        return None;
    }
    let mut fields = Vec::with_capacity(fields_value.len());
    for field in fields_value {
        let field_object = field.as_object()?;
        let name = field_object.get("name")?.as_str()?.to_owned();
        fields.push(ExtractedField {
            name,
            kind: field_object
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("text")
                .to_owned(),
            required: field_object
                .get("required")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        });
    }
    Some(ExtractedForm { id, fields })
}

fn check_registry_drift(library: &LibrarySpec) -> Result<(), ContractError> {
    fn property_names(schema: Option<&Value>) -> HashSet<String> {
        schema
            .and_then(|s| s.get("properties"))
            .and_then(Value::as_object)
            .map(|props| props.keys().cloned().collect())
            .unwrap_or_default()
    }
    fn drift(message: String) -> ContractError {
        ContractError::RegistryDrift { message }
    }

    let components = library.component_names();
    if !components.iter().any(|name| name == ROOT_COMPONENT) {
        return Err(drift(format!(
            "root component {ROOT_COMPONENT} is not registered"
        )));
    }
    for registered in &components {
        if !COMPONENT_PROPS.iter().any(|(name, _)| name == registered) {
            return Err(drift(format!(
                "component {registered} has no positional prop order table entry"
            )));
        }
    }
    for (name, props) in COMPONENT_PROPS {
        let expected: HashSet<String> = props.iter().map(|p| (*p).to_owned()).collect();
        let actual = property_names(library.component_schema(name));
        if actual != expected {
            return Err(drift(format!(
                "component {name} props in library.json ({actual:?}) do not match the positional order table ({expected:?})"
            )));
        }
    }
    let actions = library.action_names();
    for registered in &actions {
        if !ACTION_PARAMS.iter().any(|(name, _)| name == registered) {
            return Err(drift(format!(
                "action {registered} has no positional param order table entry"
            )));
        }
    }
    for (name, params) in ACTION_PARAMS {
        if !actions.iter().any(|a| a == name) {
            return Err(drift(format!("action {name} is not registered")));
        }
        let expected: HashSet<String> = params.iter().map(|p| (*p).to_owned()).collect();
        let actual = property_names(library.action_params_schema(name));
        if actual != expected {
            return Err(drift(format!(
                "action {name} params in library.json ({actual:?}) do not match the positional order table ({expected:?})"
            )));
        }
        if library.action_schema(name).is_none() {
            return Err(drift(format!(
                "action {name} has no wrapper schema in $defs"
            )));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------
// JSON Schema subset validator
// ---------------------------------------------------------------------

/// A schema failure located at a JSON-path-style path (`$.field[0]`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SchemaIssue {
    pub(crate) path: String,
    pub(crate) message: String,
}

fn issue(path: impl Into<String>, message: impl Into<String>) -> SchemaIssue {
    SchemaIssue {
        path: path.into(),
        message: message.into(),
    }
}

/// Equality for `enum`/`const`: numbers compare by value across int and
/// float representations, everything else structurally.
fn json_equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => match (x.as_f64(), y.as_f64()) {
            (Some(x), Some(y)) => x == y,
            _ => x == y,
        },
        _ => a == b,
    }
}

fn type_matches(kind: &str, instance: &Value) -> bool {
    match kind {
        "null" => instance.is_null(),
        "boolean" => instance.is_boolean(),
        "string" => instance.is_string(),
        "number" => instance.is_number(),
        "integer" => match instance {
            Value::Number(n) => {
                n.as_i64().is_some()
                    || n.as_u64().is_some()
                    || n.as_f64()
                        .is_some_and(|f| f.fract() == 0.0 && f.is_finite())
            }
            _ => false,
        },
        "object" => instance.is_object(),
        "array" => instance.is_array(),
        _ => false,
    }
}

/// Resolve a local JSON pointer reference (`#/$defs/Name`, `#/actions/x`)
/// against the contract root.
fn resolve_ref<'a>(root: &'a Value, reference: &str) -> Option<&'a Value> {
    let pointer = reference.strip_prefix('#')?;
    if pointer.is_empty() {
        return Some(root);
    }
    let mut current = root;
    for segment in pointer.strip_prefix('/')?.split('/') {
        let key = segment.replace("~1", "/").replace("~0", "~");
        current = current.get(key.as_str())?;
    }
    Some(current)
}

/// Validate `instance` against `schema`, reporting the first failure.
/// `path` is the location of `instance` relative to the caller's root
/// (e.g. `$` for action args, `$.root.children[0]` for a component).
pub(crate) fn validate_schema(
    root: &Value,
    schema: &Value,
    instance: &Value,
    path: &str,
    depth: usize,
) -> Result<(), SchemaIssue> {
    if depth > MAX_SCHEMA_DEPTH {
        return Err(issue(path, "schema validation too deep"));
    }
    // Boolean schemas: `true` accepts everything, `false` nothing.
    match schema {
        Value::Bool(true) => return Ok(()),
        Value::Bool(false) => return Err(issue(path, "value is not allowed here")),
        _ => {}
    }
    let Some(schema_obj) = schema.as_object() else {
        return Ok(());
    };

    if let Some(reference) = schema_obj.get("$ref").and_then(Value::as_str) {
        let target = resolve_ref(root, reference)
            .ok_or_else(|| issue(path, format!("unresolvable $ref {reference}")))?;
        validate_schema(root, target, instance, path, depth + 1)?;
    }

    if let Some(expected) = schema_obj.get("const")
        && !json_equal(expected, instance)
    {
        return Err(issue(
            path,
            format!("expected constant {}, got {instance}", expected),
        ));
    }
    if let Some(allowed) = schema_obj.get("enum").and_then(Value::as_array)
        && !allowed
            .iter()
            .any(|candidate| json_equal(candidate, instance))
    {
        return Err(issue(
            path,
            format!("value {instance} is not one of the allowed values"),
        ));
    }
    if let Some(kind) = schema_obj.get("type") {
        let kinds: Vec<&str> = match kind {
            Value::String(s) => vec![s.as_str()],
            Value::Array(list) => list.iter().filter_map(Value::as_str).collect(),
            _ => Vec::new(),
        };
        if !kinds.is_empty() && !kinds.iter().any(|k| type_matches(k, instance)) {
            return Err(issue(
                path,
                format!("expected type {}, got {instance}", kinds.join(" | ")),
            ));
        }
    }

    if let Some(object) = instance.as_object() {
        validate_object(root, schema_obj, object, path, depth)?;
    }
    if let Some(array) = instance.as_array() {
        validate_array(root, schema_obj, array, path, depth)?;
    }
    if let Some(text) = instance.as_str() {
        validate_string(schema_obj, text, path)?;
    }
    if instance.is_number() {
        validate_number(schema_obj, instance, path)?;
    }

    if let Some(any_of) = schema_obj.get("anyOf").and_then(Value::as_array)
        && !any_of.is_empty()
        && !any_of
            .iter()
            .any(|sub| validate_schema(root, sub, instance, path, depth + 1).is_ok())
    {
        return Err(issue(
            path,
            "value does not match any of the allowed schemas",
        ));
    }
    if let Some(all_of) = schema_obj.get("allOf").and_then(Value::as_array) {
        for sub in all_of {
            validate_schema(root, sub, instance, path, depth + 1)?;
        }
    }
    if let Some(one_of) = schema_obj.get("oneOf").and_then(Value::as_array) {
        let matches = one_of
            .iter()
            .filter(|sub| validate_schema(root, sub, instance, path, depth + 1).is_ok())
            .count();
        if matches != 1 {
            return Err(issue(
                path,
                format!("value must match exactly one schema, matched {matches}"),
            ));
        }
    }
    if let Some(not) = schema_obj.get("not")
        && validate_schema(root, not, instance, path, depth + 1).is_ok()
    {
        return Err(issue(path, "value matches a forbidden schema"));
    }
    Ok(())
}

fn validate_object(
    root: &Value,
    schema_obj: &Map<String, Value>,
    object: &Map<String, Value>,
    path: &str,
    depth: usize,
) -> Result<(), SchemaIssue> {
    let properties = schema_obj.get("properties").and_then(Value::as_object);
    if let Some(required) = schema_obj.get("required").and_then(Value::as_array) {
        for field in required.iter().filter_map(Value::as_str) {
            if !object.contains_key(field) {
                return Err(issue(
                    format!("{path}.{field}"),
                    format!("missing required property '{field}'"),
                ));
            }
        }
    }
    if let Some(property_names) = schema_obj.get("propertyNames") {
        for key in object.keys() {
            validate_schema(
                root,
                property_names,
                &Value::String(key.clone()),
                &format!("{path}.{key}"),
                depth + 1,
            )?;
        }
    }
    let additional = schema_obj.get("additionalProperties");
    for (key, value) in object {
        let field_path = format!("{path}.{key}");
        match properties.and_then(|props| props.get(key)) {
            Some(sub_schema) => validate_schema(root, sub_schema, value, &field_path, depth + 1)?,
            None => match additional {
                Some(Value::Bool(false)) => {
                    return Err(issue(
                        field_path,
                        format!("additional property '{key}' is not allowed"),
                    ));
                }
                Some(sub_schema @ Value::Object(_)) | Some(sub_schema @ Value::Bool(true))
                    if !matches!(sub_schema, Value::Bool(true)) =>
                {
                    validate_schema(root, sub_schema, value, &field_path, depth + 1)?;
                }
                _ => {}
            },
        }
    }
    Ok(())
}

fn validate_array(
    root: &Value,
    schema_obj: &Map<String, Value>,
    array: &[Value],
    path: &str,
    depth: usize,
) -> Result<(), SchemaIssue> {
    if let Some(min) = schema_obj.get("minItems").and_then(Value::as_u64)
        && (array.len() as u64) < min
    {
        return Err(issue(path, format!("array has fewer than {min} items")));
    }
    if let Some(max) = schema_obj.get("maxItems").and_then(Value::as_u64)
        && (array.len() as u64) > max
    {
        return Err(issue(path, format!("array has more than {max} items")));
    }
    if let Some(items) = schema_obj.get("items") {
        for (index, item) in array.iter().enumerate() {
            validate_schema(root, items, item, &format!("{path}[{index}]"), depth + 1)?;
        }
    }
    Ok(())
}

fn validate_string(
    schema_obj: &Map<String, Value>,
    text: &str,
    path: &str,
) -> Result<(), SchemaIssue> {
    let length = text.chars().count() as u64;
    if let Some(min) = schema_obj.get("minLength").and_then(Value::as_u64)
        && length < min
    {
        return Err(issue(
            path,
            format!("string is shorter than {min} characters"),
        ));
    }
    if let Some(max) = schema_obj.get("maxLength").and_then(Value::as_u64)
        && length > max
    {
        return Err(issue(
            path,
            format!("string is longer than {max} characters"),
        ));
    }
    Ok(())
}

fn validate_number(
    schema_obj: &Map<String, Value>,
    instance: &Value,
    path: &str,
) -> Result<(), SchemaIssue> {
    let Some(value) = instance.as_f64() else {
        return Ok(());
    };
    let bound = |keywords: &[&str]| -> Option<f64> {
        keywords
            .iter()
            .find_map(|keyword| schema_obj.get(*keyword).and_then(Value::as_f64))
    };
    if let Some(min) = bound(&["minimum"]) {
        let exclusive = matches!(schema_obj.get("exclusiveMinimum"), Some(Value::Bool(true)));
        if value < min || (exclusive && value == min) {
            return Err(issue(
                path,
                format!("number {value} is below minimum {min}"),
            ));
        }
    }
    if let Some(max) = bound(&["maximum"]) {
        let exclusive = matches!(schema_obj.get("exclusiveMaximum"), Some(Value::Bool(true)));
        if value > max || (exclusive && value == max) {
            return Err(issue(path, format!("number {value} exceeds maximum {max}")));
        }
    }
    // Draft 2020-12 numeric exclusive bounds (as exported for
    // `z.number().positive()`).
    if let Some(min) = schema_obj.get("exclusiveMinimum").and_then(Value::as_f64)
        && value <= min
    {
        return Err(issue(
            path,
            format!("number {value} must be greater than {min}"),
        ));
    }
    if let Some(max) = schema_obj.get("exclusiveMaximum").and_then(Value::as_f64)
        && value >= max
    {
        return Err(issue(
            path,
            format!("number {value} must be less than {max}"),
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------
// OpenUI Lang parser + evaluator
// ---------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
enum Expr {
    Literal(Value),
    Array(Vec<Expr>),
    Object(Vec<(String, Expr)>),
    Ref(String),
    Component { name: String, args: Vec<Expr> },
    ActionCall { name: String, args: Vec<Expr> },
}

#[derive(Clone, Debug)]
struct Statement {
    name: String,
    expr: Expr,
}

fn malformed(message: String) -> ResponseValidationError {
    ResponseValidationError::Malformed { message }
}

/// Recursive-descent parser for the OpenUI Lang subset the registry
/// prompt emits: one `name = Expression` statement per definition,
/// expressions covering literals, arrays, objects, variable references,
/// component calls, and `@Action(...)` steps. Anything else (prose,
/// markdown fences, HTML markup outside strings) is a typed parse error.
struct Parser {
    chars: Vec<char>,
    pos: usize,
}

impl Parser {
    fn new(source: &str) -> Self {
        Self {
            chars: source.chars().collect(),
            pos: 0,
        }
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn bump(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += 1;
        Some(ch)
    }

    fn offset(&self) -> usize {
        self.pos
    }

    fn skip_ws(&mut self) {
        while self.peek().is_some_and(char::is_whitespace) {
            self.pos += 1;
        }
    }

    fn expect(&mut self, expected: char) -> Result<(), ResponseValidationError> {
        match self.bump() {
            Some(actual) if actual == expected => Ok(()),
            Some(actual) => Err(malformed(format!(
                "expected '{expected}' but found '{actual}' at offset {}",
                self.offset() - 1
            ))),
            None => Err(malformed(format!(
                "expected '{expected}' but reached end of input at offset {}",
                self.offset()
            ))),
        }
    }

    fn parse_program(&mut self) -> Result<Vec<Statement>, ResponseValidationError> {
        let mut statements = Vec::new();
        loop {
            self.skip_ws();
            if self.peek().is_none() {
                return Ok(statements);
            }
            if statements.len() >= MAX_RESPONSE_STATEMENTS {
                return Err(malformed(format!(
                    "too many statements (limit {MAX_RESPONSE_STATEMENTS})"
                )));
            }
            let name = self.parse_ident("a variable name")?;
            self.skip_ws();
            self.expect('=')?;
            let expr = self.parse_expr(0)?;
            statements.push(Statement { name, expr });
            self.skip_ws();
            if self.peek() == Some(';') {
                self.pos += 1;
            }
        }
    }

    fn parse_ident(&mut self, what: &str) -> Result<String, ResponseValidationError> {
        let start = self.pos;
        match self.peek() {
            Some(ch) if ch.is_ascii_alphabetic() || ch == '_' => self.pos += 1,
            Some(ch) => {
                return Err(malformed(format!(
                    "expected {what} but found '{ch}' at offset {start}"
                )));
            }
            None => {
                return Err(malformed(format!(
                    "expected {what} but reached end of input at offset {start}"
                )));
            }
        }
        while self
            .peek()
            .is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '_')
        {
            self.pos += 1;
        }
        Ok(self.chars[start..self.pos].iter().collect())
    }

    fn parse_expr(&mut self, depth: usize) -> Result<Expr, ResponseValidationError> {
        if depth > MAX_RESPONSE_DEPTH {
            return Err(ResponseValidationError::TooDeep {
                path: "$".to_owned(),
            });
        }
        self.skip_ws();
        match self.peek() {
            Some('"') => Ok(Expr::Literal(Value::String(self.parse_string()?))),
            Some('[') => {
                self.pos += 1;
                let mut items = Vec::new();
                self.skip_ws();
                if self.peek() == Some(']') {
                    self.pos += 1;
                    return Ok(Expr::Array(items));
                }
                loop {
                    items.push(self.parse_expr(depth + 1)?);
                    self.skip_ws();
                    match self.bump() {
                        Some(',') => {
                            self.skip_ws();
                            if self.peek() == Some(']') {
                                self.pos += 1;
                                break;
                            }
                        }
                        Some(']') => break,
                        Some(other) => {
                            return Err(malformed(format!(
                                "expected ',' or ']' in array but found '{other}' at offset {}",
                                self.offset() - 1
                            )));
                        }
                        None => return Err(malformed("unterminated array".to_owned())),
                    }
                }
                Ok(Expr::Array(items))
            }
            Some('{') => {
                self.pos += 1;
                let mut entries = Vec::new();
                self.skip_ws();
                if self.peek() == Some('}') {
                    self.pos += 1;
                    return Ok(Expr::Object(entries));
                }
                loop {
                    self.skip_ws();
                    let key = match self.peek() {
                        Some('"') => self.parse_string()?,
                        _ => self.parse_ident("an object key")?,
                    };
                    self.skip_ws();
                    self.expect(':')?;
                    let value = self.parse_expr(depth + 1)?;
                    entries.push((key, value));
                    self.skip_ws();
                    match self.bump() {
                        Some(',') => {
                            self.skip_ws();
                            if self.peek() == Some('}') {
                                self.pos += 1;
                                break;
                            }
                        }
                        Some('}') => break,
                        Some(other) => {
                            return Err(malformed(format!(
                                "expected ',' or '}}' in object but found '{other}' at offset {}",
                                self.offset() - 1
                            )));
                        }
                        None => return Err(malformed("unterminated object".to_owned())),
                    }
                }
                Ok(Expr::Object(entries))
            }
            Some('@') => {
                self.pos += 1;
                let name = self.parse_ident("an action name after '@'")?;
                self.skip_ws();
                let args = self.parse_call_args(depth)?;
                Ok(Expr::ActionCall { name, args })
            }
            Some(ch) if ch.is_ascii_digit() || ch == '-' => self.parse_number(),
            Some(ch) if ch.is_ascii_alphabetic() || ch == '_' => {
                let ident = self.parse_ident("an expression")?;
                self.skip_ws();
                if self.peek() == Some('(') {
                    let args = self.parse_call_args(depth)?;
                    Ok(Expr::Component { name: ident, args })
                } else {
                    Ok(match ident.as_str() {
                        "true" => Expr::Literal(Value::Bool(true)),
                        "false" => Expr::Literal(Value::Bool(false)),
                        "null" => Expr::Literal(Value::Null),
                        _ => Expr::Ref(ident),
                    })
                }
            }
            Some(ch) => Err(malformed(format!(
                "unexpected character '{ch}' at offset {}",
                self.offset()
            ))),
            None => Err(malformed(format!(
                "expected an expression but reached end of input at offset {}",
                self.offset()
            ))),
        }
    }

    fn parse_call_args(&mut self, depth: usize) -> Result<Vec<Expr>, ResponseValidationError> {
        self.expect('(')?;
        let mut args = Vec::new();
        self.skip_ws();
        if self.peek() == Some(')') {
            self.pos += 1;
            return Ok(args);
        }
        loop {
            args.push(self.parse_expr(depth + 1)?);
            self.skip_ws();
            match self.bump() {
                Some(',') => {
                    self.skip_ws();
                    if self.peek() == Some(')') {
                        self.pos += 1;
                        break;
                    }
                }
                Some(')') => break,
                Some(other) => {
                    return Err(malformed(format!(
                        "expected ',' or ')' in call arguments but found '{other}' at offset {}",
                        self.offset() - 1
                    )));
                }
                None => return Err(malformed("unterminated call arguments".to_owned())),
            }
        }
        Ok(args)
    }

    fn parse_number(&mut self) -> Result<Expr, ResponseValidationError> {
        let start = self.pos;
        while self
            .peek()
            .is_some_and(|ch| ch.is_ascii_digit() || matches!(ch, '-' | '+' | '.' | 'e' | 'E'))
        {
            self.pos += 1;
        }
        let token: String = self.chars[start..self.pos].iter().collect();
        match serde_json::from_str::<Value>(&token) {
            Ok(value @ Value::Number(_)) => Ok(Expr::Literal(value)),
            _ => Err(malformed(format!(
                "invalid number '{token}' at offset {start}"
            ))),
        }
    }

    fn parse_string(&mut self) -> Result<String, ResponseValidationError> {
        let start = self.pos;
        self.expect('"')?;
        let mut out = String::new();
        loop {
            match self.bump() {
                Some('"') => return Ok(out),
                Some('\\') => {
                    let esc = self.bump().ok_or_else(|| {
                        malformed(format!("unterminated string at offset {start}"))
                    })?;
                    match esc {
                        '"' => out.push('"'),
                        '\\' => out.push('\\'),
                        '/' => out.push('/'),
                        'b' => out.push('\u{0008}'),
                        'f' => out.push('\u{000C}'),
                        'n' => out.push('\n'),
                        'r' => out.push('\r'),
                        't' => out.push('\t'),
                        'u' => out.push(self.parse_unicode_escape(start)?),
                        other => {
                            return Err(malformed(format!(
                                "invalid escape '\\{other}' in string at offset {}",
                                self.offset() - 1
                            )));
                        }
                    }
                }
                Some(ch) if ch < ' ' => {
                    return Err(malformed(format!(
                        "unescaped control character in string at offset {}",
                        self.offset() - 1
                    )));
                }
                Some(ch) => out.push(ch),
                None => {
                    return Err(malformed(format!("unterminated string at offset {start}")));
                }
            }
        }
    }

    fn parse_hex4(&mut self, string_start: usize) -> Result<u32, ResponseValidationError> {
        let mut value: u32 = 0;
        for _ in 0..4 {
            let ch = self.bump().ok_or_else(|| {
                malformed(format!("unterminated string at offset {string_start}"))
            })?;
            let digit = ch.to_digit(16).ok_or_else(|| {
                malformed(format!(
                    "invalid unicode escape in string at offset {}",
                    self.offset() - 1
                ))
            })?;
            value = value * 16 + digit;
        }
        Ok(value)
    }

    fn parse_unicode_escape(
        &mut self,
        string_start: usize,
    ) -> Result<char, ResponseValidationError> {
        let first = self.parse_hex4(string_start)?;
        if (0xD800..0xDC00).contains(&first) {
            // High surrogate: a following \uDC00..\uDFFF completes the pair.
            if self.peek() == Some('\\') && self.chars.get(self.pos + 1) == Some(&'u') {
                self.pos += 2;
                let second = self.parse_hex4(string_start)?;
                if (0xDC00..0xE000).contains(&second) {
                    let combined = 0x10000 + ((first - 0xD800) << 10) + (second - 0xDC00);
                    return char::from_u32(combined).ok_or_else(|| {
                        malformed(format!(
                            "invalid unicode escape in string at offset {string_start}"
                        ))
                    });
                }
            }
            return Err(malformed(format!(
                "unpaired surrogate in unicode escape at offset {string_start}"
            )));
        }
        char::from_u32(first).ok_or_else(|| {
            malformed(format!(
                "invalid unicode escape in string at offset {string_start}"
            ))
        })
    }
}

/// Evaluates Lang expressions to JSON values so component props and
/// action steps can be checked with the schema validator. Component
/// calls evaluate to their props object; `@Action(...)` steps evaluate
/// to the `{type, params}` wrapper the schemas declare.
struct Evaluator<'c> {
    contract: &'c OpenUiContract,
    statements: &'c HashMap<&'c str, &'c Expr>,
    memo: HashMap<String, Value>,
    resolving: Vec<String>,
    reachable: HashSet<String>,
}

impl Evaluator<'_> {
    fn eval(
        &mut self,
        expr: &Expr,
        path: &str,
        depth: usize,
    ) -> Result<Value, ResponseValidationError> {
        if depth > MAX_EVAL_DEPTH {
            return Err(ResponseValidationError::TooDeep {
                path: path.to_owned(),
            });
        }
        match expr {
            Expr::Literal(value) => Ok(value.clone()),
            Expr::Array(items) => {
                let mut values = Vec::with_capacity(items.len());
                for (index, item) in items.iter().enumerate() {
                    values.push(self.eval(item, &format!("{path}[{index}]"), depth + 1)?);
                }
                Ok(Value::Array(values))
            }
            Expr::Object(entries) => {
                let mut object = Map::new();
                for (key, value) in entries {
                    let evaluated = self.eval(value, &format!("{path}.{key}"), depth + 1)?;
                    object.insert(key.clone(), evaluated);
                }
                Ok(Value::Object(object))
            }
            Expr::Ref(name) => {
                let target = self.statements.get(name.as_str()).ok_or_else(|| {
                    ResponseValidationError::UndefinedVariable { name: name.clone() }
                })?;
                self.reachable.insert(name.clone());
                if let Some(value) = self.memo.get(name) {
                    return Ok(value.clone());
                }
                if self.resolving.iter().any(|active| active == name) {
                    return Err(malformed(format!(
                        "cyclic variable reference involving '{name}'"
                    )));
                }
                self.resolving.push(name.clone());
                let evaluated = self.eval(target, path, depth + 1);
                self.resolving.pop();
                let evaluated = evaluated?;
                self.memo.insert(name.clone(), evaluated.clone());
                Ok(evaluated)
            }
            Expr::ActionCall { name, args } => self.eval_action(name, args, path, depth),
            Expr::Component { name, args } => {
                if name == "Action" {
                    return self.eval_action_wrapper(args, path, depth);
                }
                if !self.contract.library.has_component(name) {
                    return Err(ResponseValidationError::UnknownComponent {
                        name: name.clone(),
                        path: path.to_owned(),
                    });
                }
                let order = self
                    .contract
                    .library
                    .prop_order(name)
                    .ok_or_else(|| malformed(format!("no prop order for component {name}")))?;
                if args.len() > order.len() {
                    return Err(ResponseValidationError::InvalidProps {
                        path: path.to_owned(),
                        message: format!(
                            "too many arguments for {name}: got {}, expected at most {}",
                            args.len(),
                            order.len()
                        ),
                    });
                }
                let mut object = Map::new();
                for (index, arg) in args.iter().enumerate() {
                    let prop = order[index];
                    let value = self.eval(arg, &format!("{path}.{prop}"), depth + 1)?;
                    object.insert(prop.to_owned(), value);
                }
                let instance = Value::Object(object);
                if let Some(schema) = self.contract.library.component_schema(name) {
                    validate_schema(&self.contract.library.raw, schema, &instance, path, 0)
                        .map_err(|issue| ResponseValidationError::InvalidProps {
                            path: issue.path,
                            message: issue.message,
                        })?;
                }
                Ok(instance)
            }
        }
    }

    fn eval_action(
        &mut self,
        name: &str,
        args: &[Expr],
        path: &str,
        depth: usize,
    ) -> Result<Value, ResponseValidationError> {
        if !self.contract.library.has_action(name) {
            return Err(ResponseValidationError::UnknownAction {
                name: name.to_owned(),
                path: path.to_owned(),
            });
        }
        let order = self
            .contract
            .library
            .action_param_order(name)
            .ok_or_else(|| malformed(format!("no param order for action {name}")))?;
        if args.len() > order.len() {
            return Err(ResponseValidationError::InvalidProps {
                path: path.to_owned(),
                message: format!(
                    "too many arguments for action {name}: got {}, expected at most {}",
                    args.len(),
                    order.len()
                ),
            });
        }
        let mut params = Map::new();
        for (index, arg) in args.iter().enumerate() {
            let param = order[index];
            let value = self.eval(arg, &format!("{path}.params.{param}"), depth + 1)?;
            params.insert(param.to_owned(), value);
        }
        let mut wrapper = Map::new();
        wrapper.insert("type".to_owned(), Value::String(name.to_owned()));
        wrapper.insert("params".to_owned(), Value::Object(params));
        let instance = Value::Object(wrapper);
        if let Some(schema) = self.contract.library.action_schema(name) {
            validate_schema(&self.contract.library.raw, schema, &instance, path, 0).map_err(
                |issue| ResponseValidationError::InvalidProps {
                    path: issue.path,
                    message: issue.message,
                },
            )?;
        }
        Ok(instance)
    }

    fn eval_action_wrapper(
        &mut self,
        args: &[Expr],
        path: &str,
        depth: usize,
    ) -> Result<Value, ResponseValidationError> {
        let invalid = |message: &str| ResponseValidationError::InvalidProps {
            path: path.to_owned(),
            message: message.to_owned(),
        };
        let [Expr::Array(steps)] = args else {
            return Err(invalid(
                "Action(...) expects a single array of action steps",
            ));
        };
        if steps.is_empty() {
            return Err(invalid("Action(...) step list is empty"));
        }
        // Evaluate every step first so unknown actions are reported as
        // such even in a list that is ultimately too long.
        let mut evaluated = Vec::with_capacity(steps.len());
        for (index, step) in steps.iter().enumerate() {
            evaluated.push(self.eval(step, &format!("{path}[{index}]"), depth + 1)?);
        }
        if evaluated.len() > 1 {
            return Err(invalid(
                "Action(...) with multiple steps is not in the registry schema",
            ));
        }
        let only = &evaluated[0];
        if !only.as_object().is_some_and(|obj| obj.contains_key("type")) {
            return Err(invalid("Action(...) steps must be backend actions"));
        }
        Ok(only.clone())
    }
}
