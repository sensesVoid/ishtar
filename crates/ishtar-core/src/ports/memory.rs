//! Memory port (MEM-02, ADR-003/004): the seam between ISHTAR and
//! Mem_Gods.
//!
//! Mem_Gods owns facts, episodes, agent state, skills, and vectors;
//! ISHTAR never copies a skill body into Postgres. The port is free of
//! adapter types so the core crate never depends on the sidecar: the
//! `ishtar-memory` adapter maps its protocol DTOs and errors into the
//! shapes defined here.
//!
//! Scope semantics (ADR-004, verified against Mem_Gods schema v1): the
//! `fact` table has **no `scope` column** — the SQLite file is the fact
//! scope. One database file exists per scope (global, plus one per
//! project), and skills are read only from the global database. Callers
//! therefore name a [`ScopeRef`]; routing it to a database file is the
//! adapter's job, never a filter on individual fact rows.

use std::fmt;
use std::path::Path;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use uuid::Uuid;

use super::RepoError;
use super::audit_repository::NewAuditRecord;
use super::event_store::NewEvent;

/// Default token budget for one merged recall packet (MEM-02).
pub const DEFAULT_RECALL_BUDGET_TOKENS: u64 = 1_200;

/// Hard cap on one merged recall packet's token budget (MEM-02).
pub const MAX_RECALL_BUDGET_TOKENS: u64 = 4_000;

/// A memory scope: the global database, or one project's database.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ScopeRef {
    /// The global scope: global facts/agent state plus the skill catalog.
    Global,
    /// A single ISHTAR project's scope, keyed by the project UUID.
    Project(Uuid),
}

impl ScopeRef {
    /// Stable string label used on items and in APIs:
    /// `global` or `project:<uuid>`.
    pub fn label(self) -> String {
        match self {
            ScopeRef::Global => "global".to_owned(),
            ScopeRef::Project(project_id) => format!("project:{project_id}"),
        }
    }

    /// Stored kind in `memory_scopes`: `global` or `project`.
    pub fn kind(self) -> &'static str {
        match self {
            ScopeRef::Global => "global",
            ScopeRef::Project(_) => "project",
        }
    }

    /// The owning project, for a project scope.
    pub fn project_id(self) -> Option<Uuid> {
        match self {
            ScopeRef::Global => None,
            ScopeRef::Project(project_id) => Some(project_id),
        }
    }

    /// Parse a [`ScopeRef::label`]. Returns `None` for anything that is
    /// neither `global` nor `project:<uuid>`.
    pub fn parse_label(value: &str) -> Option<Self> {
        if value == "global" {
            return Some(ScopeRef::Global);
        }
        let uuid = value.strip_prefix("project:")?;
        Uuid::parse_str(uuid).ok().map(ScopeRef::Project)
    }
}

impl fmt::Display for ScopeRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.label())
    }
}

impl std::str::FromStr for ScopeRef {
    type Err = MemoryError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        ScopeRef::parse_label(value)
            .ok_or_else(|| MemoryError::InvalidParams(format!("invalid memory scope {value:?}")))
    }
}

impl Serialize for ScopeRef {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.label())
    }
}

impl<'de> Deserialize<'de> for ScopeRef {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let label = String::deserialize(deserializer)?;
        ScopeRef::parse_label(&label)
            .ok_or_else(|| serde::de::Error::custom(format!("invalid memory scope {label:?}")))
    }
}

/// Error returned by every memory-port call. The sidecar adapter maps
/// its wire errors into these variants; callers never see JSON-RPC or
/// sidecar process details.
#[derive(Clone, Debug, thiserror::Error, PartialEq)]
pub enum MemoryError {
    /// The sidecar is not running (or restart attempts are exhausted).
    /// Memory-dependent features must degrade explicitly.
    #[error("memory unavailable: {0}")]
    Unavailable(String),
    /// A call exceeded its deadline; the supervisor itself stays healthy.
    #[error("memory timeout after {timeout_ms} ms")]
    Timeout {
        /// Deadline that expired, in milliseconds.
        timeout_ms: u64,
    },
    /// The request was rejected as invalid (bad scope, oversized, …).
    #[error("invalid memory request: {0}")]
    InvalidParams(String),
    /// The requested item does not exist in that scope database.
    #[error("memory item not found: {0}")]
    NotFound(String),
    /// A write statement matched a suspected-secret pattern (MEM-05 writes;
    /// carried here so the port's error set is total from the start).
    #[error("secret detected: {0}")]
    SecretDetected(String),
    /// The sidecar sent bytes that do not match the typed protocol.
    #[error("memory protocol error: {0}")]
    Protocol(String),
    /// Local scope routing/storage failure (filesystem or the
    /// `memory_scopes` mirror in Postgres).
    #[error("memory storage error: {0}")]
    Storage(String),
    /// Any other error reported by the sidecar.
    #[error("memory remote error {code}: {message}")]
    Remote {
        /// Sidecar JSON-RPC error code.
        code: i64,
        /// Human-readable sidecar error message.
        message: String,
    },
}

impl MemoryError {
    /// Stable code for API envelopes, persisted metadata, and events.
    pub fn code(&self) -> &'static str {
        match self {
            MemoryError::Unavailable(_) => "memory_unavailable",
            MemoryError::Timeout { .. } => "memory_timeout",
            MemoryError::InvalidParams(_) => "invalid_memory_request",
            MemoryError::NotFound(_) => "memory_not_found",
            MemoryError::SecretDetected(_) => "secret_detected",
            MemoryError::Protocol(_) => "memory_protocol_error",
            MemoryError::Storage(_) => "memory_storage_error",
            MemoryError::Remote { .. } => "memory_remote_error",
        }
    }
}

/// One memory item as offered by recall/search/get_fact. `scope` is the
/// [`ScopeRef::label`] of the database the item came from (the DB file
/// is the scope; there is no per-fact scope column to filter on).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct MemoryItem {
    /// Item kind: `fact`, `skill`, `agent`, …
    pub kind: String,
    /// Database-local id within its scope.
    pub id: i64,
    /// Retrievable text (fact statement, skill body, agent-state body).
    #[serde(default)]
    pub text: String,
    /// Retrieval score in the sidecar's native ranking.
    #[serde(default)]
    pub score: f64,
    /// Why this item was offered (e.g. `T0:identity`, `T1:ham=12`).
    #[serde(default)]
    pub why: String,
    /// Estimated token cost of `text`.
    #[serde(default)]
    pub tokens: u64,
    /// Scope label of the database the item was read from.
    #[serde(default)]
    pub scope: String,
    /// Full fact statement, when the item carries fact detail.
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
    /// When the statement became true (unix ms).
    #[serde(default)]
    pub valid_from: Option<i64>,
    /// When the statement stopped being true (unix ms).
    #[serde(default)]
    pub valid_to: Option<i64>,
    /// When ISHTAR started believing it (unix ms).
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

/// Request for one merged recall across the global scope and (when a
/// project is given) that project's scope. This is the shape MEM-03's
/// chat injection builds from a session.
#[derive(Clone, Debug, PartialEq)]
pub struct RecallRequest {
    /// Project whose scope joins the global scope, or `None` for a
    /// global-only recall.
    pub project_id: Option<Uuid>,
    /// Natural-language query.
    pub query: String,
    /// Token budget for the merged packet; `None` uses
    /// [`DEFAULT_RECALL_BUDGET_TOKENS`]. Always capped at
    /// [`MAX_RECALL_BUDGET_TOKENS`].
    pub budget_tokens: Option<u64>,
    /// Whether trigger/explicit skill hits may be included (skills are
    /// only ever read from the global database).
    pub include_skills: bool,
}

impl RecallRequest {
    /// Effective merged-packet budget: default 1,200, capped at 4,000.
    pub fn effective_budget_tokens(&self) -> u64 {
        self.budget_tokens
            .unwrap_or(DEFAULT_RECALL_BUDGET_TOKENS)
            .min(MAX_RECALL_BUDGET_TOKENS)
    }
}

/// A merged recall packet: global T0 items first, then explicit skills,
/// then facts by native score, deduplicated by `(scope, kind, id)` and
/// fitted within the request's token budget.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RecallPacket {
    /// Items within budget, in merge order.
    #[serde(default)]
    pub items: Vec<MemoryItem>,
    /// Total estimated tokens of the returned items.
    #[serde(default)]
    pub tokens: u64,
    /// True when any attempted scope failed (or reported itself
    /// degraded) while another scope still answered.
    #[serde(default)]
    pub degraded: bool,
    /// Scopes the packet was assembled from (attempted scopes, in
    /// global-first order).
    #[serde(default)]
    pub scopes: Vec<ScopeRef>,
    /// Non-fatal degradation notes (e.g. one scope's failure), safe to
    /// surface or log; contains no memory text.
    #[serde(default)]
    pub warnings: Vec<String>,
}

/// Skill catalog entry (no body), always read from the global database.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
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
    /// True when the skill has been retired.
    #[serde(default)]
    pub retired: bool,
}

/// Full skill definition, returned only by `get_skill`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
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
    /// True when the skill has been retired.
    #[serde(default)]
    pub retired: bool,
}

/// The memory read port (MEM-02). Writes (`remember`/`correct`/…) are
/// MEM-05 and deliberately absent here; this package is read-only.
#[async_trait]
pub trait MemoryPort: Send + Sync {
    /// Recall across GLOBAL + the request's project scope, merged per
    /// the MEM-02 rules. A single scope failing degrades the packet
    /// (`degraded: true` plus a warning); every attempted scope failing
    /// is [`MemoryError::Unavailable`].
    async fn recall(&self, request: RecallRequest) -> Result<RecallPacket, MemoryError>;
    /// Ranked search within one scope's database.
    async fn search(
        &self,
        scope: ScopeRef,
        query: &str,
        limit: u64,
    ) -> Result<Vec<MemoryItem>, MemoryError>;
    /// Fetch one fact by its database-local id within one scope.
    async fn get_fact(&self, scope: ScopeRef, id: i64) -> Result<Option<MemoryItem>, MemoryError>;
    /// List the skill catalog. Always reads the **global** database;
    /// project databases do not duplicate skills.
    async fn list_skills(&self) -> Result<Vec<SkillSummary>, MemoryError>;
    /// Fetch one skill (with body) from the global database.
    async fn get_skill(&self, id: i64) -> Result<Option<SkillDetail>, MemoryError>;
}

/// One persisted retrieval (`memory_retrievals` row, MEM-03): the
/// provenance record for one recall packet supplied to one chat turn
/// (or, from Phase 4, one task execution). `scope` names the scopes the
/// packet was assembled from (comma-joined [`ScopeRef::label`]s, e.g.
/// `global,project:<uuid>`); there is deliberately one row per packet,
/// not one row per scope, so a message links to exactly one retrieval.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MemoryRetrieval {
    /// Row id; linked from `messages.metadata.memory_retrieval_id`.
    pub id: Uuid,
    /// Session the retrieval served, when chat-originated.
    pub session_id: Option<Uuid>,
    /// Task the retrieval served (Phase 4; always `NULL` for chat).
    pub task_id: Option<Uuid>,
    /// Project whose scope joined the packet, when any.
    pub project_id: Option<Uuid>,
    /// Comma-joined scope labels the packet was assembled from.
    pub scope: String,
    /// The query that produced the packet (the original user text).
    pub query: String,
    /// The recalled items, in packet order.
    #[serde(default)]
    pub items: Vec<MemoryItem>,
    /// Total estimated tokens of the returned items.
    #[serde(default)]
    pub tokens: i64,
    /// True when any attempted scope failed/degraded during recall.
    #[serde(default)]
    pub degraded: bool,
    /// When the retrieval was recorded.
    pub created_at: DateTime<Utc>,
}

/// Input to persist one retrieval packet. The id and timestamp are
/// assigned by the store.
#[derive(Clone, Debug, PartialEq)]
pub struct NewMemoryRetrieval {
    /// Session the retrieval serves (chat), or `None` for task-only use.
    pub session_id: Option<Uuid>,
    /// Task the retrieval serves (Phase 4); `None` for chat turns.
    pub task_id: Option<Uuid>,
    /// Project whose scope joined the packet, when any.
    pub project_id: Option<Uuid>,
    /// Comma-joined scope labels the packet was assembled from.
    pub scope: String,
    /// The query that produced the packet.
    pub query: String,
    /// The recalled items, in packet order.
    pub items: Vec<MemoryItem>,
    /// Total estimated tokens of the returned items.
    pub tokens: u64,
    /// True when any attempted scope failed/degraded during recall.
    pub degraded: bool,
}

/// Persistence port for `memory_retrievals` provenance rows (MEM-03).
/// Mem_Gods owns the memories themselves; this table only records what
/// was retrieved, for whom, and when.
#[async_trait]
pub trait MemoryRetrievalRepository: Send + Sync {
    /// Insert one retrieval row and return it (id/timestamp assigned).
    async fn create(&self, new: NewMemoryRetrieval) -> Result<MemoryRetrieval, RepoError>;

    /// Fetch one retrieval by id.
    async fn get(&self, id: Uuid) -> Result<Option<MemoryRetrieval>, RepoError>;

    /// List retrievals, newest first, optionally filtered by session
    /// and/or task (both `None` = unfiltered, capped by `limit`).
    async fn list(
        &self,
        session_id: Option<Uuid>,
        task_id: Option<Uuid>,
        limit: u64,
    ) -> Result<Vec<MemoryRetrieval>, RepoError>;
}

/// Result of a sidecar `remember` write (MEM-05 write port): the
/// created (or replayed/deduplicated) fact and whether this call
/// created it.
#[derive(Clone, Debug, PartialEq)]
pub struct RememberedFact {
    /// The fact now current in the scope database.
    pub item: MemoryItem,
    /// False on a sidecar idempotency replay or normalized-duplicate hit.
    pub created: bool,
}

/// Result of a sidecar `correct` write (MEM-05 write port): the new
/// challenger fact plus the supersession outcome (`corrected`,
/// `superseded`, `tension`, or `replayed` on an idempotency replay).
#[derive(Clone, Debug, PartialEq)]
pub struct CorrectedFact {
    /// The newly created fact that replaces the old belief.
    pub item: MemoryItem,
    /// Supersession outcome reported by the sidecar.
    pub outcome: String,
}

/// The memory **write** port (MEM-05). Deliberately separate from the
/// read-only [`MemoryPort`]: agents get no access to this port in
/// Phase 3, only the authenticated local user's audited write service
/// does. Implementations go through the supervised Mem_Gods sidecar —
/// ISHTAR never writes SQLite files directly.
#[async_trait]
pub trait MemoryWritePort: Send + Sync {
    /// Remember one human-authored fact in one scope. The
    /// `idempotency_key` is the sidecar-replay key (namespaced by the
    /// admin service); a replay returns the originally created row.
    async fn remember(
        &self,
        scope: ScopeRef,
        statement: &str,
        kind: &str,
        source: Option<&str>,
        idempotency_key: &str,
    ) -> Result<RememberedFact, MemoryError>;

    /// Correct one fact: create the replacement statement and retire
    /// the old fact reversibly (the old row is never deleted).
    async fn correct(
        &self,
        scope: ScopeRef,
        old_id: i64,
        statement: &str,
        actor: &str,
        idempotency_key: &str,
    ) -> Result<CorrectedFact, MemoryError>;

    /// Reverse a retirement (correction or archive): clears the
    /// fact's `tx_to` so the old belief is current again.
    async fn reverse(&self, scope: ScopeRef, fact_id: i64, actor: &str) -> Result<(), MemoryError>;

    /// Archive one fact: set its `tx_to` so it hides from current
    /// recall (reversible via [`MemoryWritePort::reverse`]).
    async fn archive(&self, scope: ScopeRef, fact_id: i64, actor: &str) -> Result<(), MemoryError>;

    /// Fetch one fact for before/after snapshots and retired checks.
    async fn get_fact(&self, scope: ScopeRef, id: i64) -> Result<Option<MemoryItem>, MemoryError>;
}

/// One persisted `memory_corrections` row (MEM-05): the local audit
/// record of one sidecar-confirmed write. `before`/`after` are full
/// fact snapshots for the local user only; events and `audit_logs`
/// payloads carry ids/actions, never statement text.
#[derive(Clone, Debug, PartialEq)]
pub struct MemoryCorrection {
    /// Row id (also the `memory.corrected` event aggregate id).
    pub id: Uuid,
    /// Scope label the write targeted.
    pub scope: String,
    /// Mem_Gods table the fact lives in (`fact` in Phase 3).
    pub mem_table: String,
    /// Database-local fact id the action targeted. For `correct` this
    /// is the *old* fact id (the `after` snapshot carries the new
    /// fact); for `remember` it is the created fact id.
    pub mem_id: i64,
    /// `remember`, `correct`, `reverse`, or `archive`.
    pub action: String,
    /// Why the write happened (1–500 chars, secret-screened).
    pub reason: String,
    /// Fact snapshot before the write, when one existed.
    pub before: Option<Value>,
    /// Fact snapshot after the write.
    pub after: Option<Value>,
    /// Who issued the write (the local user in Phase 3).
    pub actor: String,
    /// When the local record was written.
    pub created_at: DateTime<Utc>,
}

/// Input for one `memory_corrections` insert. The id is assigned by
/// the caller so the correction, its audit row, and its event can
/// share one correlation id.
#[derive(Clone, Debug, PartialEq)]
pub struct NewMemoryCorrection {
    /// Row id (UUIDv7); also the event aggregate id.
    pub id: Uuid,
    /// Scope label the write targeted.
    pub scope: String,
    /// Mem_Gods table (`fact` in Phase 3).
    pub mem_table: String,
    /// Targeted fact id (see [`MemoryCorrection::mem_id`]).
    pub mem_id: i64,
    /// `remember`, `correct`, `reverse`, or `archive`.
    pub action: String,
    /// Why the write happened.
    pub reason: String,
    /// Fact snapshot before the write, when one existed.
    pub before: Option<Value>,
    /// Fact snapshot after the write.
    pub after: Option<Value>,
    /// Who issued the write.
    pub actor: String,
}

/// One stored `idempotency_keys` replay record (MEM-05 reuses the
/// global table): the namespaced key, its route, the SHA-256 of the
/// canonical request, and the exact response body to replay.
#[derive(Clone, Debug, PartialEq)]
pub struct StoredIdempotencyRecord {
    /// Namespaced store key (`memory.<action>:<actor>:<key>`).
    pub key: String,
    /// Route the key was recorded for.
    pub route: String,
    /// Hex SHA-256 of the canonical request payload.
    pub request_hash: String,
    /// Stored response JSON, replayed verbatim.
    pub response: Value,
}

/// Input to record one idempotency replay entry in the same
/// transaction as the correction/audit/event writes.
#[derive(Clone, Debug, PartialEq)]
pub struct NewIdempotencyRecord {
    /// Namespaced store key.
    pub key: String,
    /// Route the key is recorded for.
    pub route: String,
    /// Hex SHA-256 of the canonical request payload.
    pub request_hash: String,
    /// Response JSON to replay.
    pub response: Value,
}

/// The atomic local record of one sidecar-confirmed memory write
/// (MEM-05): correction row + audit row + `memory.corrected` event +
/// idempotency record, committed in one transaction and published
/// after commit (persist before broadcast, ADR-006).
#[derive(Clone, Debug)]
pub struct RecordMemoryWrite {
    /// The `memory_corrections` row (snapshots included).
    pub correction: NewMemoryCorrection,
    /// The `audit_logs` row (redacted payload: no statement text).
    pub audit: NewAuditRecord,
    /// The `memory.corrected` event (aggregate = correction id).
    pub event: NewEvent,
    /// The idempotency replay record for this write.
    pub idempotency: NewIdempotencyRecord,
}

/// Persistence port for MEM-05 write bookkeeping. Implementations
/// must write correction + audit + event + idempotency in one
/// transaction; a conflicting idempotency key surfaces as
/// [`RepoError::Conflict`] so the service can replay the stored
/// response instead of duplicating the write.
#[async_trait]
pub trait MemoryAdminRepository: Send + Sync {
    /// Whether `scope` accepts writes. Global is always writable; a
    /// project scope is writable only while the project exists and
    /// is `active` (unknown or archived projects are not).
    async fn scope_is_writable(&self, scope: ScopeRef) -> Result<bool, RepoError>;

    /// Look up a stored idempotency record by its namespaced key.
    async fn idempotency_lookup(
        &self,
        key: &str,
    ) -> Result<Option<StoredIdempotencyRecord>, RepoError>;

    /// Atomically record one confirmed write and return its
    /// correction row. Publishing the event happens after commit,
    /// inside the implementation.
    async fn record_write(&self, write: RecordMemoryWrite) -> Result<MemoryCorrection, RepoError>;
}

/// One `memory_scopes` row: Postgres' mirror of a Mem_Gods database
/// file. The database file itself (under `MEM_GODS_DB_ROOT`) is created
/// and owned by the sidecar; this row only records where it lives.
#[derive(Clone, Debug, PartialEq)]
pub struct MemoryScope {
    /// Row id.
    pub id: Uuid,
    /// The scope this database file serves.
    pub scope: ScopeRef,
    /// Database file path as recorded by the router.
    pub db_path: String,
    /// When the row was created.
    pub created_at: DateTime<Utc>,
}

/// Persistence port for the `memory_scopes` mirror table. Implementations
/// are idempotent (`ensure`): racing callers converge on one row per
/// scope, and for projects the foreign key to `projects` means a scope
/// row can only be recorded for a real project.
#[async_trait]
pub trait MemoryScopeRepository: Send + Sync {
    /// Fetch the recorded scope row, if one exists yet.
    async fn get(&self, scope: ScopeRef) -> Result<Option<MemoryScope>, RepoError>;
    /// Record (or refresh the path of) the scope row for `scope`,
    /// creating it on first use. Returns the stored row.
    async fn ensure(&self, scope: ScopeRef, db_path: &Path) -> Result<MemoryScope, RepoError>;
    /// List every recorded scope row.
    async fn list(&self) -> Result<Vec<MemoryScope>, RepoError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_labels_round_trip() {
        let project = Uuid::now_v7();
        assert_eq!(ScopeRef::Global.label(), "global");
        assert_eq!(ScopeRef::Global.kind(), "global");
        assert_eq!(ScopeRef::Global.project_id(), None);
        assert_eq!(
            ScopeRef::Project(project).label(),
            format!("project:{project}")
        );
        assert_eq!(ScopeRef::Project(project).kind(), "project");
        assert_eq!(ScopeRef::Project(project).project_id(), Some(project));

        assert_eq!(ScopeRef::parse_label("global"), Some(ScopeRef::Global));
        assert_eq!(
            ScopeRef::parse_label(&format!("project:{project}")),
            Some(ScopeRef::Project(project))
        );
        assert_eq!(ScopeRef::parse_label("project:nope"), None);
        assert_eq!(ScopeRef::parse_label("tenant:x"), None);
        assert_eq!(ScopeRef::parse_label(""), None);
        assert_eq!("global".parse::<ScopeRef>().unwrap(), ScopeRef::Global);
        assert!("bogus".parse::<ScopeRef>().is_err());
    }

    #[test]
    fn scope_ref_serializes_as_its_label() {
        let project = Uuid::now_v7();
        let value = serde_json::to_value(ScopeRef::Project(project)).unwrap();
        assert_eq!(value, serde_json::json!(format!("project:{project}")));
        let parsed: ScopeRef = serde_json::from_value(value).unwrap();
        assert_eq!(parsed, ScopeRef::Project(project));
        assert_eq!(
            serde_json::to_value(ScopeRef::Global).unwrap(),
            serde_json::json!("global")
        );
    }

    #[test]
    fn recall_budget_defaults_and_caps() {
        let request = |budget_tokens| RecallRequest {
            project_id: None,
            query: "q".to_owned(),
            budget_tokens,
            include_skills: true,
        };
        assert_eq!(request(None).effective_budget_tokens(), 1_200);
        assert_eq!(request(Some(50)).effective_budget_tokens(), 50);
        assert_eq!(request(Some(99_999)).effective_budget_tokens(), 4_000);
        assert_eq!(request(Some(0)).effective_budget_tokens(), 0);
    }
}
