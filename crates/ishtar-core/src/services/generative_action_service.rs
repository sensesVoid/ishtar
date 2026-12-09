//! Generative-UI action dispatcher (GUI-04, ADR-005/006): the single
//! gateway every backend action from a generated interface passes
//! through.
//!
//! Flow: the registry hash is checked first (stale browsers get a
//! typed mismatch), the target message is loaded and must carry an
//! `openui` part, the action name/args are validated against the
//! embedded contract (`GenerativeUi` port), a per-session sliding
//! window rate limit applies, and only then does a handler run.
//! Handlers are `async fn(&ActionContext, &Value)`:
//!
//! - `FilterTable`: pure filtering over the table data extracted from
//!   the message's OpenUI part (no I/O).
//! - `RefreshData`: re-runs one allowlisted read-only query
//!   (`projects.summary`, `artifacts.list`, `sessions.recent`).
//! - `ExportTable`: renders the extracted table as CSV (capped at
//!   10 MiB) and creates a draft artifact through the
//!   [`ArtifactCreator`] port (COR-06 `ArtifactService`).
//! - `SubmitForm`: validates the submitted values against the form
//!   definition extracted from the part and returns them; no side
//!   effect beyond the audit row + `openui.action` event (Phase 4
//!   wires approvals).
//!
//! Every dispatched call — success or handler failure — writes an
//! `audit_logs` row and appends the `openui.action` event in one
//! transaction, published after commit via the [`AuditRepository`]
//! port. Protocol rejections before dispatch (stale hash, unknown
//! action, invalid args, missing/non-OpenUI message, rate limited)
//! return structured errors without auditing: they never executed.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use ishtar_domain::message::{MessagePart, PartType};
use ishtar_domain::session::SessionStatus;
use ishtar_protocol::AggregateRef;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::ports::{
    ActionError, ArtifactCreator, AuditRepository, EventError, EventStore, ExtractedColumn,
    ExtractedField, ExtractedForm, ExtractedTable, GenerativeUi, MessageRepository, NewAuditRecord,
    NewEvent, ProjectRepository, RepoError, SessionRepository,
};

/// Maximum dispatched actions per session per rate window (plan GUI-04).
pub const MAX_ACTIONS_PER_MINUTE: usize = 30;
/// Sliding rate-limit window.
pub const ACTION_RATE_WINDOW: Duration = Duration::from_secs(60);
/// Maximum size of one `ExportTable` CSV in bytes (plan GUI-04: 10 MB).
pub const MAX_EXPORT_BYTES: usize = 10 * 1024 * 1024;
/// How many sessions the `sessions.recent` query returns.
const RECENT_SESSIONS_LIMIT: usize = 20;
/// Depth bound for the structured-content walk (hostile part content
/// must not drive unbounded recursion).
const MAX_CONTENT_DEPTH: usize = 8;

/// Input to [`GenerativeActionService::execute`]: one decoded
/// `POST /api/v1/generative/actions` body.
#[derive(Clone, Debug, PartialEq)]
pub struct GenerativeActionRequest {
    pub message_id: Uuid,
    pub registry_hash: String,
    pub action: String,
    pub args: Value,
}

/// Everything a handler needs besides the validated args: the owning
/// message/session context plus the tables and forms extracted from
/// the message's OpenUI part(s).
#[derive(Clone, Debug, PartialEq)]
pub struct ActionContext {
    pub message_id: Uuid,
    pub session_id: Uuid,
    pub project_id: Option<Uuid>,
    pub tables: Vec<ExtractedTable>,
    pub forms: Vec<ExtractedForm>,
}

/// Errors returned by the action dispatcher. `Action` carries the
/// GUI-02 validation/handler errors with their stable codes; the
/// route layer maps each variant onto its HTTP status.
#[derive(Debug, thiserror::Error)]
pub enum GenerativeActionServiceError {
    #[error(transparent)]
    Action(ActionError),
    #[error("message not found")]
    MessageNotFound,
    #[error("message does not contain an openui part")]
    NotOpenUiMessage,
    #[error("rate limited: too many actions for this session")]
    RateLimited,
    #[error(transparent)]
    Repo(#[from] RepoError),
}

impl From<ActionError> for GenerativeActionServiceError {
    fn from(error: ActionError) -> Self {
        Self::Action(error)
    }
}

impl From<EventError> for GenerativeActionServiceError {
    fn from(error: EventError) -> Self {
        Self::Repo(RepoError::Database(error.to_string()))
    }
}

/// Shared per-session sliding-window timestamps for the action rate
/// limit. One registry per API process (`AppState` owns it), mirroring
/// the chat busy-guard registry.
pub type ActionRateRegistry = Arc<Mutex<HashMap<Uuid, VecDeque<Instant>>>>;

/// Create an empty action rate registry.
pub fn new_action_rate_registry() -> ActionRateRegistry {
    Arc::new(Mutex::new(HashMap::new()))
}

/// Audit fallback used when no audit repository is wired: the
/// `openui.action` event is still appended (and published) through the
/// event store, but no `audit_logs` row is written. Production wiring
/// always supplies the Postgres audit repository.
pub struct EventOnlyAuditRepository {
    events: Arc<dyn EventStore>,
}

impl EventOnlyAuditRepository {
    pub fn new(events: Arc<dyn EventStore>) -> Self {
        Self { events }
    }
}

#[async_trait]
impl AuditRepository for EventOnlyAuditRepository {
    async fn record(
        &self,
        _record: NewAuditRecord,
        event: NewEvent,
    ) -> Result<ishtar_protocol::EventEnvelope, RepoError> {
        self.events
            .append(event)
            .await
            .map_err(|error| RepoError::Database(error.to_string()))
    }
}

/// The validated generative-action gateway. Cheap to build per
/// request from `Arc` ports (the rate registry is shared).
#[derive(Clone)]
pub struct GenerativeActionService {
    messages: Arc<dyn MessageRepository>,
    sessions: Arc<dyn SessionRepository>,
    projects: Arc<dyn ProjectRepository>,
    artifacts: Arc<dyn ArtifactCreator>,
    ui: Arc<dyn GenerativeUi>,
    audit: Arc<dyn AuditRepository>,
    rate_registry: ActionRateRegistry,
    rate_limit: usize,
    rate_window: Duration,
}

impl GenerativeActionService {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        messages: Arc<dyn MessageRepository>,
        sessions: Arc<dyn SessionRepository>,
        projects: Arc<dyn ProjectRepository>,
        artifacts: Arc<dyn ArtifactCreator>,
        ui: Arc<dyn GenerativeUi>,
        audit: Arc<dyn AuditRepository>,
    ) -> Self {
        Self::with_rate_registry(
            messages,
            sessions,
            projects,
            artifacts,
            ui,
            audit,
            new_action_rate_registry(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn with_rate_registry(
        messages: Arc<dyn MessageRepository>,
        sessions: Arc<dyn SessionRepository>,
        projects: Arc<dyn ProjectRepository>,
        artifacts: Arc<dyn ArtifactCreator>,
        ui: Arc<dyn GenerativeUi>,
        audit: Arc<dyn AuditRepository>,
        rate_registry: ActionRateRegistry,
    ) -> Self {
        Self {
            messages,
            sessions,
            projects,
            artifacts,
            ui,
            audit,
            rate_registry,
            rate_limit: MAX_ACTIONS_PER_MINUTE,
            rate_window: ACTION_RATE_WINDOW,
        }
    }

    /// Override the rate limit/window. Used by tests to exercise the
    /// limiter without firing the production 30/minute budget.
    pub fn with_rate_limit(mut self, limit: usize, window: Duration) -> Self {
        self.rate_limit = limit;
        self.rate_window = window;
        self
    }

    /// Validate and dispatch one action call, returning the handler's
    /// result value (the route wraps it as `{"status":"ok","result":…}`).
    pub async fn execute(
        &self,
        request: GenerativeActionRequest,
    ) -> Result<Value, GenerativeActionServiceError> {
        use GenerativeActionServiceError as ServiceError;

        // 1. Registry hash first (GUI-02/GUI-04): a stale browser is
        //    told to reload before any message or schema work happens.
        if request.registry_hash != self.ui.registry_hash() {
            return Err(ServiceError::Action(ActionError::VersionMismatch {
                expected: self.ui.registry_hash().to_owned(),
                actual: request.registry_hash.clone(),
            }));
        }

        // 2. Load the message and confirm it owns an OpenUI part.
        let with_parts = self
            .messages
            .get_message_with_parts(request.message_id)
            .await?
            .ok_or(ServiceError::MessageNotFound)?;
        let openui_parts: Vec<&MessagePart> = with_parts
            .parts
            .iter()
            .filter(|part| part.part_type == PartType::Openui)
            .collect();
        if openui_parts.is_empty() {
            return Err(ServiceError::NotOpenUiMessage);
        }
        let session_id = with_parts.message.session_id;

        // 3. Validate name + args against the embedded contract
        //    (unknown action / oversize / schema violations).
        let validated = self
            .ui
            .validate_action_request(&request.registry_hash, &request.action, &request.args)
            .map_err(ServiceError::Action)?;

        // 4. Per-session rate limit (validated calls only).
        if !self.record_attempt(session_id)? {
            return Err(ServiceError::RateLimited);
        }

        // 5. Handler context: session scoping + extracted part data.
        let project_id = self
            .sessions
            .get(session_id)
            .await?
            .and_then(|session| session.project_id);
        let context = ActionContext {
            message_id: request.message_id,
            session_id,
            project_id,
            tables: self.extract_tables(&openui_parts),
            forms: self.extract_forms(&openui_parts),
        };

        // 6. Dispatch. Handler domain failures are audited too.
        let outcome = self
            .dispatch(&context, &validated.name, &validated.args)
            .await;
        let (result, handler_error) = match &outcome {
            Ok(value) => (Some(value.clone()), None),
            Err(error) => (None, Some(error)),
        };

        // 7. Audit + openui.action event in one transaction,
        //    published after commit (inside the audit repository).
        let status = if handler_error.is_none() {
            "ok"
        } else {
            "error"
        };
        let mut payload = json!({
            "message_id": request.message_id,
            "session_id": session_id,
            "action": validated.name,
            "args": validated.args,
            "status": status,
        });
        if let Some(error) = handler_error {
            payload["error_code"] = json!(service_error_code(error));
            payload["error"] = json!(error.to_string());
        }
        if let Some(artifact_id) = result
            .as_ref()
            .and_then(|value| value.get("artifact_id"))
            .and_then(Value::as_str)
        {
            payload["artifact_id"] = json!(artifact_id);
        }
        let record = NewAuditRecord::openui_action(session_id, payload.clone());
        let event = NewEvent::new(
            "openui.action",
            AggregateRef {
                r#type: "session".to_owned(),
                id: session_id,
            },
            json!({
                "message_id": request.message_id,
                "session_id": session_id,
                "action": validated.name,
                "status": status,
                "artifact_id": payload.get("artifact_id").cloned().unwrap_or(Value::Null),
                "error_code": payload.get("error_code").cloned().unwrap_or(Value::Null),
            }),
        );
        if let Err(audit_error) = self.audit.record(record, event).await {
            if handler_error.is_none() {
                return Err(ServiceError::Repo(audit_error));
            }
            tracing::warn!(
                message_id = %request.message_id,
                error = %audit_error,
                "failed to audit rejected generative action"
            );
        }

        match outcome {
            Ok(value) => Ok(value),
            Err(error) => Err(error),
        }
    }

    /// Record one validated attempt in the session's sliding window;
    /// returns false when the window is already full.
    fn record_attempt(&self, session_id: Uuid) -> Result<bool, GenerativeActionServiceError> {
        let mut locked = self.rate_registry.lock().map_err(|_| {
            GenerativeActionServiceError::Repo(RepoError::Database(
                "action rate registry poisoned".to_owned(),
            ))
        })?;
        let now = Instant::now();
        let attempts = locked.entry(session_id).or_default();
        prune_expired(attempts, now, self.rate_window);
        if attempts.len() >= self.rate_limit {
            return Ok(false);
        }
        attempts.push_back(now);
        Ok(true)
    }

    /// Route a validated action to its handler. The name was just
    /// validated against the registry, so the fallthrough arm is
    /// unreachable in practice and stays a typed `Unknown` anyway.
    async fn dispatch(
        &self,
        context: &ActionContext,
        name: &str,
        args: &Value,
    ) -> Result<Value, GenerativeActionServiceError> {
        match name {
            "FilterTable" => self.filter_table(context, args).await,
            "RefreshData" => self.refresh_data(context, args).await,
            "ExportTable" => self.export_table(context, args).await,
            "SubmitForm" => self.submit_form(context, args).await,
            other => Err(ActionError::Unknown {
                name: other.to_owned(),
            }
            .into()),
        }
    }

    /// `FilterTable`: pure filtering over the extracted table rows.
    async fn filter_table(
        &self,
        context: &ActionContext,
        args: &Value,
    ) -> Result<Value, GenerativeActionServiceError> {
        let table_id = arg_str(args, "tableId");
        let column = arg_str(args, "column");
        let value = arg_str(args, "value");
        let table = find_table(&context.tables, &table_id)?;
        let rows = filter_rows(table, &column, &value)?;
        Ok(json!({
            "tableId": table.id,
            "column": column,
            "value": value,
            "columns": table.columns.iter()
                .map(|c| json!({"key": c.key, "label": c.label}))
                .collect::<Vec<_>>(),
            "rows": rows,
            "count": rows_len(&rows),
        }))
    }

    /// `RefreshData`: one of the three allowlisted read-only queries.
    async fn refresh_data(
        &self,
        context: &ActionContext,
        args: &Value,
    ) -> Result<Value, GenerativeActionServiceError> {
        let query_id = arg_str(args, "queryId");
        match query_id.as_str() {
            "projects.summary" => {
                let projects = self.projects.list(false).await?;
                let rows: Vec<Value> = projects
                    .iter()
                    .map(|project| {
                        json!({
                            "id": project.id,
                            "name": project.name,
                            "status": project.status.as_str(),
                            "description": project.description,
                        })
                    })
                    .collect();
                Ok(json!({
                    "queryId": query_id,
                    "projects": rows.clone(),
                    "rows": rows,
                    "count": rows_len(&rows),
                }))
            }
            "artifacts.list" => {
                let artifacts = self.artifacts.list_artifacts(context.project_id).await?;
                let rows: Vec<Value> = artifacts.iter().map(artifact_json).collect();
                Ok(json!({
                    "queryId": query_id,
                    "artifacts": rows.clone(),
                    "rows": rows,
                    "count": rows_len(&rows),
                }))
            }
            "sessions.recent" => {
                let sessions = self
                    .sessions
                    .list(context.project_id, None::<SessionStatus>)
                    .await?;
                let rows: Vec<Value> = sessions
                    .iter()
                    .take(RECENT_SESSIONS_LIMIT)
                    .map(|session| {
                        json!({
                            "id": session.id,
                            "title": session.title,
                            "status": session.status.as_str(),
                            "project_id": session.project_id,
                            "model_provider": session.model_provider,
                            "model_id": session.model_id,
                            "created_at": session.created_at,
                            "updated_at": session.updated_at,
                        })
                    })
                    .collect();
                Ok(json!({
                    "queryId": query_id,
                    "sessions": rows.clone(),
                    "rows": rows,
                    "count": rows_len(&rows),
                }))
            }
            other => Err(ActionError::Invalid {
                path: "$.queryId".to_owned(),
                message: format!("unknown query '{other}'"),
            }
            .into()),
        }
    }

    /// `ExportTable`: CSV-render the extracted table (10 MiB cap) and
    /// create a draft artifact in the session's project.
    async fn export_table(
        &self,
        context: &ActionContext,
        args: &Value,
    ) -> Result<Value, GenerativeActionServiceError> {
        let table_id = arg_str(args, "tableId");
        let filename = arg_str(args, "filename");
        let table = find_table(&context.tables, &table_id)?;
        let csv = build_csv(table);
        if csv.len() > MAX_EXPORT_BYTES {
            return Err(ActionError::Invalid {
                path: "$".to_owned(),
                message: format!("table export exceeds the {MAX_EXPORT_BYTES}-byte limit"),
            }
            .into());
        }
        let created = self
            .artifacts
            .create_csv_artifact(context.project_id, &filename, csv.into_bytes())
            .await?;
        Ok(json!({
            "tableId": table.id,
            "filename": created.artifact.name,
            "artifact_id": created.artifact.id,
            "artifact": artifact_json(&created.artifact),
        }))
    }

    /// `SubmitForm`: validate against the extracted form definition
    /// (when the part carries one) and echo the values. No other side
    /// effect in Phase 2.
    async fn submit_form(
        &self,
        context: &ActionContext,
        args: &Value,
    ) -> Result<Value, GenerativeActionServiceError> {
        let form_id = arg_str(args, "formId");
        let values = args.get("values").cloned().unwrap_or(Value::Null);
        if !context.forms.is_empty() {
            let form = context
                .forms
                .iter()
                .find(|form| form.id == form_id)
                .ok_or_else(|| {
                    GenerativeActionServiceError::Action(ActionError::Invalid {
                        path: "$.formId".to_owned(),
                        message: format!("unknown form '{form_id}'"),
                    })
                })?;
            for field in &form.fields {
                if field.required && is_missing_value(values.get(&field.name)) {
                    return Err(ActionError::Invalid {
                        path: format!("$.values.{}", field.name),
                        message: format!("field '{}' is required", field.name),
                    }
                    .into());
                }
            }
        }
        Ok(json!({
            "formId": form_id,
            "values": values,
            "status": "accepted",
        }))
    }

    /// Tables from all OpenUI parts: structured content first (any
    /// `tables` data the part carries), then Lang extraction from the
    /// part source. First definition of an id wins.
    fn extract_tables(&self, parts: &[&MessagePart]) -> Vec<ExtractedTable> {
        let mut tables: Vec<ExtractedTable> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        for part in parts {
            for table in tables_from_content(&part.content) {
                if seen.insert(table.id.clone()) {
                    tables.push(table);
                }
            }
        }
        for part in parts {
            if let Some(source) = source_from_content(&part.content) {
                for table in self.ui.extract_tables(&source) {
                    if seen.insert(table.id.clone()) {
                        tables.push(table);
                    }
                }
            }
        }
        tables
    }

    /// Forms from all OpenUI parts; same precedence as tables.
    fn extract_forms(&self, parts: &[&MessagePart]) -> Vec<ExtractedForm> {
        let mut forms: Vec<ExtractedForm> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        for part in parts {
            for form in forms_from_content(&part.content) {
                if seen.insert(form.id.clone()) {
                    forms.push(form);
                }
            }
        }
        for part in parts {
            if let Some(source) = source_from_content(&part.content) {
                for form in self.ui.extract_forms(&source) {
                    if seen.insert(form.id.clone()) {
                        forms.push(form);
                    }
                }
            }
        }
        forms
    }
}

/// Drop attempts older than `window` from the front of one session's
/// sliding window (timestamps are appended in order).
fn prune_expired(attempts: &mut VecDeque<Instant>, now: Instant, window: Duration) {
    while attempts
        .front()
        .is_some_and(|stamp| now.duration_since(*stamp) > window)
    {
        attempts.pop_front();
    }
}

/// Stable error code for one service error (audit payloads + logs).
fn service_error_code(error: &GenerativeActionServiceError) -> &'static str {
    match error {
        GenerativeActionServiceError::Action(action) => action.code(),
        GenerativeActionServiceError::MessageNotFound => "message_not_found",
        GenerativeActionServiceError::NotOpenUiMessage => "not_openui_message",
        GenerativeActionServiceError::RateLimited => "rate_limited",
        GenerativeActionServiceError::Repo(RepoError::Database(_)) => "database_error",
        GenerativeActionServiceError::Repo(RepoError::Validation(_)) => "validation_error",
        GenerativeActionServiceError::Repo(RepoError::NotFound) => "not_found",
        GenerativeActionServiceError::Repo(RepoError::Conflict(_)) => "conflict",
        GenerativeActionServiceError::Repo(RepoError::VersionConflict { .. }) => "conflict",
    }
}

fn arg_str(args: &Value, key: &str) -> String {
    args.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn rows_len(rows: &[Value]) -> usize {
    rows.len()
}

fn is_missing_value(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => true,
        Some(Value::String(text)) => text.trim().is_empty(),
        Some(_) => false,
    }
}

/// Serialize one artifact for action results / refresh payloads.
/// Domain `Artifact` derives `Serialize`, so this is just a fallible
/// conversion with a null fallback (never a panic).
fn artifact_json(artifact: &ishtar_domain::artifact::Artifact) -> Value {
    serde_json::to_value(artifact).unwrap_or(Value::Null)
}

fn find_table<'a>(
    tables: &'a [ExtractedTable],
    table_id: &str,
) -> Result<&'a ExtractedTable, GenerativeActionServiceError> {
    tables
        .iter()
        .find(|table| table.id == table_id)
        .ok_or_else(|| {
            GenerativeActionServiceError::Action(ActionError::Invalid {
                path: "$.tableId".to_owned(),
                message: format!("unknown table '{table_id}'"),
            })
        })
}

/// Filter `table`'s rows to those whose `column` cell renders exactly
/// as `value`. Pure; shared by the handler and unit tests.
fn filter_rows(
    table: &ExtractedTable,
    column: &str,
    value: &str,
) -> Result<Vec<Value>, GenerativeActionServiceError> {
    let known_column = table.columns.iter().any(|c| c.key == column)
        || table
            .rows
            .iter()
            .any(|row| row.as_object().is_some_and(|obj| obj.contains_key(column)));
    if !known_column {
        return Err(ActionError::Invalid {
            path: "$.column".to_owned(),
            message: format!("unknown column '{column}'"),
        }
        .into());
    }
    Ok(table
        .rows
        .iter()
        .filter(|row| cell_text(row.get(column)) == value)
        .cloned()
        .collect())
}

/// Render one primitive cell as the text filters/exports compare
/// against: strings verbatim, numbers via `to_string`, booleans as
/// `true`/`false`, null/missing as empty.
fn cell_text(cell: Option<&Value>) -> String {
    match cell {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Bool(flag)) => flag.to_string(),
        Some(Value::Number(number)) => number.to_string(),
        Some(other) => other.to_string(),
    }
}

/// Render a table as CSV: header from the declared column keys (or
/// the union of row keys when no columns are declared), one line per
/// row, RFC-4180 quoting. Pure; shared by the handler and unit tests.
fn build_csv(table: &ExtractedTable) -> String {
    let mut keys: Vec<String> = table.columns.iter().map(|c| c.key.clone()).collect();
    if keys.is_empty() {
        let mut seen: HashSet<String> = HashSet::new();
        for row in &table.rows {
            if let Some(object) = row.as_object() {
                for key in object.keys() {
                    if seen.insert(key.clone()) {
                        keys.push(key.clone());
                    }
                }
            }
        }
    }
    if keys.is_empty() {
        return String::new();
    }
    let mut lines: Vec<String> = Vec::with_capacity(table.rows.len() + 1);
    lines.push(
        keys.iter()
            .map(|key| csv_escape(key))
            .collect::<Vec<_>>()
            .join(","),
    );
    for row in &table.rows {
        lines.push(
            keys.iter()
                .map(|key| csv_escape(&cell_text(row.get(key))))
                .collect::<Vec<_>>()
                .join(","),
        );
    }
    let mut csv = lines.join("\n");
    csv.push('\n');
    csv
}

fn csv_escape(field: &str) -> String {
    if field.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", field.replace('"', "\"\""))
    } else {
        field.to_owned()
    }
}

/// The OpenUI Lang source carried by one part's content, under any of
/// the shapes the streaming/persisted parts use (mirrors the web
/// renderer's `openUiResponseFromContent`).
fn source_from_content(content: &Value) -> Option<String> {
    match content {
        Value::String(text) => Some(text.clone()),
        Value::Object(object) => ["text", "response", "source", "raw", "openui"]
            .iter()
            .find_map(|key| object.get(*key).and_then(Value::as_str))
            .map(ToOwned::to_owned),
        _ => None,
    }
}

/// Tables carried structurally in a part's content JSON: any
/// `tables` array, or any object shaped `{id|tableId, columns, rows}`.
fn tables_from_content(content: &Value) -> Vec<ExtractedTable> {
    let mut out: Vec<ExtractedTable> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut push = |table: ExtractedTable, out: &mut Vec<ExtractedTable>| {
        if seen.insert(table.id.clone()) {
            out.push(table);
        }
    };
    walk_content(content, 0, &mut |value| {
        if let Some(array) = value.get("tables").and_then(Value::as_array) {
            for table in array.iter().filter_map(parse_table) {
                push(table, &mut out);
            }
        }
        if let Some(table) = parse_table(value) {
            push(table, &mut out);
        }
    });
    out
}

/// Forms carried structurally in a part's content JSON: any `forms`
/// array, or any object shaped `{id|formId, fields}`.
fn forms_from_content(content: &Value) -> Vec<ExtractedForm> {
    let mut out: Vec<ExtractedForm> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut push = |form: ExtractedForm, out: &mut Vec<ExtractedForm>| {
        if seen.insert(form.id.clone()) {
            out.push(form);
        }
    };
    walk_content(content, 0, &mut |value| {
        if let Some(array) = value.get("forms").and_then(Value::as_array) {
            for form in array.iter().filter_map(parse_form) {
                push(form, &mut out);
            }
        }
        if let Some(form) = parse_form(value) {
            push(form, &mut out);
        }
    });
    out
}

/// Depth-bounded walk applying `visit` to every object node.
fn walk_content<F: FnMut(&Value)>(value: &Value, depth: usize, visit: &mut F) {
    if depth > MAX_CONTENT_DEPTH {
        return;
    }
    match value {
        Value::Object(object) => {
            visit(value);
            for child in object.values() {
                walk_content(child, depth + 1, visit);
            }
        }
        Value::Array(items) => {
            for child in items {
                walk_content(child, depth + 1, visit);
            }
        }
        _ => {}
    }
}

fn parse_table(value: &Value) -> Option<ExtractedTable> {
    let id = value
        .get("id")
        .or_else(|| value.get("tableId"))
        .and_then(Value::as_str)?
        .to_owned();
    let columns_value = value.get("columns")?.as_array()?;
    let rows_value = value.get("rows")?.as_array()?;
    let mut columns = Vec::with_capacity(columns_value.len());
    for column in columns_value {
        match column {
            Value::String(key) => columns.push(ExtractedColumn {
                key: key.clone(),
                label: key.clone(),
            }),
            Value::Object(_) => {
                let key = column
                    .get("key")
                    .or_else(|| column.get("name"))
                    .and_then(Value::as_str)?
                    .to_owned();
                let label = column
                    .get("label")
                    .and_then(Value::as_str)
                    .unwrap_or(&key)
                    .to_owned();
                columns.push(ExtractedColumn { key, label });
            }
            _ => return None,
        }
    }
    Some(ExtractedTable {
        id,
        columns,
        rows: rows_value.clone(),
    })
}

fn parse_form(value: &Value) -> Option<ExtractedForm> {
    let id = value
        .get("id")
        .or_else(|| value.get("formId"))
        .and_then(Value::as_str)?
        .to_owned();
    let fields_value = value.get("fields")?.as_array()?;
    let mut fields = Vec::with_capacity(fields_value.len());
    for field in fields_value {
        let object = field.as_object()?;
        let name = object
            .get("name")
            .or_else(|| object.get("key"))
            .and_then(Value::as_str)?
            .to_owned();
        fields.push(ExtractedField {
            name,
            kind: object
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("text")
                .to_owned(),
            required: object
                .get("required")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        });
    }
    Some(ExtractedForm { id, fields })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_table() -> ExtractedTable {
        ExtractedTable {
            id: "t1".to_owned(),
            columns: vec![
                ExtractedColumn {
                    key: "name".to_owned(),
                    label: "Name".to_owned(),
                },
                ExtractedColumn {
                    key: "region".to_owned(),
                    label: "Region".to_owned(),
                },
                ExtractedColumn {
                    key: "size".to_owned(),
                    label: "Size".to_owned(),
                },
            ],
            rows: vec![
                json!({"name": "alpha", "region": "EMEA", "size": 120}),
                json!({"name": "beta, jr", "region": "APAC", "size": 40}),
                json!({"name": "gamma", "region": "EMEA", "size": 120}),
            ],
        }
    }

    #[test]
    fn filter_rows_matches_stringified_cells() {
        let table = sample_table();
        let rows = filter_rows(&table, "region", "EMEA").unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["name"], "alpha");
        // Numeric cells compare through their decimal rendering.
        let rows = filter_rows(&table, "size", "120").unwrap();
        assert_eq!(rows.len(), 2);
        let rows = filter_rows(&table, "region", "nowhere").unwrap();
        assert!(rows.is_empty());
    }

    #[test]
    fn filter_rows_rejects_unknown_column_with_path() {
        let table = sample_table();
        match filter_rows(&table, "nope", "x") {
            Err(GenerativeActionServiceError::Action(ActionError::Invalid { path, .. })) => {
                assert_eq!(path, "$.column");
            }
            other => panic!("expected invalid column error, got {other:?}"),
        }
    }

    #[test]
    fn build_csv_quotes_and_escapes() {
        let csv = build_csv(&sample_table());
        assert_eq!(
            csv.lines().collect::<Vec<_>>(),
            vec![
                "name,region,size",
                "alpha,EMEA,120",
                "\"beta, jr\",APAC,40",
                "gamma,EMEA,120",
            ]
        );
    }

    #[test]
    fn build_csv_falls_back_to_row_keys() {
        let table = ExtractedTable {
            id: "t2".to_owned(),
            columns: Vec::new(),
            rows: vec![json!({"a": "1", "b": "say \"hi\""}), json!({"a": "2"})],
        };
        let csv = build_csv(&table);
        assert_eq!(
            csv.lines().collect::<Vec<_>>(),
            vec!["a,b", "1,\"say \"\"hi\"\"\"", "2,"]
        );
    }

    #[test]
    fn structured_tables_and_forms_are_found_in_content() {
        let content = json!({
            "text": "root = Stack([])",
            "tables": [{
                "id": "t9",
                "columns": [{"key": "name", "label": "Name"}, "region"],
                "rows": [{"name": "x", "region": "EMEA"}],
            }],
            "nested": {"formId": "f1", "fields": [{"name": "title", "kind": "text", "required": true}]},
        });
        let tables = tables_from_content(&content);
        assert_eq!(tables.len(), 1);
        assert_eq!(tables[0].id, "t9");
        assert_eq!(tables[0].columns[1].key, "region");
        assert_eq!(tables[0].columns[1].label, "region");

        let forms = forms_from_content(&content);
        assert_eq!(forms.len(), 1);
        assert_eq!(forms[0].id, "f1");
        assert!(forms[0].fields[0].required);
    }

    #[test]
    fn source_extraction_mirrors_web_shapes() {
        assert_eq!(source_from_content(&json!("src")).as_deref(), Some("src"));
        assert_eq!(
            source_from_content(&json!({"response": "src2"})).as_deref(),
            Some("src2")
        );
        assert_eq!(source_from_content(&json!({"status": "completed"})), None);
    }

    #[test]
    fn rate_window_prunes_expired_attempts() {
        let now = Instant::now();
        let mut attempts = VecDeque::from([
            now - Duration::from_secs(120),
            now - Duration::from_secs(30),
            now,
        ]);
        prune_expired(&mut attempts, now, Duration::from_secs(60));
        assert_eq!(attempts.len(), 2);
    }
}
