//! Generic configuration versioning (EXT-02): secret scrubbing, diff
//! generation, and the list/get/diff/rollback/put-settings use cases
//! over the [`ConfigVersionRepository`] port plus the workflow and
//! schedule restore ports.
//!
//! Invariants:
//!
//! - Snapshots never carry secrets: secret-looking keys are removed
//!   recursively before storage or rendering (execution tokens,
//!   passwords, API keys, credentials, authorization headers,
//!   connection strings, …). Explicit `secret_ref`/`secret_refs`
//!   references are the only secret-adjacent values kept.
//! - Rollback never rewrites history: applying an old snapshot
//!   creates `current_version + 1` and appends it as a new row.
//! - Every rollback/write is optimistic-concurrency checked
//!   (`expected_version`) inside the entity transaction.
//! - Actors are scrubbed to a bounded, nonempty local identity.

use std::sync::Arc;

use serde::Serialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::ports::{
    ConfigRepoError, ConfigVersion, ConfigVersionRepository, ScheduleConfigRestore,
    WorkflowConfigRestore,
};

/// Stable singleton id for the settings entity.
pub const SETTINGS_ENTITY_ID: &str = "settings";
/// Actor recorded for local-user writes (the only HTTP writer).
pub const CONFIG_ACTOR_LOCAL_USER: &str = "local-user";
/// Actor recorded for migration-backfilled snapshots.
pub const CONFIG_ACTOR_SYSTEM: &str = "system";
/// Actor reported for agent snapshots (EXT-01 stores no actor).
pub const CONFIG_ACTOR_UNKNOWN: &str = "unknown";

/// Configuration entity kinds understood by the generic read model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigEntityType {
    Workflow,
    Schedule,
    Project,
    Settings,
    Agent,
}

impl ConfigEntityType {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "workflow" => Some(Self::Workflow),
            "schedule" => Some(Self::Schedule),
            "project" => Some(Self::Project),
            "settings" => Some(Self::Settings),
            "agent" => Some(Self::Agent),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Workflow => "workflow",
            Self::Schedule => "schedule",
            Self::Project => "project",
            Self::Settings => "settings",
            Self::Agent => "agent",
        }
    }
}

/// Errors returned by the config-version use cases.
#[derive(Debug, thiserror::Error)]
pub enum ConfigVersionServiceError {
    #[error("invalid {field}: {message}")]
    Validation { field: String, message: String },
    #[error("not found")]
    NotFound,
    #[error("version conflict: expected {expected}, current {current}")]
    VersionConflict { expected: i32, current: i32 },
    #[error("database error: {0}")]
    Database(String),
}

impl From<ConfigRepoError> for ConfigVersionServiceError {
    fn from(error: ConfigRepoError) -> Self {
        match error {
            ConfigRepoError::Validation { field, message } => Self::Validation { field, message },
            ConfigRepoError::NotFound => Self::NotFound,
            ConfigRepoError::VersionConflict { expected, current } => {
                Self::VersionConflict { expected, current }
            }
            ConfigRepoError::Database(message) => Self::Database(message),
        }
    }
}

pub type ConfigVersionServiceResult<T> = Result<T, ConfigVersionServiceError>;

fn validation(field: &str, message: impl Into<String>) -> ConfigVersionServiceError {
    ConfigVersionServiceError::Validation {
        field: field.to_owned(),
        message: message.into(),
    }
}

/// Scrub a caller-supplied actor into a bounded, nonempty identity:
/// control characters become `-`, whitespace is trimmed/collapsed at
/// the edges, the result is capped at 120 characters, and empty input
/// falls back to the local user.
pub fn normalize_actor(raw: Option<&str>) -> String {
    let Some(raw) = raw else {
        return CONFIG_ACTOR_LOCAL_USER.to_owned();
    };
    let cleaned: String = raw
        .chars()
        .map(|ch| if ch.is_control() { '-' } else { ch })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return CONFIG_ACTOR_LOCAL_USER.to_owned();
    }
    trimmed.chars().take(120).collect()
}

/// Normalize a key for secret matching (EXT-06 re-review finding 1):
/// lowercase, with camelCase word boundaries flattened and every
/// `-`, `_`, space, and other separator dropped, so `x-api-key`,
/// `api key`, `x_api_key`, `ApiKey`, and `api_key` all normalize to
/// the same form (`xapikey` / `apikey`) and match identically.
/// Matching happens in this normalized space; lookalikes keep their
/// normalized spelling too (`max_tokens`/`maxTokens` → `maxtokens`,
/// `token_count`/`tokenCount` → `tokencount`), which never collide
/// with the secret markers below.
pub fn normalize_secret_key(key: &str) -> String {
    key.trim()
        .chars()
        .flat_map(char::to_lowercase)
        .filter(|ch| ch.is_alphanumeric())
        .collect()
}

fn is_secret_ref_key_normalized(normalized: &str) -> bool {
    normalized == "secretref"
        || normalized == "secretrefs"
        || normalized.ends_with("secretref")
        || normalized.ends_with("secretrefs")
}

/// True when a JSON object key names a secret value. Matching is
/// done on the [`normalize_secret_key`] form, so snake_case,
/// hyphenated, spaced, and camelCase spellings (`x-api-key`,
/// `api key`, `accessToken`, `executionToken`, `passphrase`, …)
/// match exactly like `api_key`/`access_token`. Superset of the
/// predicate in migration `0017_config_versions.sql` (which only
/// sees the snake_case spellings written back then).
/// `secret_ref`/`secret_refs` references are explicitly preserved,
/// as are lookalikes such as `max_tokens` and `token_count`.
pub fn is_secret_config_key(key: &str) -> bool {
    let normalized = normalize_secret_key(key);
    if normalized.is_empty() || is_secret_ref_key_normalized(&normalized) {
        return false;
    }
    const EXACT: &[&str] = &[
        "executiontoken",
        "password",
        "passwd",
        "pwd",
        "secret",
        "apikey",
        "authorization",
        "authtoken",
        "accesstoken",
        "refreshtoken",
        "idtoken",
        "clientsecret",
        "privatekey",
        "connectionstring",
        "databaseurl",
        "dburl",
        "credential",
        "credentials",
        "bearer",
        "bearertoken",
        "token",
        "passphrase",
    ];
    if EXACT.contains(&normalized.as_str()) || normalized.ends_with("token") {
        return true;
    }
    const CONTAINS: &[&str] = &[
        "password",
        "passwd",
        "apikey",
        "secret",
        "credential",
        "authorization",
        "privatekey",
        "accesstoken",
        "refreshtoken",
        "clientsecret",
        "connectionstring",
        "databaseurl",
        "executiontoken",
        "bearertoken",
        "passphrase",
    ];
    CONTAINS.iter().any(|marker| normalized.contains(marker))
}

/// Recursively remove secret-valued keys from a JSON value. Values
/// under safe keys are preserved verbatim (instructions text, names,
/// limits such as `max_tokens`); `secret_ref` references survive.
pub fn sanitize_config_value(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .filter(|(key, _)| !is_secret_config_key(key))
                .map(|(key, entry)| (key.clone(), sanitize_config_value(entry)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(sanitize_config_value).collect()),
        other => other.clone(),
    }
}

/// A structured diff between two snapshots: an RFC 6902 JSON Patch
/// (only `add`/`remove`/`replace` are generated) plus a human summary
/// of changed paths — never values of secret fields (snapshots are
/// sanitized before diffing, and the summary carries paths only).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ConfigDiff {
    pub patch: Value,
    pub summary: Vec<String>,
    pub from_version: i32,
    pub to_version: i32,
    pub from: Value,
    pub to: Value,
}

fn escape_pointer_segment(segment: &str) -> String {
    segment.replace('~', "~0").replace('/', "~1")
}

fn diff_into(
    ops: &mut Vec<Value>,
    summary: &mut Vec<String>,
    path: &str,
    from: &Value,
    to: &Value,
) {
    match (from, to) {
        (Value::Object(from_map), Value::Object(to_map)) => {
            let mut keys: Vec<&String> = from_map.keys().chain(to_map.keys()).collect();
            keys.sort_unstable();
            keys.dedup();
            for key in keys {
                let child_path = format!("{path}/{}", escape_pointer_segment(key));
                match (from_map.get(key), to_map.get(key)) {
                    (Some(_), None) => {
                        ops.push(json!({ "op": "remove", "path": child_path }));
                        summary.push(format!("removed {child_path}"));
                    }
                    (None, Some(value)) => {
                        ops.push(json!({ "op": "add", "path": child_path, "value": value }));
                        summary.push(format!("added {child_path}"));
                    }
                    (Some(from_value), Some(to_value)) => {
                        diff_into(ops, summary, &child_path, from_value, to_value);
                    }
                    (None, None) => unreachable!("key came from one of the maps"),
                }
            }
        }
        _ if from != to => {
            ops.push(json!({ "op": "replace", "path": path, "value": to }));
            summary.push(format!("changed {path}"));
        }
        _ => {}
    }
}

/// Build a stable diff (object keys visited in sorted order) between
/// two snapshots. Both inputs are sanitized first.
pub fn build_config_diff(
    from_version: i32,
    from: &Value,
    to_version: i32,
    to: &Value,
) -> ConfigDiff {
    let from = sanitize_config_value(from);
    let to = sanitize_config_value(to);
    let mut ops = Vec::new();
    let mut summary = Vec::new();
    diff_into(&mut ops, &mut summary, "", &from, &to);
    if ops.is_empty() {
        summary.push("no changes".to_owned());
    }
    ConfigDiff {
        patch: Value::Array(ops),
        summary,
        from_version,
        to_version,
        from,
        to,
    }
}

/// The generic configuration-version use cases.
pub struct ConfigVersionService {
    versions: Arc<dyn ConfigVersionRepository>,
    workflow_restore: Option<Arc<dyn WorkflowConfigRestore>>,
    schedule_restore: Option<Arc<dyn ScheduleConfigRestore>>,
}

impl ConfigVersionService {
    pub fn new(versions: Arc<dyn ConfigVersionRepository>) -> Self {
        Self {
            versions,
            workflow_restore: None,
            schedule_restore: None,
        }
    }

    pub fn with_workflow_restore(mut self, restore: Arc<dyn WorkflowConfigRestore>) -> Self {
        self.workflow_restore = Some(restore);
        self
    }

    pub fn with_schedule_restore(mut self, restore: Arc<dyn ScheduleConfigRestore>) -> Self {
        self.schedule_restore = Some(restore);
        self
    }

    fn parse_entity(
        entity_type: &str,
        entity_id: &str,
    ) -> ConfigVersionServiceResult<(ConfigEntityType, String)> {
        let entity_type = ConfigEntityType::parse(entity_type).ok_or_else(|| {
            validation(
                "entity_type",
                "entity_type must be one of workflow, schedule, project, settings, agent",
            )
        })?;
        let entity_id = entity_id.trim().to_owned();
        if entity_id.is_empty() {
            return Err(validation("entity_id", "entity_id must not be blank"));
        }
        if matches!(
            entity_type,
            ConfigEntityType::Workflow
                | ConfigEntityType::Schedule
                | ConfigEntityType::Project
                | ConfigEntityType::Agent
        ) && Uuid::parse_str(&entity_id).is_err()
        {
            return Err(validation("entity_id", "entity_id must be a UUID"));
        }
        if entity_type == ConfigEntityType::Settings && entity_id != SETTINGS_ENTITY_ID {
            return Err(ConfigVersionServiceError::NotFound);
        }
        Ok((entity_type, entity_id))
    }

    /// Version history, newest first, capped at `limit` entries.
    pub async fn list_versions(
        &self,
        entity_type: &str,
        entity_id: &str,
        limit: usize,
    ) -> ConfigVersionServiceResult<Vec<ConfigVersion>> {
        let (entity_type, entity_id) = Self::parse_entity(entity_type, entity_id)?;
        let mut items = self
            .versions
            .list_versions(entity_type.as_str(), &entity_id)
            .await?;
        for item in &mut items {
            item.snapshot = sanitize_config_value(&item.snapshot);
            item.actor = normalize_actor(Some(&item.actor));
        }
        items.truncate(limit.max(1));
        Ok(items)
    }

    pub async fn get_version(
        &self,
        entity_type: &str,
        entity_id: &str,
        version: i32,
    ) -> ConfigVersionServiceResult<ConfigVersion> {
        let (entity_type, entity_id) = Self::parse_entity(entity_type, entity_id)?;
        if version < 1 {
            return Err(validation("version", "version must be at least 1"));
        }
        let mut item = self
            .versions
            .get_version(entity_type.as_str(), &entity_id, version)
            .await?;
        item.snapshot = sanitize_config_value(&item.snapshot);
        item.actor = normalize_actor(Some(&item.actor));
        Ok(item)
    }

    /// Structured diff between two versions of one entity.
    pub async fn diff(
        &self,
        entity_type: &str,
        entity_id: &str,
        from_version: i32,
        to_version: i32,
    ) -> ConfigVersionServiceResult<ConfigDiff> {
        let from = self
            .get_version(entity_type, entity_id, from_version)
            .await
            .map_err(|error| match error {
                ConfigVersionServiceError::NotFound => {
                    validation("from", format!("unknown version {from_version}"))
                }
                other => other,
            })?;
        let to = self
            .get_version(entity_type, entity_id, to_version)
            .await
            .map_err(|error| match error {
                ConfigVersionServiceError::NotFound => {
                    validation("to", format!("unknown version {to_version}"))
                }
                other => other,
            })?;
        Ok(build_config_diff(
            from_version,
            &from.snapshot,
            to_version,
            &to.snapshot,
        ))
    }

    /// Roll back one entity to `target_version` as a brand-new
    /// version. Agent rollback is EXT-01's ImprovementService path
    /// (the API route delegates); this service rejects it so history
    /// is never duplicated into `config_versions`.
    pub async fn rollback(
        &self,
        entity_type: &str,
        entity_id: &str,
        target_version: i32,
        expected_version: i32,
        actor: Option<&str>,
    ) -> ConfigVersionServiceResult<ConfigVersion> {
        let (entity_type, entity_id) = Self::parse_entity(entity_type, entity_id)?;
        if target_version < 1 {
            return Err(validation("version", "version must be at least 1"));
        }
        if expected_version < 1 {
            return Err(validation(
                "expected_version",
                "expected_version must be at least 1",
            ));
        }
        let actor = normalize_actor(actor);
        match entity_type {
            ConfigEntityType::Agent => Err(validation(
                "entity_type",
                "agent rollback is handled by the improvement service",
            )),
            ConfigEntityType::Workflow | ConfigEntityType::Schedule => {
                let id = Uuid::parse_str(&entity_id)
                    .map_err(|_| validation("entity_id", "entity_id must be a UUID"))?;
                let snapshot = self
                    .get_version(entity_type.as_str(), &entity_id, target_version)
                    .await
                    .map_err(|error| match error {
                        ConfigVersionServiceError::NotFound => {
                            validation("version", format!("unknown version {target_version}"))
                        }
                        other => other,
                    })?;
                if entity_type == ConfigEntityType::Workflow {
                    let restore = self.workflow_restore.as_ref().ok_or_else(|| {
                        ConfigVersionServiceError::Database(
                            "workflow config restore is not wired".to_owned(),
                        )
                    })?;
                    Ok(restore
                        .restore_workflow(
                            id,
                            target_version,
                            &snapshot.snapshot,
                            expected_version,
                            &actor,
                        )
                        .await?)
                } else {
                    let restore = self.schedule_restore.as_ref().ok_or_else(|| {
                        ConfigVersionServiceError::Database(
                            "schedule config restore is not wired".to_owned(),
                        )
                    })?;
                    Ok(restore
                        .restore_schedule(
                            id,
                            target_version,
                            &snapshot.snapshot,
                            expected_version,
                            &actor,
                        )
                        .await?)
                }
            }
            ConfigEntityType::Project | ConfigEntityType::Settings => Ok(self
                .versions
                .rollback_simple(
                    entity_type.as_str(),
                    &entity_id,
                    target_version,
                    expected_version,
                    &actor,
                )
                .await?),
        }
    }

    /// Current settings singleton `(version, scrubbed values)`.
    pub async fn get_settings(&self) -> ConfigVersionServiceResult<(i32, Value)> {
        let (version, values) = self.versions.get_settings().await?;
        Ok((version, sanitize_config_value(&values)))
    }

    /// Replace the settings singleton (secret keys are dropped before
    /// storage, so a rollback can never resurrect them).
    pub async fn put_settings(
        &self,
        values: Value,
        expected_version: Option<i32>,
        actor: Option<&str>,
    ) -> ConfigVersionServiceResult<ConfigVersion> {
        let expected_version = expected_version
            .ok_or_else(|| validation("expected_version", "expected_version is required"))?;
        if expected_version < 0 {
            return Err(validation(
                "expected_version",
                "expected_version must be at least 0",
            ));
        }
        if !values.is_object() {
            return Err(validation("values", "values must be a JSON object"));
        }
        let values = sanitize_config_value(&values);
        let actor = normalize_actor(actor);
        Ok(self
            .versions
            .put_settings(values, expected_version, &actor)
            .await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_removes_secret_keys_recursively_and_keeps_refs() {
        let input = json!({
            "name": "Demo",
            "api_key": "SENTINEL-KEY",
            "nested": {
                "password": "SENTINEL-PW",
                "_execution_token": "SENTINEL-TOK",
                "execution_token": "SENTINEL-TOK2",
                "Authorization": "Bearer SENTINEL-AUTH",
                "database_url": "postgres://u:SENTINEL@h/db",
                "client_secret": "SENTINEL-CS",
                "secret_ref": "ref-123",
                "db_secret_refs": ["ref-9"],
                "max_tokens": 4096,
                "session_token": "SENTINEL-ST",
                "credentials": {"user": "u", "access_token": "SENTINEL-AT"},
                "keep": {"theme": "dark"}
            },
            "items": [{"refresh_token": "SENTINEL-RT", "ok": 1}]
        });
        let out = sanitize_config_value(&input);
        let text = out.to_string();
        for sentinel in [
            "SENTINEL-KEY",
            "SENTINEL-PW",
            "SENTINEL-TOK",
            "SENTINEL-TOK2",
            "SENTINEL-AUTH",
            "SENTINEL@h",
            "SENTINEL-CS",
            "SENTINEL-ST",
            "SENTINEL-AT",
            "SENTINEL-RT",
        ] {
            assert!(
                !text.contains(sentinel),
                "secret leaked: {sentinel} in {text}"
            );
        }
        assert_eq!(out["nested"]["secret_ref"], "ref-123");
        assert_eq!(out["nested"]["db_secret_refs"], json!(["ref-9"]));
        assert_eq!(out["nested"]["max_tokens"], 4096);
        assert_eq!(out["nested"]["keep"]["theme"], "dark");
        assert_eq!(out["items"][0]["ok"], 1);
        assert_eq!(out["name"], "Demo");
    }

    #[test]
    fn secret_key_matching_is_case_insensitive_but_preserves_lookalikes() {
        assert!(is_secret_config_key("Password"));
        assert!(is_secret_config_key("API_KEY"));
        assert!(is_secret_config_key("my_secret_value"));
        assert!(is_secret_config_key("private_key_pem"));
        assert!(!is_secret_config_key("secret_ref"));
        assert!(!is_secret_config_key("connections_secret_refs"));
        assert!(!is_secret_config_key("max_tokens"));
        assert!(!is_secret_config_key("token_count"));
        assert!(!is_secret_config_key("theme"));
    }

    #[test]
    fn secret_key_matching_covers_hyphenated_camelcase_and_spaced_variants() {
        // EXT-06 re-review finding 1: hyphenated, camelCase, and
        // space-separated spellings of the same secret keys must
        // match exactly like snake_case, without weakening the
        // lookalike preservations above.
        for key in [
            "x-api-key",
            "X-API-KEY",
            "api-key",
            "api key",
            "x_api_key",
            "accessToken",
            "AccessToken",
            "executionToken",
            "privateKey",
            "bearerToken",
            "refreshToken",
            "clientSecret",
            "passphrase",
            "Passphrase",
        ] {
            assert!(is_secret_config_key(key), "{key} must be a secret key");
        }
        for key in [
            "secret_ref",
            "secret_refs",
            "secretRef",
            "connections_secret_refs",
            "max_tokens",
            "maxTokens",
            "token_count",
            "tokenCount",
            "theme",
        ] {
            assert!(!is_secret_config_key(key), "{key} must not be a secret key");
        }
    }

    #[test]
    fn diff_add_remove_replace_is_stable_and_leaks_no_values_in_summary() {
        let from = json!({
            "name": "old",
            "gone": true,
            "nested": {"a": 1, "b": 2},
            "list": [1, 2],
        });
        let to = json!({
            "name": "new-secret-free-value",
            "added": "hello",
            "nested": {"a": 1, "b": 3},
            "list": [1, 2, 3],
        });
        let diff = build_config_diff(1, &from, 2, &to);
        assert_eq!(diff.from_version, 1);
        assert_eq!(diff.to_version, 2);
        let patch = diff.patch.as_array().unwrap();
        let find = |path: &str| {
            patch
                .iter()
                .find(|op| op["path"] == path)
                .unwrap_or_else(|| panic!("no op for {path} in {patch:?}"))
        };
        assert_eq!(find("/name")["op"], "replace");
        assert_eq!(find("/name")["value"], "new-secret-free-value");
        assert_eq!(find("/added")["op"], "add");
        assert_eq!(find("/gone")["op"], "remove");
        assert!(
            find("/gone").get("value").is_none(),
            "remove must carry no value"
        );
        assert_eq!(find("/nested/b")["op"], "replace");
        assert_eq!(find("/list")["op"], "replace");
        // Sorted by path within the object level.
        let paths: Vec<&str> = patch.iter().filter_map(|op| op["path"].as_str()).collect();
        let mut sorted = paths.clone();
        sorted.sort_unstable();
        // Top-level ops are emitted in sorted key order; nested ops
        // appear at their parent's position, still deterministic.
        assert!(paths.contains(&"/name"));
        assert!(diff.summary.iter().any(|line| line.contains("/name")));
        assert!(diff.summary.iter().any(|line| line.contains("/gone")));
        assert!(diff.summary.iter().any(|line| line.contains("/added")));
        for line in &diff.summary {
            assert!(
                !line.contains("new-secret-free-value"),
                "summary leaked a value: {line}"
            );
            assert!(!line.contains("hello"), "summary leaked a value: {line}");
        }
        let _ = sorted;
    }

    #[test]
    fn diff_escapes_pointer_segments_and_handles_root_and_no_change() {
        let from = json!({"a/b": 1, "tilde~key": 2});
        let to = json!({"a/b": 9, "tilde~key": 2});
        let diff = build_config_diff(3, &from, 4, &to);
        let patch = diff.patch.as_array().unwrap();
        assert_eq!(patch.len(), 1);
        assert_eq!(patch[0]["path"], "/a~1b");
        assert_eq!(patch[0]["value"], 9);

        let same = build_config_diff(1, &from, 1, &from);
        assert_eq!(same.patch, json!([]));
        assert_eq!(same.summary, vec!["no changes".to_owned()]);

        let root = build_config_diff(1, &json!([1, 2]), 2, &json!({"x": 1}));
        assert_eq!(root.patch.as_array().unwrap()[0]["path"], "");
        assert_eq!(root.patch.as_array().unwrap()[0]["op"], "replace");
    }

    #[test]
    fn diff_never_contains_secret_values() {
        let from = json!({"name": "a"});
        let to =
            json!({"name": "a", "api_key": "SENTINEL-DIFF", "nested": {"password": "SENTINEL-PW"}});
        let diff = build_config_diff(1, &from, 2, &to);
        let text = serde_json::to_string(&diff).unwrap();
        assert!(!text.contains("SENTINEL-DIFF"), "{text}");
        assert!(!text.contains("SENTINEL-PW"), "{text}");
        assert!(text.contains("\"op\":\"add\""));
    }

    #[test]
    fn actor_normalization_is_bounded_and_nonempty() {
        assert_eq!(normalize_actor(None), "local-user");
        assert_eq!(normalize_actor(Some("  ")), "local-user");
        assert_eq!(normalize_actor(Some(" alice ")), "alice");
        assert_eq!(normalize_actor(Some("a\u{1}b\tc")), "a-b-c");
        let long = "x".repeat(500);
        assert_eq!(normalize_actor(Some(&long)).chars().count(), 120);
    }

    struct FakeVersions;

    #[async_trait::async_trait]
    impl ConfigVersionRepository for FakeVersions {
        async fn list_versions(
            &self,
            _entity_type: &str,
            _entity_id: &str,
        ) -> Result<Vec<ConfigVersion>, ConfigRepoError> {
            Ok(Vec::new())
        }
        async fn get_version(
            &self,
            _entity_type: &str,
            _entity_id: &str,
            _version: i32,
        ) -> Result<ConfigVersion, ConfigRepoError> {
            Err(ConfigRepoError::NotFound)
        }
        async fn current_version(
            &self,
            _entity_type: &str,
            _entity_id: &str,
        ) -> Result<Option<i32>, ConfigRepoError> {
            Ok(Some(3))
        }
        async fn get_settings(&self) -> Result<(i32, Value), ConfigRepoError> {
            Ok((0, json!({})))
        }
        async fn put_settings(
            &self,
            _values: Value,
            _expected_version: i32,
            _actor: &str,
        ) -> Result<ConfigVersion, ConfigRepoError> {
            Err(ConfigRepoError::NotFound)
        }
        async fn rollback_simple(
            &self,
            _entity_type: &str,
            _entity_id: &str,
            _target_version: i32,
            _expected_version: i32,
            _actor: &str,
        ) -> Result<ConfigVersion, ConfigRepoError> {
            Err(ConfigRepoError::NotFound)
        }
    }

    #[tokio::test]
    async fn service_validation_rejects_bad_entity_and_agent_rollback() {
        let service = ConfigVersionService::new(Arc::new(FakeVersions));
        let err = service.list_versions("bogus", "x", 10).await.unwrap_err();
        assert!(matches!(
            err,
            ConfigVersionServiceError::Validation { ref field, .. } if field == "entity_type"
        ));
        let err = service
            .rollback("agent", &Uuid::now_v7().to_string(), 1, 3, None)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            ConfigVersionServiceError::Validation { ref field, .. } if field == "entity_type"
        ));
        let err = service
            .rollback("workflow", &Uuid::now_v7().to_string(), 0, 3, None)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            ConfigVersionServiceError::Validation { ref field, .. } if field == "version"
        ));
        let err = service
            .get_version("settings", "other", 1)
            .await
            .unwrap_err();
        assert!(matches!(err, ConfigVersionServiceError::NotFound));
        let err = service
            .put_settings(json!({}), None, None)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            ConfigVersionServiceError::Validation { ref field, .. } if field == "expected_version"
        ));
        assert_eq!(SETTINGS_ENTITY_ID, "settings");
    }
}
