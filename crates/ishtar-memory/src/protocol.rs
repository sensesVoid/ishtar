//! Typed DTOs for the Mem_Gods sidecar wire protocol (MEM-01).
//!
//! Newline-delimited JSON-RPC 2.0 over stdio, one request per line. The
//! Python sidecar (`integrations/mem-gods/sidecar.py`) implements exactly
//! these shapes; the fake-sidecar contract tests pin them. `PROTOCOL_VERSION`
//! and the Mem_Gods schema version are both checked in the startup health
//! handshake — a mismatch fails the attempt instead of drifting silently.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Wire protocol version spoken by this supervisor and the sidecar.
pub const PROTOCOL_VERSION: i64 = 1;

/// Mem_Gods SQLite schema version this supervisor accepts at startup.
pub const EXPECTED_SCHEMA_VERSION: i64 = 1;

/// Serialize a path for `db_path` params (sidecar opens it as a file path).
fn path_param(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// `health({db_paths})` parameters.
#[derive(Clone, Debug, Default, Serialize)]
pub struct HealthParams {
    /// Databases whose existence/schema health should be reported.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub db_paths: Vec<String>,
}

impl HealthParams {
    /// Build health params from database file paths.
    pub fn from_paths(paths: &[PathBuf]) -> Self {
        Self {
            db_paths: paths.iter().map(|p| path_param(p)).collect(),
        }
    }
}

/// One database's slice of a `health` report.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct DbHealth {
    /// Database file path as reported by the sidecar.
    pub path: String,
    /// Whether the database exists and matches the expected schema.
    pub ok: bool,
    /// Why the database is unhealthy, when `ok` is false.
    #[serde(default)]
    pub error: Option<String>,
}

/// Result of the sidecar `health` method.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct HealthReport {
    /// True only when every checked database is healthy.
    pub ok: bool,
    /// Mem_Gods schema version reported by the sidecar.
    pub schema_version: i64,
    /// Wire protocol version reported by the sidecar, when present.
    #[serde(default)]
    pub protocol_version: Option<i64>,
    /// True when any checked database is missing/unhealthy.
    pub degraded: bool,
    /// Per-database health entries, in request order.
    #[serde(rename = "dbs", default)]
    pub dbs: Vec<DbHealth>,
}

/// `recall` parameters.
#[derive(Clone, Debug, Serialize)]
pub struct RecallParams {
    /// Scope database file (`.../memory.db`).
    pub db_path: String,
    /// Logical scope label echoed back on every item (routing is MEM-02).
    pub scope: String,
    /// Natural-language query.
    pub query: String,
    /// Token budget forwarded to Mem_Gods tiered recall.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_tokens: Option<u64>,
    /// Whether trigger/explicit skill hits may be included.
    pub include_skills: bool,
}

/// `search` parameters.
#[derive(Clone, Debug, Serialize)]
pub struct SearchParams {
    /// Scope database file (`.../memory.db`).
    pub db_path: String,
    /// Logical scope label echoed back on every item.
    pub scope: String,
    /// Natural-language query.
    pub query: String,
    /// Maximum number of items to return.
    pub limit: u64,
}

/// `get_fact` parameters.
#[derive(Clone, Debug, Serialize)]
pub struct GetFactParams {
    /// Scope database file (`.../memory.db`).
    pub db_path: String,
    /// Logical scope label echoed back on the item.
    pub scope: String,
    /// Fact id (database-local).
    pub id: i64,
}

/// `ensure_db` parameters. Opens the database read-write through
/// `mem_gods.db.open_db`, creating schema v1 on first use (MEM-02: a
/// missing scope database is created empty rather than failing every
/// read, and without writing a dummy fact to force creation).
#[derive(Clone, Debug, Serialize)]
pub struct EnsureDbParams {
    /// Scope database file (`.../memory.db`) to create/open.
    pub db_path: String,
}

/// Result of `ensure_db`.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct EnsureDbResponse {
    /// Always true on success (failures travel as RPC errors).
    pub ok: bool,
    /// True when this call created the database file.
    #[serde(default)]
    pub created: bool,
    /// Mem_Gods schema version of the opened database.
    #[serde(default)]
    pub schema_version: i64,
}

/// `list_skills` parameters. Skills are read from the global DB (MEM-02 owns
/// routing); the sidecar only needs the file.
#[derive(Clone, Debug, Serialize)]
pub struct ListSkillsParams {
    /// Global scope database file (`.../memory.db`).
    pub db_path: String,
}

/// `get_skill` parameters.
#[derive(Clone, Debug, Serialize)]
pub struct GetSkillParams {
    /// Global scope database file (`.../memory.db`).
    pub db_path: String,
    /// Skill id (database-local to the global DB).
    pub id: i64,
}

/// `remember` parameters.
#[derive(Clone, Debug, Serialize)]
pub struct RememberParams {
    /// Scope database file (`.../memory.db`).
    pub db_path: String,
    /// Logical scope label echoed back on the item.
    pub scope: String,
    /// Human-authored fact statement (1–2,000 chars, secret-screened).
    pub statement: String,
    /// Fact kind (default `fact` on the sidecar).
    pub kind: String,
    /// Provenance label; sidecar accepts and ignores it for direct writes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Idempotency key; a replay returns the originally created row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
}

/// `correct` parameters.
#[derive(Clone, Debug, Serialize)]
pub struct CorrectParams {
    /// Scope database file (`.../memory.db`).
    pub db_path: String,
    /// Logical scope label echoed back on the item.
    pub scope: String,
    /// Fact being corrected.
    pub old_id: i64,
    /// Replacement statement.
    pub statement: String,
    /// Who issued the correction (audit pass-through).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    /// Idempotency key; a replay returns the originally created challenger.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
}

/// `reverse` / `archive` parameters.
#[derive(Clone, Debug, Serialize)]
pub struct ReverseParams {
    /// Scope database file (`.../memory.db`).
    pub db_path: String,
    /// Logical scope label (accepted for symmetry; the DB file is the scope).
    pub scope: String,
    /// Fact to restore (`reverse`) or retire (`archive`).
    pub fact_id: i64,
    /// Who issued the action (audit pass-through).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
}

/// One memory item as returned by recall/search/get_fact and the write
/// methods. `text` is the statement for facts; the extra fact fields are
/// populated by `get_fact` and the write results.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct MemoryItem {
    /// Item kind: `fact`, `skill`, `agent`, `doc`, …
    pub kind: String,
    /// Database-local id.
    pub id: i64,
    /// Retrievable text (fact statement, skill body, …).
    #[serde(default)]
    pub text: String,
    /// Retrieval score in the sidecar's native ranking.
    #[serde(default)]
    pub score: f64,
    /// Why this item was offered (e.g. `T1:ham=12 valid_from=2026-12-07`).
    #[serde(default)]
    pub why: String,
    /// Estimated token cost of `text`.
    #[serde(default)]
    pub tokens: i64,
    /// Logical scope label echoed from the request.
    #[serde(default)]
    pub scope: String,
    /// Full fact statement, when the sidecar returns fact detail.
    #[serde(default)]
    pub statement: Option<String>,
    /// Episode this fact was distilled from, when known.
    #[serde(default)]
    pub episode_id: Option<i64>,
    /// Optional subject/predicate/object decomposition.
    #[serde(default)]
    pub subject: Option<String>,
    /// Optional subject/predicate/object decomposition.
    #[serde(default)]
    pub predicate: Option<String>,
    /// Optional subject/predicate/object decomposition.
    #[serde(default)]
    pub object: Option<String>,
    /// Optional extractor salience.
    #[serde(default)]
    pub salience: Option<f64>,
    /// When the statement became true (unix ms), for facts.
    #[serde(default)]
    pub valid_from: Option<i64>,
    /// When the statement stopped being true (unix ms), for facts.
    #[serde(default)]
    pub valid_to: Option<i64>,
    /// When ISHTAR started believing it (unix ms), for facts.
    #[serde(default)]
    pub tx_from: Option<i64>,
    /// When ISHTAR stopped believing it (unix ms); null = current belief.
    #[serde(default)]
    pub tx_to: Option<i64>,
    /// Fact this one contradicts, when set by a correction.
    #[serde(default)]
    pub contradicts: Option<i64>,
    /// Fact that replaced this belief, when retired by a correction.
    #[serde(default)]
    pub superseded_by: Option<i64>,
}

/// Result of `recall`.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct RecallResponse {
    /// Items within the token budget, in sidecar ranking order.
    #[serde(default)]
    pub items: Vec<MemoryItem>,
    /// Total estimated tokens of the returned items.
    #[serde(default)]
    pub tokens: i64,
    /// True when the sidecar degraded part of the answer.
    #[serde(default)]
    pub degraded: bool,
}

/// Result of `search`.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct SearchResponse {
    /// Ranked items, best first.
    #[serde(default)]
    pub items: Vec<MemoryItem>,
}

/// Result of `get_fact`.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct GetFactResponse {
    /// The fact, or null when no such id exists in that database.
    #[serde(default)]
    pub item: Option<MemoryItem>,
}

/// Skill catalog entry (no body). Retired skills are listed with
/// `retired: true` so callers can filter them.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct SkillSummary {
    /// Database-local skill id (global DB).
    pub id: i64,
    /// Skill name.
    pub name: String,
    /// Trigger keys that can surface this skill in recall.
    #[serde(default)]
    pub trigger_keys: Vec<String>,
    /// Skill version.
    #[serde(default)]
    pub version: i64,
    /// True when the skill has been retired (`retired_at` set).
    #[serde(default)]
    pub retired: bool,
}

/// Full skill definition, returned only by `get_skill`.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct SkillDetail {
    /// Database-local skill id (global DB).
    pub id: i64,
    /// Skill name.
    pub name: String,
    /// Procedure body.
    #[serde(default)]
    pub body: String,
    /// Skill pattern label, when recorded.
    #[serde(default)]
    pub pattern: Option<String>,
    /// Confidence floor recorded for trigger matching.
    #[serde(default)]
    pub confidence_floor: Option<f64>,
    /// Trigger keys that can surface this skill in recall.
    #[serde(default)]
    pub trigger_keys: Vec<String>,
    /// Skill version.
    #[serde(default)]
    pub version: i64,
    /// True when the skill has been retired (`retired_at` set).
    #[serde(default)]
    pub retired: bool,
}

/// Result of `list_skills`.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct ListSkillsResponse {
    /// All skills in the global DB, including retired ones.
    #[serde(default)]
    pub skills: Vec<SkillSummary>,
}

/// Result of `get_skill`.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct GetSkillResponse {
    /// The skill, or null when no such id exists in that database.
    #[serde(default)]
    pub skill: Option<SkillDetail>,
    /// Mirrors `skill.retired` (false when the skill is null).
    #[serde(default)]
    pub retired: bool,
}

/// Result of `remember`.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct RememberResponse {
    /// The created (or replayed/deduplicated) fact.
    pub item: MemoryItem,
    /// False on an idempotent replay or normalized-duplicate hit.
    pub created: bool,
}

/// Result of `correct`.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct CorrectResponse {
    /// The new challenger fact.
    pub item: MemoryItem,
    /// Supersession outcome from `mem_gods.supersede`
    /// (`corrected`/`superseded`/`tension`), or `replayed` on an
    /// idempotency-key replay.
    pub outcome: String,
}

/// Result of `reverse` and `archive`.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct OkResponse {
    /// Always true on success (failures travel as RPC errors).
    pub ok: bool,
}

impl EnsureDbParams {
    /// Build ensure-db params for a scope database file.
    pub fn new(db_path: &Path) -> Self {
        Self {
            db_path: path_param(db_path),
        }
    }
}

impl RecallParams {
    /// Build recall params for a scope database file.
    pub fn new(db_path: &Path, scope: impl Into<String>, query: impl Into<String>) -> Self {
        Self {
            db_path: path_param(db_path),
            scope: scope.into(),
            query: query.into(),
            budget_tokens: None,
            include_skills: true,
        }
    }
}

impl SearchParams {
    /// Build search params for a scope database file.
    pub fn new(
        db_path: &Path,
        scope: impl Into<String>,
        query: impl Into<String>,
        limit: u64,
    ) -> Self {
        Self {
            db_path: path_param(db_path),
            scope: scope.into(),
            query: query.into(),
            limit,
        }
    }
}

impl RememberParams {
    /// Build remember params for a human-authored fact.
    pub fn new(
        db_path: &Path,
        scope: impl Into<String>,
        statement: impl Into<String>,
        kind: impl Into<String>,
        idempotency_key: impl Into<String>,
    ) -> Self {
        Self {
            db_path: path_param(db_path),
            scope: scope.into(),
            statement: statement.into(),
            kind: kind.into(),
            source: None,
            idempotency_key: Some(idempotency_key.into()),
        }
    }
}

impl CorrectParams {
    /// Build correct params for replacing one fact with a new statement.
    pub fn new(
        db_path: &Path,
        scope: impl Into<String>,
        old_id: i64,
        statement: impl Into<String>,
        idempotency_key: impl Into<String>,
    ) -> Self {
        Self {
            db_path: path_param(db_path),
            scope: scope.into(),
            old_id,
            statement: statement.into(),
            actor: None,
            idempotency_key: Some(idempotency_key.into()),
        }
    }
}
