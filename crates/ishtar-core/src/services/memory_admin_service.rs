//! Memory write and correction policy (MEM-05): the narrow, audited
//! write path for human-authored memory.
//!
//! Only the authenticated local user can write through the API — the
//! route layer sits behind the bearer-token middleware, and this
//! service rejects actor labels that name an agent. Agents cannot
//! call write methods in Phase 3 (Phase 4 adds an approval-gated
//! `memory.remember` tool); reads stay on the separate, read-only
//! `MemoryPort`, and writes never leak into it.
//!
//! Every write follows the same order:
//!
//! 1. Validate (statement 1–2,000 chars, reason 1–500 chars,
//!    `Idempotency-Key` present) and secret-screen the statement and
//!    reason **before** any sidecar call. A suspected secret is
//!    rejected with the pattern class only, never the value.
//! 2. Replay check against the `idempotency_keys` store (namespaced
//!    keys): a byte-identical retry returns the stored response with
//!    no duplicate fact, correction, event, or audit row; the same
//!    key with a different payload is a 409-class conflict.
//! 3. Scope check: global always writable; a project scope only
//!    while the project exists and is active (unknown/archived
//!    project scopes are read-only here). For `correct`/`archive`
//!    the target fact must be current; for `reverse` it must be
//!    retired.
//! 4. Call the sidecar (`MemoryWritePort`). A sidecar failure is a
//!    `memory_write_failed` error and leaves **no** local correction,
//!    event, or audit row — local rows are written only after the
//!    sidecar confirms.
//! 5. Atomically persist correction + audit + `memory.corrected`
//!    event + idempotency record in one Postgres transaction,
//!    published after commit. If that local persistence fails the
//!    API errors (500-class) even though the sidecar write already
//!    happened; the sidecar write is *not* rolled back (the plan
//!    requires no half-written local audit, not sidecar rollback),
//!    and a client retry under the same key replays through the
//!    sidecar's own idempotency record for `remember`/`correct`.
//!
//! Corrections never delete the old fact row: they retire it
//! reversibly (`tx_to`), and `reverse` clears `tx_to` again.
//!
//! Reason policy for `archive`/`reverse`: MEM-04's UI sends an
//! optional archive reason and no reverse reason, so both accept an
//! optional reason (validated and secret-screened when supplied)
//! and otherwise store an explicit generated reason
//! ([`ARCHIVE_DEFAULT_REASON`] / [`REVERSE_DEFAULT_REASON`]) — the
//! `memory_corrections.reason` column is NOT NULL 1–500, and the
//! stored reason must stay truthful about who/what produced it.
//!
//! Event/audit payloads carry scope, table, ids, action, and actor
//! only — never full statement text and never secret values. Full
//! before/after snapshots live only in `memory_corrections` for the
//! local user.

use std::sync::Arc;

use chrono::Utc;
use ishtar_protocol::AggregateRef;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::ports::{
    MemoryAdminRepository, MemoryError, MemoryItem, MemoryWritePort, NewAuditRecord, NewEvent,
    NewIdempotencyRecord, NewMemoryCorrection, RecordMemoryWrite, RepoError, ScopeRef,
    StoredIdempotencyRecord,
};

/// Maximum statement length in chars (plan MEM-05).
pub const MAX_STATEMENT_CHARS: usize = 2_000;
/// Maximum reason length in chars (plan MEM-05; matches the
/// `memory_corrections` CHECK constraint).
pub const MAX_REASON_CHARS: usize = 500;
/// Maximum fact-kind length (mirrors the sidecar limit).
pub const MAX_KIND_CHARS: usize = 64;
/// Maximum `Idempotency-Key` length in chars.
pub const MAX_IDEMPOTENCY_KEY_CHARS: usize = 256;
/// Maximum actor label length in chars.
pub const MAX_ACTOR_CHARS: usize = 128;
/// Actor label for the authenticated local user (Phase 3 default).
pub const LOCAL_USER_ACTOR: &str = "user";
/// Generated `memory_corrections.reason` for an archive without one.
pub const ARCHIVE_DEFAULT_REASON: &str = "archived by the local user";
/// Generated `memory_corrections.reason` for a reversal without one.
pub const REVERSE_DEFAULT_REASON: &str = "reversal requested by the local user";
/// Mem_Gods table fact writes target in Phase 3.
pub const MEMORY_TABLE_FACT: &str = "fact";

/// Errors returned by the memory write service. The route layer maps
/// each variant onto its HTTP status and stable error code.
#[derive(Debug, thiserror::Error)]
pub enum MemoryAdminError {
    #[error("validation failed: {0}")]
    Validation(String),
    /// Suspected secret; the payload is the pattern class only
    /// (e.g. `aws_access_key`), never the matched value.
    #[error("secret detected: {0}")]
    SecretDetected(String),
    #[error("{0}")]
    ScopeNotWritable(String),
    #[error("{0}")]
    FactRetired(String),
    #[error("{0}")]
    FactNotRetired(String),
    #[error("memory item not found: {0}")]
    NotFound(String),
    #[error("Idempotency-Key was already used with a different request")]
    IdempotencyConflict,
    #[error("agents cannot write memory in Phase 3")]
    AgentActorRejected,
    /// The sidecar write failed; no local rows were written.
    #[error("memory write failed: {0}")]
    MemoryWriteFailed(String),
    /// Local persistence failed after the sidecar confirmed.
    #[error(transparent)]
    Repo(#[from] RepoError),
}

impl MemoryAdminError {
    /// Stable code for API envelopes, persisted metadata, and events.
    pub fn code(&self) -> &'static str {
        match self {
            MemoryAdminError::Validation(_) => "validation_error",
            MemoryAdminError::SecretDetected(_) => "secret_detected",
            MemoryAdminError::ScopeNotWritable(_) => "scope_not_writable",
            MemoryAdminError::FactRetired(_) => "memory_fact_retired",
            MemoryAdminError::FactNotRetired(_) => "memory_fact_not_retired",
            MemoryAdminError::NotFound(_) => "memory_not_found",
            MemoryAdminError::IdempotencyConflict => "idempotency_conflict",
            MemoryAdminError::AgentActorRejected => "agent_write_not_allowed",
            MemoryAdminError::MemoryWriteFailed(_) => "memory_write_failed",
            MemoryAdminError::Repo(RepoError::Validation(_)) => "validation_error",
            MemoryAdminError::Repo(RepoError::NotFound) => "memory_not_found",
            MemoryAdminError::Repo(RepoError::Conflict(_)) => "idempotency_conflict",
            MemoryAdminError::Repo(RepoError::VersionConflict { .. }) => "version_conflict",
            MemoryAdminError::Repo(RepoError::Database(_)) => "internal_error",
        }
    }
}

/// Input to [`MemoryAdminService::remember`].
#[derive(Clone, Debug, PartialEq)]
pub struct RememberMemoryRequest {
    /// Target scope (global, or one project's database).
    pub scope: ScopeRef,
    /// Human-authored statement (1–2,000 chars, secret-screened).
    pub statement: String,
    /// Fact kind; `None` defaults to `fact`.
    pub kind: Option<String>,
    /// Why this is being remembered (1–500 chars, stored).
    pub reason: String,
    /// Actor label; `None` means the local user. MEM-04 sends
    /// `"user"`; agent actors are rejected in Phase 3.
    pub actor: Option<String>,
    /// Client `Idempotency-Key` (required, from the header).
    pub idempotency_key: String,
}

/// Input to [`MemoryAdminService::correct`].
#[derive(Clone, Debug, PartialEq)]
pub struct CorrectMemoryRequest {
    /// Target scope.
    pub scope: ScopeRef,
    /// Database-local id of the fact being corrected (must be current).
    pub old_id: i64,
    /// Replacement statement (1–2,000 chars, secret-screened).
    pub statement: String,
    /// Why this is changing (1–500 chars, stored).
    pub reason: String,
    /// Actor label; `None` means the local user.
    pub actor: Option<String>,
    /// Client `Idempotency-Key` (required, from the header).
    pub idempotency_key: String,
}

/// Input to [`MemoryAdminService::archive`].
#[derive(Clone, Debug, PartialEq)]
pub struct ArchiveMemoryRequest {
    /// Target scope.
    pub scope: ScopeRef,
    /// Database-local fact id to archive (must be current).
    pub fact_id: i64,
    /// Optional reason; defaults to [`ARCHIVE_DEFAULT_REASON`].
    pub reason: Option<String>,
    /// Actor label; `None` means the local user.
    pub actor: Option<String>,
    /// Client `Idempotency-Key` (required, from the header).
    pub idempotency_key: String,
}

/// Input to [`MemoryAdminService::reverse`].
#[derive(Clone, Debug, PartialEq)]
pub struct ReverseMemoryRequest {
    /// Target scope.
    pub scope: ScopeRef,
    /// Database-local fact id to restore (must be retired).
    pub fact_id: i64,
    /// Optional reason; defaults to [`REVERSE_DEFAULT_REASON`].
    pub reason: Option<String>,
    /// Actor label; `None` means the local user.
    pub actor: Option<String>,
    /// Client `Idempotency-Key` (required, from the header).
    pub idempotency_key: String,
}

/// Outcome of a `remember` write (fresh or replayed).
#[derive(Clone, Debug, PartialEq)]
pub struct RememberOutcome {
    /// The fact now current in the scope.
    pub item: MemoryItem,
    /// Whether the sidecar created it on this call.
    pub created: bool,
    /// True when served from the idempotency store (no sidecar call,
    /// no new correction/event/audit rows).
    pub replayed: bool,
}

/// Outcome of a `correct` write (fresh or replayed).
#[derive(Clone, Debug, PartialEq)]
pub struct CorrectOutcome {
    /// The new fact replacing the old belief.
    pub item: MemoryItem,
    /// Supersession outcome (`corrected`, `replayed`, …).
    pub outcome: String,
    /// True when served from the idempotency store.
    pub replayed: bool,
}

/// Outcome of an `archive`/`reverse` write (fresh or replayed).
#[derive(Clone, Debug, PartialEq)]
pub struct RetireOutcome {
    /// True when served from the idempotency store.
    pub replayed: bool,
}

/// The audited memory write service (MEM-05). Holds only ports: the
/// sidecar write port and the Postgres bookkeeping repository.
/// Cheap to clone/build per request from `Arc`s in `AppState`.
#[derive(Clone)]
pub struct MemoryAdminService {
    writes: Arc<dyn MemoryWritePort>,
    repo: Arc<dyn MemoryAdminRepository>,
}

type AdminResult<T> = Result<T, MemoryAdminError>;

impl MemoryAdminService {
    /// Wire the service from its two ports.
    pub fn new(writes: Arc<dyn MemoryWritePort>, repo: Arc<dyn MemoryAdminRepository>) -> Self {
        Self { writes, repo }
    }

    /// Remember one fact: sidecar insert first, then (only on
    /// confirmation) the atomic correction/event/audit/idempotency
    /// record. A replay under the same key returns the stored
    /// response without touching the sidecar again.
    pub async fn remember(&self, request: RememberMemoryRequest) -> AdminResult<RememberOutcome> {
        let statement = validate_statement(&request.statement)?;
        let reason = validate_reason(&request.reason, "reason")?;
        let actor = normalize_actor(request.actor.as_deref())?;
        let kind = normalize_kind(request.kind.as_deref())?;
        let key = validate_idempotency_key(&request.idempotency_key)?;
        reject_secret(&statement)?;
        reject_secret(&reason)?;

        let scope = request.scope;
        let hash = request_hash(json!({
            "action": "remember",
            "scope": scope.label(),
            "statement": statement,
            "kind": kind,
            "reason": reason,
            "actor": actor,
        }));
        let store_key = store_key("remember", &actor, &key);
        if let Some(response) = self.replay(&store_key, &hash).await? {
            return parse_remember_response(&response).map(|mut outcome| {
                outcome.replayed = true;
                outcome
            });
        }
        self.ensure_writable(scope).await?;

        let remembered = self
            .writes
            .remember(scope, &statement, &kind, Some(&actor), &store_key)
            .await
            .map_err(map_write_error)?;
        let response = json!({ "item": remembered.item, "created": remembered.created });
        let write = build_record(RecordParts {
            action: "remember",
            scope,
            mem_id: remembered.item.id,
            reason: &reason,
            actor: &actor,
            before: None,
            after: Some(remembered.item.clone()),
            outcome: None,
            route: "POST /api/v1/memories/remember",
            hash: &hash,
            store_key: &store_key,
            response: response.clone(),
        });
        if let Some(replayed) = self.persist(write, &store_key, &hash).await? {
            return parse_remember_response(&replayed).map(|mut outcome| {
                outcome.replayed = true;
                outcome
            });
        }
        Ok(RememberOutcome {
            item: remembered.item,
            created: remembered.created,
            replayed: false,
        })
    }

    /// Correct one fact: retire the old belief reversibly and create
    /// the new one. The old fact must exist and be current.
    pub async fn correct(&self, request: CorrectMemoryRequest) -> AdminResult<CorrectOutcome> {
        let statement = validate_statement(&request.statement)?;
        let reason = validate_reason(&request.reason, "reason")?;
        let actor = normalize_actor(request.actor.as_deref())?;
        let key = validate_idempotency_key(&request.idempotency_key)?;
        reject_secret(&statement)?;
        reject_secret(&reason)?;

        let scope = request.scope;
        let hash = request_hash(json!({
            "action": "correct",
            "scope": scope.label(),
            "old_id": request.old_id,
            "statement": statement,
            "reason": reason,
            "actor": actor,
        }));
        let store_key = store_key("correct", &actor, &key);
        if let Some(response) = self.replay(&store_key, &hash).await? {
            return parse_correct_response(&response).map(|mut outcome| {
                outcome.replayed = true;
                outcome
            });
        }
        self.ensure_writable(scope).await?;
        let before = self.current_fact(scope, request.old_id).await?;

        let corrected = self
            .writes
            .correct(scope, request.old_id, &statement, &actor, &store_key)
            .await
            .map_err(map_write_error)?;
        let response = json!({ "item": corrected.item, "outcome": corrected.outcome });
        let write = build_record(RecordParts {
            action: "correct",
            scope,
            mem_id: request.old_id,
            reason: &reason,
            actor: &actor,
            before: Some(before),
            after: Some(corrected.item.clone()),
            outcome: Some(&corrected.outcome),
            route: "POST /api/v1/memories/correct",
            hash: &hash,
            store_key: &store_key,
            response,
        });
        if let Some(replayed) = self.persist(write, &store_key, &hash).await? {
            return parse_correct_response(&replayed).map(|mut outcome| {
                outcome.replayed = true;
                outcome
            });
        }
        Ok(CorrectOutcome {
            item: corrected.item,
            outcome: corrected.outcome,
            replayed: false,
        })
    }

    /// Archive one fact (sets `tx_to`, hiding it from current
    /// recall). The fact must be current.
    pub async fn archive(&self, request: ArchiveMemoryRequest) -> AdminResult<RetireOutcome> {
        let actor = normalize_actor(request.actor.as_deref())?;
        let reason = optional_reason(request.reason.as_deref(), ARCHIVE_DEFAULT_REASON)?;
        let key = validate_idempotency_key(&request.idempotency_key)?;
        reject_secret(&reason)?;

        let scope = request.scope;
        let hash = request_hash(json!({
            "action": "archive",
            "scope": scope.label(),
            "fact_id": request.fact_id,
            "reason": reason,
            "actor": actor,
        }));
        let store_key = store_key("archive", &actor, &key);
        if let Some(response) = self.replay(&store_key, &hash).await? {
            let _ = response;
            return Ok(RetireOutcome { replayed: true });
        }
        self.ensure_writable(scope).await?;
        let before = self.current_fact(scope, request.fact_id).await?;

        self.writes
            .archive(scope, request.fact_id, &actor)
            .await
            .map_err(map_write_error)?;
        let after = self
            .after_snapshot(scope, request.fact_id, &before, true)
            .await;
        let write = build_record(RecordParts {
            action: "archive",
            scope,
            mem_id: request.fact_id,
            reason: &reason,
            actor: &actor,
            before: Some(before),
            after: Some(after),
            outcome: None,
            route: "POST /api/v1/memories/{id}/archive",
            hash: &hash,
            store_key: &store_key,
            response: json!({ "ok": true }),
        });
        if self.persist(write, &store_key, &hash).await?.is_some() {
            return Ok(RetireOutcome { replayed: true });
        }
        Ok(RetireOutcome { replayed: false })
    }

    /// Reverse a retirement: clear `tx_to` so the old belief is
    /// current again. The fact must currently be retired.
    pub async fn reverse(&self, request: ReverseMemoryRequest) -> AdminResult<RetireOutcome> {
        let actor = normalize_actor(request.actor.as_deref())?;
        let reason = optional_reason(request.reason.as_deref(), REVERSE_DEFAULT_REASON)?;
        let key = validate_idempotency_key(&request.idempotency_key)?;
        reject_secret(&reason)?;

        let scope = request.scope;
        let hash = request_hash(json!({
            "action": "reverse",
            "scope": scope.label(),
            "fact_id": request.fact_id,
            "reason": reason,
            "actor": actor,
        }));
        let store_key = store_key("reverse", &actor, &key);
        if let Some(response) = self.replay(&store_key, &hash).await? {
            let _ = response;
            return Ok(RetireOutcome { replayed: true });
        }
        self.ensure_writable(scope).await?;
        let before = self
            .writes
            .get_fact(scope, request.fact_id)
            .await
            .map_err(map_write_error)?
            .ok_or_else(|| {
                MemoryAdminError::NotFound(format!(
                    "fact {} not found in scope {}",
                    request.fact_id,
                    scope.label()
                ))
            })?;
        if before.tx_to.is_none() {
            return Err(MemoryAdminError::FactNotRetired(format!(
                "fact {} in scope {} is not retired; nothing to reverse",
                request.fact_id,
                scope.label()
            )));
        }

        self.writes
            .reverse(scope, request.fact_id, &actor)
            .await
            .map_err(map_write_error)?;
        let after = self
            .after_snapshot(scope, request.fact_id, &before, false)
            .await;
        let write = build_record(RecordParts {
            action: "reverse",
            scope,
            mem_id: request.fact_id,
            reason: &reason,
            actor: &actor,
            before: Some(before),
            after: Some(after),
            outcome: None,
            route: "POST /api/v1/memories/{id}/reverse",
            hash: &hash,
            store_key: &store_key,
            response: json!({ "ok": true }),
        });
        if self.persist(write, &store_key, &hash).await?.is_some() {
            return Ok(RetireOutcome { replayed: true });
        }
        Ok(RetireOutcome { replayed: false })
    }

    /// Stored response for a replay, or `None` to proceed. A stored
    /// record whose hash differs is a conflict (same key, different
    /// request) — never a silent replay.
    async fn replay(&self, store_key: &str, hash: &str) -> AdminResult<Option<Value>> {
        let Some(record) = self.repo.idempotency_lookup(store_key).await? else {
            return Ok(None);
        };
        if record.request_hash != hash {
            return Err(MemoryAdminError::IdempotencyConflict);
        }
        Ok(Some(record.response))
    }

    /// Atomically persist one confirmed write. Returns `Some` with
    /// the stored response when a concurrent identical request won
    /// the race (unique-violation on the idempotency key) — the
    /// caller then replays instead of duplicating rows.
    async fn persist(
        &self,
        write: RecordMemoryWrite,
        store_key: &str,
        hash: &str,
    ) -> AdminResult<Option<Value>> {
        match self.repo.record_write(write).await {
            Ok(_) => Ok(None),
            Err(RepoError::Conflict(_)) => {
                let record: Option<StoredIdempotencyRecord> =
                    self.repo.idempotency_lookup(store_key).await?;
                match record {
                    Some(record) if record.request_hash == hash => Ok(Some(record.response)),
                    _ => Err(MemoryAdminError::IdempotencyConflict),
                }
            }
            Err(error) => Err(error.into()),
        }
    }

    async fn ensure_writable(&self, scope: ScopeRef) -> AdminResult<()> {
        if self.repo.scope_is_writable(scope).await? {
            Ok(())
        } else {
            Err(MemoryAdminError::ScopeNotWritable(format!(
                "memory scope {} is not writable (unknown or archived project)",
                scope.label()
            )))
        }
    }

    /// Load a fact that must exist and be current (`tx_to` unset).
    async fn current_fact(&self, scope: ScopeRef, fact_id: i64) -> AdminResult<MemoryItem> {
        let item = self
            .writes
            .get_fact(scope, fact_id)
            .await
            .map_err(map_write_error)?
            .ok_or_else(|| {
                MemoryAdminError::NotFound(format!(
                    "fact {fact_id} not found in scope {}",
                    scope.label()
                ))
            })?;
        if item.tx_to.is_some() {
            return Err(MemoryAdminError::FactRetired(format!(
                "fact {fact_id} in scope {} is already retired",
                scope.label()
            )));
        }
        Ok(item)
    }

    /// Post-write snapshot for archive/reverse: re-read the fact the
    /// sidecar just changed; fall back to the before-snapshot with
    /// the retirement adjusted if the re-read fails (the sidecar
    /// write already confirmed — the local record must still land).
    async fn after_snapshot(
        &self,
        scope: ScopeRef,
        fact_id: i64,
        before: &MemoryItem,
        retiring: bool,
    ) -> MemoryItem {
        if let Ok(Some(item)) = self.writes.get_fact(scope, fact_id).await {
            return item;
        }
        let mut after = before.clone();
        if retiring {
            after.tx_to = Some(Utc::now().timestamp_millis());
        } else {
            after.tx_to = None;
            after.superseded_by = None;
        }
        after
    }
}

/// Parts of one [`RecordMemoryWrite`] (keeps `build_record` call
/// sites readable).
struct RecordParts<'a> {
    action: &'a str,
    scope: ScopeRef,
    mem_id: i64,
    reason: &'a str,
    actor: &'a str,
    before: Option<MemoryItem>,
    after: Option<MemoryItem>,
    outcome: Option<&'a str>,
    route: &'a str,
    hash: &'a str,
    store_key: &'a str,
    response: Value,
}

/// Assemble the atomic local record for one sidecar-confirmed write.
/// The correction id doubles as the event aggregate id. Audit and
/// event payloads carry ids/action/actor/reason only — no statement
/// text (snapshots live solely in `memory_corrections`).
fn build_record(parts: RecordParts<'_>) -> RecordMemoryWrite {
    let correction_id = Uuid::now_v7();
    let scope_label = parts.scope.label();
    let mut audit_payload = json!({
        "correction_id": correction_id,
        "scope": scope_label,
        "mem_table": MEMORY_TABLE_FACT,
        "mem_id": parts.mem_id,
        "action": parts.action,
        "actor": parts.actor,
        "reason": parts.reason,
    });
    if let Some(outcome) = parts.outcome {
        audit_payload["outcome"] = json!(outcome);
    }
    RecordMemoryWrite {
        correction: NewMemoryCorrection {
            id: correction_id,
            scope: scope_label.clone(),
            mem_table: MEMORY_TABLE_FACT.to_owned(),
            mem_id: parts.mem_id,
            action: parts.action.to_owned(),
            reason: parts.reason.to_owned(),
            before: parts.before.map(|item| snapshot(&item)),
            after: parts.after.map(|item| snapshot(&item)),
            actor: parts.actor.to_owned(),
        },
        audit: NewAuditRecord {
            actor_type: "user".to_owned(),
            actor_id: Some(parts.actor.to_owned()),
            action: format!("memory.{}", parts.action),
            target_type: "memory_fact".to_owned(),
            target_id: Some(parts.mem_id.to_string()),
            payload: audit_payload,
        },
        event: NewEvent::new(
            "memory.corrected",
            AggregateRef {
                r#type: "memory_correction".to_owned(),
                id: correction_id,
            },
            json!({
                "correction_id": correction_id,
                "scope": scope_label,
                "mem_table": MEMORY_TABLE_FACT,
                "mem_id": parts.mem_id,
                "action": parts.action,
                "actor": parts.actor,
            }),
        ),
        idempotency: NewIdempotencyRecord {
            key: parts.store_key.to_owned(),
            route: parts.route.to_owned(),
            request_hash: parts.hash.to_owned(),
            response: parts.response,
        },
    }
}

fn snapshot(item: &MemoryItem) -> Value {
    serde_json::to_value(item).unwrap_or(Value::Null)
}

/// Hex SHA-256 of the canonical JSON request payload. Deterministic
/// across processes/restarts (serde_json object keys are sorted), so
/// a stored hash can be compared on any later request.
fn request_hash(payload: Value) -> String {
    let canonical = serde_json::to_string(&payload).unwrap_or_default();
    let digest = Sha256::digest(canonical.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Namespaced idempotency store key: action + actor + client key, so
/// the same client key cannot collide across operations (and the
/// sidecar replay key, which is this same string, is equally safe).
fn store_key(action: &str, actor: &str, client_key: &str) -> String {
    format!("memory.{action}:{actor}:{client_key}")
}

/// Map a sidecar/port failure onto the write service's error set,
/// normalizing sidecar secret rejections to the bare pattern class.
fn map_write_error(error: MemoryError) -> MemoryAdminError {
    match error {
        MemoryError::SecretDetected(message) => {
            MemoryAdminError::SecretDetected(secret_class_of(&message))
        }
        MemoryError::NotFound(message) => MemoryAdminError::NotFound(message),
        MemoryError::InvalidParams(message) => MemoryAdminError::Validation(message),
        other => MemoryAdminError::MemoryWriteFailed(other.to_string()),
    }
}

fn secret_class_of(message: &str) -> String {
    let trimmed = message.trim();
    let class = trimmed
        .strip_prefix("secret_detected:")
        .map(str::trim)
        .unwrap_or(trimmed);
    if class.is_empty() {
        "unknown".to_owned()
    } else {
        class.to_owned()
    }
}

fn reject_secret(text: &str) -> AdminResult<()> {
    match suspected_secret_class(text) {
        Some(class) => Err(MemoryAdminError::SecretDetected(class.to_owned())),
        None => Ok(()),
    }
}

fn validate_statement(raw: &str) -> AdminResult<String> {
    let statement = raw.trim();
    let chars = statement.chars().count();
    if chars == 0 {
        return Err(MemoryAdminError::Validation(
            "statement must not be empty".to_owned(),
        ));
    }
    if chars > MAX_STATEMENT_CHARS {
        return Err(MemoryAdminError::Validation(format!(
            "statement is {chars} chars; maximum is {MAX_STATEMENT_CHARS}"
        )));
    }
    Ok(statement.to_owned())
}

fn validate_reason(raw: &str, field: &str) -> AdminResult<String> {
    let reason = raw.trim();
    let chars = reason.chars().count();
    if chars == 0 {
        return Err(MemoryAdminError::Validation(format!(
            "{field} must not be empty"
        )));
    }
    if chars > MAX_REASON_CHARS {
        return Err(MemoryAdminError::Validation(format!(
            "{field} is {chars} chars; maximum is {MAX_REASON_CHARS}"
        )));
    }
    Ok(reason.to_owned())
}

/// Optional reason (archive/reverse): a supplied non-blank value is
/// validated like a required reason; blank/absent uses the explicit
/// generated default so the stored reason stays truthful.
fn optional_reason(raw: Option<&str>, default: &str) -> AdminResult<String> {
    match raw.map(str::trim).filter(|value| !value.is_empty()) {
        Some(value) => validate_reason(value, "reason"),
        None => Ok(default.to_owned()),
    }
}

fn validate_idempotency_key(raw: &str) -> AdminResult<String> {
    let key = raw.trim();
    if key.is_empty() {
        return Err(MemoryAdminError::Validation(
            "Idempotency-Key header is required".to_owned(),
        ));
    }
    if key.chars().count() > MAX_IDEMPOTENCY_KEY_CHARS {
        return Err(MemoryAdminError::Validation(format!(
            "Idempotency-Key is too long; maximum is {MAX_IDEMPOTENCY_KEY_CHARS} chars"
        )));
    }
    Ok(key.to_owned())
}

fn normalize_kind(raw: Option<&str>) -> AdminResult<String> {
    let kind = raw.map(str::trim).filter(|value| !value.is_empty());
    match kind {
        None => Ok("fact".to_owned()),
        Some(kind) if kind.chars().count() > MAX_KIND_CHARS => Err(MemoryAdminError::Validation(
            format!("kind is too long; maximum is {MAX_KIND_CHARS} chars"),
        )),
        Some(kind) => Ok(kind.to_owned()),
    }
}

/// Only the authenticated local user writes in Phase 3. The label is
/// stored for audit; agent actors are rejected outright (the Phase 4
/// agent tool will come through approvals, not this service).
fn normalize_actor(raw: Option<&str>) -> AdminResult<String> {
    let actor = raw.map(str::trim).filter(|value| !value.is_empty());
    let actor = match actor {
        None => LOCAL_USER_ACTOR.to_owned(),
        Some(value) => {
            if value.chars().count() > MAX_ACTOR_CHARS {
                return Err(MemoryAdminError::Validation(format!(
                    "actor is too long; maximum is {MAX_ACTOR_CHARS} chars"
                )));
            }
            if value.to_ascii_lowercase().starts_with("agent") {
                return Err(MemoryAdminError::AgentActorRejected);
            }
            value.to_owned()
        }
    };
    Ok(actor)
}

#[derive(Deserialize)]
struct StoredRemember {
    item: MemoryItem,
    #[serde(default)]
    created: bool,
}

#[derive(Deserialize)]
struct StoredCorrect {
    item: MemoryItem,
    #[serde(default)]
    outcome: String,
}

fn parse_remember_response(response: &Value) -> AdminResult<RememberOutcome> {
    let stored: StoredRemember = serde_json::from_value(response.clone()).map_err(|_| {
        MemoryAdminError::MemoryWriteFailed("stored idempotency response is unreadable".to_owned())
    })?;
    Ok(RememberOutcome {
        item: stored.item,
        created: stored.created,
        replayed: false,
    })
}

fn parse_correct_response(response: &Value) -> AdminResult<CorrectOutcome> {
    let stored: StoredCorrect = serde_json::from_value(response.clone()).map_err(|_| {
        MemoryAdminError::MemoryWriteFailed("stored idempotency response is unreadable".to_owned())
    })?;
    Ok(CorrectOutcome {
        item: stored.item,
        outcome: stored.outcome,
        replayed: false,
    })
}

// ---------------------------------------------------------------------------
// Suspected-secret scanning (MEM-05 policy, before any sidecar call).
//
// Mirrors the sidecar's pattern classes (`integrations/mem-gods/
// sidecar.py`) so a statement the sidecar would reject is rejected
// here first, naming the pattern class only — never the value. The
// sidecar keeps its own screen as a second line of defense; anything
// it still catches maps back through `map_write_error`.
// ---------------------------------------------------------------------------

/// Return the pattern class of the first suspected secret in `text`
/// (`private_key`, `aws_access_key`, `github_token`, `api_key`,
/// `jwt`, `bearer_token`, `secret_assignment`), or `None` when the
/// text looks clean. The matched value is never returned or logged.
pub fn suspected_secret_class(text: &str) -> Option<&'static str> {
    let bytes = text.as_bytes();
    if has_private_key_header(bytes) {
        return Some("private_key");
    }
    if has_aws_key(bytes) {
        return Some("aws_access_key");
    }
    if has_github_token(bytes) {
        return Some("github_token");
    }
    if has_api_key(bytes) {
        return Some("api_key");
    }
    if has_jwt(bytes) {
        return Some("jwt");
    }
    if has_bearer_token(bytes) {
        return Some("bearer_token");
    }
    if has_secret_assignment(bytes) {
        return Some("secret_assignment");
    }
    None
}

fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn is_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-' || byte == b'.'
}

/// Length of the run of bytes satisfying `pred` starting at `start`.
fn run_len(bytes: &[u8], start: usize, pred: fn(u8) -> bool) -> usize {
    let mut len = 0;
    while start + len < bytes.len() && pred(bytes[start + len]) {
        len += 1;
    }
    len
}

/// First index at/after `from` where `needle` occurs (case-sensitive).
fn find_bytes(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() || from > haystack.len() - needle.len() {
        if needle.is_empty() {
            return Some(from.min(haystack.len()));
        }
        return None;
    }
    (from..=haystack.len() - needle.len()).find(|&i| &haystack[i..i + needle.len()] == needle)
}

/// First index at/after `from` where `needle_lower` occurs,
/// ASCII-case-insensitively.
fn find_bytes_ci(haystack: &[u8], needle_lower: &[u8], from: usize) -> Option<usize> {
    scan_ci(haystack, needle_lower, from)
}

fn scan_ci(haystack: &[u8], needle_lower: &[u8], from: usize) -> Option<usize> {
    if needle_lower.is_empty() || haystack.len() < needle_lower.len() {
        return None;
    }
    let start = from.min(haystack.len());
    (start..=haystack.len() - needle_lower.len())
        .find(|&i| haystack[i..i + needle_lower.len()].eq_ignore_ascii_case(needle_lower))
}

fn at_word_boundary(bytes: &[u8], index: usize) -> bool {
    index == 0 || !is_word_byte(bytes[index - 1])
}

fn has_private_key_header(bytes: &[u8]) -> bool {
    find_bytes(bytes, b"-----BEGIN", 0).is_some()
        && find_bytes(bytes, b"PRIVATE KEY-----", 0).is_some()
}

fn has_aws_key(bytes: &[u8]) -> bool {
    let mut from = 0;
    while let Some(at) = find_bytes(bytes, b"AKIA", from) {
        let end = at + 4 + 16;
        if at_word_boundary(bytes, at)
            && end <= bytes.len()
            && bytes[at + 4..end]
                .iter()
                .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
            && (end == bytes.len() || !is_word_byte(bytes[end]))
        {
            return true;
        }
        from = at + 1;
    }
    false
}

fn has_github_token(bytes: &[u8]) -> bool {
    // gh[pousr]_<20+ token chars>
    let mut from = 0;
    while let Some(at) = find_bytes(bytes, b"gh", from) {
        if at_word_boundary(bytes, at)
            && at + 3 < bytes.len()
            && matches!(bytes[at + 2], b'p' | b'o' | b'u' | b's' | b'r')
            && bytes[at + 3] == b'_'
            && run_len(bytes, at + 4, |b| b.is_ascii_alphanumeric() || b == b'_') >= 20
        {
            return true;
        }
        from = at + 1;
    }
    // github_pat_<20+ token chars>
    let mut from = 0;
    while let Some(at) = find_bytes(bytes, b"github_pat_", from) {
        if at_word_boundary(bytes, at)
            && run_len(bytes, at + b"github_pat_".len(), |b| {
                b.is_ascii_alphanumeric() || b == b'_'
            }) >= 20
        {
            return true;
        }
        from = at + 1;
    }
    false
}

fn has_api_key(bytes: &[u8]) -> bool {
    let mut from = 0;
    while let Some(at) = find_bytes(bytes, b"sk-", from) {
        if at_word_boundary(bytes, at) {
            let mut start = at + 3;
            if find_bytes(bytes, b"ant-", start) == Some(start) {
                start += 4;
            }
            if run_len(bytes, start, is_token_byte) >= 20 {
                return true;
            }
        }
        from = at + 1;
    }
    false
}

fn has_jwt(bytes: &[u8]) -> bool {
    let mut from = 0;
    while let Some(at) = find_bytes(bytes, b"eyJ", from) {
        if at_word_boundary(bytes, at) {
            let first = run_len(bytes, at, |b| {
                b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
            });
            let dot1 = at + first;
            if first >= 11 && dot1 < bytes.len() && bytes[dot1] == b'.' {
                let second = run_len(bytes, dot1 + 1, |b| {
                    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
                });
                let dot2 = dot1 + 1 + second;
                if second >= 8 && dot2 < bytes.len() && bytes[dot2] == b'.' {
                    let third = run_len(bytes, dot2 + 1, |b| {
                        b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
                    });
                    if third >= 8 {
                        return true;
                    }
                }
            }
        }
        from = at + 1;
    }
    false
}

fn has_bearer_token(bytes: &[u8]) -> bool {
    let mut from = 0;
    while let Some(at) = find_bytes_ci(bytes, b"bearer", from) {
        if at_word_boundary(bytes, at) {
            let mut start = at + b"bearer".len();
            let mut spaces = 0;
            while start < bytes.len() && (bytes[start] == b' ' || bytes[start] == b'\t') {
                start += 1;
                spaces += 1;
            }
            if spaces > 0 && run_len(bytes, start, is_token_byte) >= 10 {
                return true;
            }
        }
        from = at + 1;
    }
    false
}

const SECRET_KEYWORDS: &[&[u8]] = &[
    b"password",
    b"passwd",
    b"secret",
    b"api_key",
    b"api-key",
    b"apikey",
    b"access_token",
    b"access-token",
    b"accesstoken",
];

fn has_secret_assignment(bytes: &[u8]) -> bool {
    for keyword in SECRET_KEYWORDS {
        let mut from = 0;
        while let Some(at) = find_bytes_ci(bytes, keyword, from) {
            if at_word_boundary(bytes, at) {
                let mut pos = at + keyword.len();
                while pos < bytes.len() && (bytes[pos] == b' ' || bytes[pos] == b'\t') {
                    pos += 1;
                }
                if pos < bytes.len() && (bytes[pos] == b':' || bytes[pos] == b'=') {
                    pos += 1;
                    while pos < bytes.len() && (bytes[pos] == b' ' || bytes[pos] == b'\t') {
                        pos += 1;
                    }
                    let run = run_len(bytes, pos, |b| !b.is_ascii_whitespace());
                    if run >= 8 {
                        return true;
                    }
                }
            }
            from = at + 1;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use async_trait::async_trait;
    use chrono::{DateTime, Utc};
    use tokio::sync::Mutex;

    use super::*;
    use crate::ports::{CorrectedFact, MemoryCorrection, RememberedFact};

    // -- suspected-secret scanning -------------------------------------

    #[test]
    fn scanner_catches_each_pattern_class() {
        assert_eq!(
            suspected_secret_class("-----BEGIN RSA PRIVATE KEY-----"),
            Some("private_key")
        );
        assert_eq!(
            suspected_secret_class("key is AKIAIOSFODNN7EXAMPLE ok"),
            Some("aws_access_key")
        );
        assert_eq!(
            suspected_secret_class("token ghp_abcdefghijklmnopqrst done"),
            Some("github_token")
        );
        assert_eq!(
            suspected_secret_class("token github_pat_abcdefghijklmnopqrst done"),
            Some("github_token")
        );
        assert_eq!(
            suspected_secret_class("use sk-abcdefghijklmnopqrstuv please"),
            Some("api_key")
        );
        assert_eq!(
            suspected_secret_class("use sk-ant-abcdefghijklmnopqrst please"),
            Some("api_key")
        );
        assert_eq!(
            suspected_secret_class(
                "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.signature123"
            ),
            Some("jwt")
        );
        assert_eq!(
            suspected_secret_class("Authorization: Bearer abcdefghijklmnop"),
            Some("bearer_token")
        );
        assert_eq!(
            suspected_secret_class("api_key = abcdefgh12345678"),
            Some("secret_assignment")
        );
        assert_eq!(
            suspected_secret_class("password: correcthorsebattery"),
            Some("secret_assignment")
        );
    }

    #[test]
    fn scanner_passes_benign_text() {
        for text in [
            "The deploy key rotation happens weekly",
            "Hamlet the hamster lives in the blue cage",
            "passwords should be rotated quarterly",
            "the secret to good tiers is practice",
            "sketch a diagram of the bearer bonds",
            "gh pages are generated from docs",
            "my password isook is not an assignment",
        ] {
            assert_eq!(suspected_secret_class(text), None, "benign: {text}");
        }
    }

    // -- fakes ----------------------------------------------------------

    fn fact(id: i64, statement: &str, scope: ScopeRef) -> MemoryItem {
        MemoryItem {
            kind: "fact".to_owned(),
            id,
            text: statement.to_owned(),
            statement: Some(statement.to_owned()),
            scope: scope.label(),
            tx_from: Some(1_000),
            tokens: 3,
            ..Default::default()
        }
    }

    #[derive(Default)]
    struct FakeWrites {
        facts: Mutex<HashMap<i64, MemoryItem>>,
        idem: Mutex<HashMap<String, i64>>,
        next_id: Mutex<i64>,
        calls: Mutex<Vec<String>>,
        fail: bool,
    }

    impl FakeWrites {
        fn seeded() -> Arc<Self> {
            Arc::new(Self {
                next_id: Mutex::new(100),
                ..Self::default()
            })
        }

        async fn seed(&self, item: MemoryItem) {
            self.facts.lock().await.insert(item.id, item);
        }

        async fn call_count(&self, method: &str) -> usize {
            self.calls
                .lock()
                .await
                .iter()
                .filter(|call| call.as_str() == method)
                .count()
        }

        async fn insert(
            &self,
            statement: &str,
            scope: ScopeRef,
            contradicts: Option<i64>,
        ) -> MemoryItem {
            let mut next = self.next_id.lock().await;
            *next += 1;
            let mut item = fact(*next, statement, scope);
            item.contradicts = contradicts;
            self.facts.lock().await.insert(item.id, item.clone());
            item
        }
    }

    #[async_trait]
    impl MemoryWritePort for FakeWrites {
        async fn remember(
            &self,
            scope: ScopeRef,
            statement: &str,
            kind: &str,
            _source: Option<&str>,
            idempotency_key: &str,
        ) -> Result<RememberedFact, MemoryError> {
            self.calls.lock().await.push("remember".to_owned());
            if self.fail {
                return Err(MemoryError::Unavailable("sidecar down".to_owned()));
            }
            if let Some(id) = self.idem.lock().await.get(idempotency_key) {
                let item = self.facts.lock().await[id].clone();
                return Ok(RememberedFact {
                    item,
                    created: false,
                });
            }
            let normalized = statement
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .to_lowercase();
            let existing = self
                .facts
                .lock()
                .await
                .values()
                .find(|item| {
                    item.tx_to.is_none()
                        && item
                            .statement
                            .as_deref()
                            .unwrap_or_default()
                            .split_whitespace()
                            .collect::<Vec<_>>()
                            .join(" ")
                            .to_lowercase()
                            == normalized
                })
                .cloned();
            if let Some(item) = existing {
                self.idem
                    .lock()
                    .await
                    .insert(idempotency_key.to_owned(), item.id);
                let _ = kind;
                return Ok(RememberedFact {
                    item,
                    created: false,
                });
            }
            let item = self.insert(statement, scope, None).await;
            self.idem
                .lock()
                .await
                .insert(idempotency_key.to_owned(), item.id);
            Ok(RememberedFact {
                item,
                created: true,
            })
        }

        async fn correct(
            &self,
            scope: ScopeRef,
            old_id: i64,
            statement: &str,
            _actor: &str,
            idempotency_key: &str,
        ) -> Result<CorrectedFact, MemoryError> {
            self.calls.lock().await.push("correct".to_owned());
            if self.fail {
                return Err(MemoryError::Unavailable("sidecar down".to_owned()));
            }
            if let Some(id) = self.idem.lock().await.get(idempotency_key) {
                let item = self.facts.lock().await[id].clone();
                return Ok(CorrectedFact {
                    item,
                    outcome: "replayed".to_owned(),
                });
            }
            if !self.facts.lock().await.contains_key(&old_id) {
                return Err(MemoryError::NotFound(format!("fact {old_id} not found")));
            }
            let item = self.insert(statement, scope, Some(old_id)).await;
            {
                let mut facts = self.facts.lock().await;
                let old = facts.get_mut(&old_id).expect("old exists");
                old.tx_to = Some(2_000);
                old.superseded_by = Some(item.id);
            }
            self.idem
                .lock()
                .await
                .insert(idempotency_key.to_owned(), item.id);
            Ok(CorrectedFact {
                item,
                outcome: "corrected".to_owned(),
            })
        }

        async fn reverse(
            &self,
            _scope: ScopeRef,
            fact_id: i64,
            _actor: &str,
        ) -> Result<(), MemoryError> {
            self.calls.lock().await.push("reverse".to_owned());
            if self.fail {
                return Err(MemoryError::Unavailable("sidecar down".to_owned()));
            }
            let mut facts = self.facts.lock().await;
            let Some(item) = facts.get_mut(&fact_id) else {
                return Err(MemoryError::NotFound(format!("fact {fact_id} not found")));
            };
            item.tx_to = None;
            item.superseded_by = None;
            Ok(())
        }

        async fn archive(
            &self,
            _scope: ScopeRef,
            fact_id: i64,
            _actor: &str,
        ) -> Result<(), MemoryError> {
            self.calls.lock().await.push("archive".to_owned());
            if self.fail {
                return Err(MemoryError::Unavailable("sidecar down".to_owned()));
            }
            let mut facts = self.facts.lock().await;
            let Some(item) = facts.get_mut(&fact_id) else {
                return Err(MemoryError::NotFound(format!("fact {fact_id} not found")));
            };
            if item.tx_to.is_none() {
                item.tx_to = Some(3_000);
            }
            Ok(())
        }

        async fn get_fact(
            &self,
            _scope: ScopeRef,
            id: i64,
        ) -> Result<Option<MemoryItem>, MemoryError> {
            Ok(self.facts.lock().await.get(&id).cloned())
        }
    }

    #[derive(Default)]
    struct FakeRepo {
        writable: std::sync::atomic::AtomicBool,
        records: Mutex<Vec<RecordMemoryWrite>>,
        stored: Mutex<HashMap<String, StoredIdempotencyRecord>>,
    }

    impl FakeRepo {
        fn new() -> Arc<Self> {
            let repo = Arc::new(Self::default());
            repo.writable
                .store(true, std::sync::atomic::Ordering::SeqCst);
            repo
        }
    }

    #[async_trait]
    impl MemoryAdminRepository for FakeRepo {
        async fn scope_is_writable(&self, _scope: ScopeRef) -> Result<bool, RepoError> {
            Ok(self.writable.load(std::sync::atomic::Ordering::SeqCst))
        }

        async fn idempotency_lookup(
            &self,
            key: &str,
        ) -> Result<Option<StoredIdempotencyRecord>, RepoError> {
            Ok(self.stored.lock().await.get(key).cloned())
        }

        async fn record_write(
            &self,
            write: RecordMemoryWrite,
        ) -> Result<MemoryCorrection, RepoError> {
            if self
                .stored
                .lock()
                .await
                .contains_key(&write.idempotency.key)
            {
                return Err(RepoError::Conflict("idempotency key exists".to_owned()));
            }
            self.stored.lock().await.insert(
                write.idempotency.key.clone(),
                StoredIdempotencyRecord {
                    key: write.idempotency.key.clone(),
                    route: write.idempotency.route.clone(),
                    request_hash: write.idempotency.request_hash.clone(),
                    response: write.idempotency.response.clone(),
                },
            );
            let correction = MemoryCorrection {
                id: write.correction.id,
                scope: write.correction.scope.clone(),
                mem_table: write.correction.mem_table.clone(),
                mem_id: write.correction.mem_id,
                action: write.correction.action.clone(),
                reason: write.correction.reason.clone(),
                before: write.correction.before.clone(),
                after: write.correction.after.clone(),
                actor: write.correction.actor.clone(),
                created_at: DateTime::<Utc>::from_timestamp(0, 0).expect("epoch"),
            };
            self.records.lock().await.push(write);
            Ok(correction)
        }
    }

    fn service(writes: Arc<FakeWrites>, repo: Arc<FakeRepo>) -> MemoryAdminService {
        MemoryAdminService::new(writes, repo)
    }

    fn remember_request(statement: &str) -> RememberMemoryRequest {
        RememberMemoryRequest {
            scope: ScopeRef::Global,
            statement: statement.to_owned(),
            kind: None,
            reason: "user said so".to_owned(),
            actor: None,
            idempotency_key: "key-1".to_owned(),
        }
    }

    #[tokio::test]
    async fn remember_records_correction_event_and_audit() {
        let writes = FakeWrites::seeded();
        let repo = FakeRepo::new();
        let svc = service(writes.clone(), repo.clone());

        let outcome = svc
            .remember(remember_request("The ham is smoked"))
            .await
            .unwrap();
        assert!(outcome.created);
        assert!(!outcome.replayed);

        let records = repo.records.lock().await;
        assert_eq!(records.len(), 1);
        let record = &records[0];
        assert_eq!(record.correction.action, "remember");
        assert_eq!(record.correction.scope, "global");
        assert_eq!(record.correction.mem_id, outcome.item.id);
        assert_eq!(record.correction.reason, "user said so");
        assert_eq!(record.correction.actor, "user");
        assert!(record.correction.before.is_none());
        assert_eq!(
            record.correction.after.as_ref().unwrap()["id"],
            outcome.item.id
        );
        assert_eq!(record.audit.action, "memory.remember");
        assert_eq!(record.audit.actor_type, "user");
        assert_eq!(record.event.r#type, "memory.corrected");
        assert_eq!(record.event.aggregate.id, record.correction.id);
        // No statement text in event or audit payloads.
        assert!(!record.event.data.to_string().contains("ham is smoked"));
        assert!(!record.audit.payload.to_string().contains("ham is smoked"));
    }

    #[tokio::test]
    async fn duplicate_idempotency_key_replays_without_sidecar_call() {
        let writes = FakeWrites::seeded();
        let repo = FakeRepo::new();
        let svc = service(writes.clone(), repo.clone());

        let first = svc
            .remember(remember_request("The ham is smoked"))
            .await
            .unwrap();
        let second = svc
            .remember(remember_request("The ham is smoked"))
            .await
            .unwrap();
        assert!(second.replayed);
        assert_eq!(second.item.id, first.item.id);
        assert_eq!(writes.call_count("remember").await, 1);
        assert_eq!(repo.records.lock().await.len(), 1);
    }

    #[tokio::test]
    async fn same_key_different_payload_conflicts() {
        let writes = FakeWrites::seeded();
        let repo = FakeRepo::new();
        let svc = service(writes.clone(), repo.clone());

        svc.remember(remember_request("First belief"))
            .await
            .unwrap();
        let err = svc
            .remember(remember_request("Second belief"))
            .await
            .unwrap_err();
        assert!(
            matches!(err, MemoryAdminError::IdempotencyConflict),
            "{err:?}"
        );
        assert_eq!(writes.call_count("remember").await, 1);
        assert_eq!(repo.records.lock().await.len(), 1);
    }

    #[tokio::test]
    async fn secret_like_statement_rejected_before_sidecar() {
        let writes = FakeWrites::seeded();
        let repo = FakeRepo::new();
        let svc = service(writes.clone(), repo.clone());

        let err = svc
            .remember(remember_request("deploy with AKIAIOSFODNN7EXAMPLE today"))
            .await
            .unwrap_err();
        assert!(
            matches!(&err, MemoryAdminError::SecretDetected(class) if class == "aws_access_key"),
            "{err:?}"
        );
        assert_eq!(err.code(), "secret_detected");
        assert_eq!(writes.call_count("remember").await, 0);
        assert!(repo.records.lock().await.is_empty());
        assert!(!err.to_string().contains("AKIAIOSFODNN7EXAMPLE"));
    }

    #[tokio::test]
    async fn secret_like_reason_rejected_before_sidecar() {
        let writes = FakeWrites::seeded();
        let repo = FakeRepo::new();
        let svc = service(writes, repo.clone());
        let mut request = remember_request("A perfectly ordinary fact");
        request.reason = "rotated sk-abcdefghijklmnopqrstuv yesterday".to_owned();

        let err = svc.remember(request).await.unwrap_err();
        assert!(
            matches!(&err, MemoryAdminError::SecretDetected(class) if class == "api_key"),
            "{err:?}"
        );
        assert!(repo.records.lock().await.is_empty());
    }

    #[tokio::test]
    async fn sidecar_failure_leaves_no_local_rows() {
        let writes = Arc::new(FakeWrites {
            fail: true,
            ..Default::default()
        });
        let repo = FakeRepo::new();
        let svc = service(writes.clone(), repo.clone());

        let err = svc
            .remember(remember_request("The ham is smoked"))
            .await
            .unwrap_err();
        assert!(
            matches!(err, MemoryAdminError::MemoryWriteFailed(_)),
            "{err:?}"
        );
        assert_eq!(err.code(), "memory_write_failed");
        assert!(repo.records.lock().await.is_empty());
        assert!(repo.stored.lock().await.is_empty());
    }

    #[tokio::test]
    async fn correct_retires_old_and_records_before_after() {
        let writes = FakeWrites::seeded();
        writes
            .seed(fact(7, "Hamlet lives in the blue cage", ScopeRef::Global))
            .await;
        let repo = FakeRepo::new();
        let svc = service(writes.clone(), repo.clone());

        let outcome = svc
            .correct(CorrectMemoryRequest {
                scope: ScopeRef::Global,
                old_id: 7,
                statement: "Hamlet lives in the green cage".to_owned(),
                reason: "owner moved the cage".to_owned(),
                actor: None,
                idempotency_key: "correct-1".to_owned(),
            })
            .await
            .unwrap();
        assert_eq!(outcome.outcome, "corrected");
        assert_eq!(outcome.item.contradicts, Some(7));

        // Old fact retired reversibly, not deleted.
        let old = writes.get_fact(ScopeRef::Global, 7).await.unwrap().unwrap();
        assert!(old.tx_to.is_some());
        assert_eq!(old.superseded_by, Some(outcome.item.id));

        let records = repo.records.lock().await;
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].correction.action, "correct");
        assert_eq!(records[0].correction.mem_id, 7);
        assert_eq!(records[0].correction.before.as_ref().unwrap()["id"], 7);
        assert_eq!(
            records[0].correction.after.as_ref().unwrap()["id"],
            outcome.item.id
        );
        assert_eq!(records[0].audit.payload["outcome"], "corrected");
    }

    #[tokio::test]
    async fn correct_on_retired_fact_is_rejected_without_sidecar_write() {
        let writes = FakeWrites::seeded();
        let mut retired = fact(7, "Old belief", ScopeRef::Global);
        retired.tx_to = Some(5_000);
        writes.seed(retired).await;
        let repo = FakeRepo::new();
        let svc = service(writes.clone(), repo.clone());

        let err = svc
            .correct(CorrectMemoryRequest {
                scope: ScopeRef::Global,
                old_id: 7,
                statement: "New belief".to_owned(),
                reason: "changed my mind".to_owned(),
                actor: None,
                idempotency_key: "correct-retired".to_owned(),
            })
            .await
            .unwrap_err();
        assert!(matches!(err, MemoryAdminError::FactRetired(_)), "{err:?}");
        assert_eq!(writes.call_count("correct").await, 0);
        assert!(repo.records.lock().await.is_empty());
    }

    #[tokio::test]
    async fn archive_then_reverse_restores_with_generated_reasons() {
        let writes = FakeWrites::seeded();
        writes
            .seed(fact(9, "Deploy on Fridays", ScopeRef::Global))
            .await;
        let repo = FakeRepo::new();
        let svc = service(writes.clone(), repo.clone());

        svc.archive(ArchiveMemoryRequest {
            scope: ScopeRef::Global,
            fact_id: 9,
            reason: None,
            actor: None,
            idempotency_key: "archive-1".to_owned(),
        })
        .await
        .unwrap();
        let archived = writes.get_fact(ScopeRef::Global, 9).await.unwrap().unwrap();
        assert!(archived.tx_to.is_some());

        // Archiving again is rejected (already retired).
        let err = svc
            .archive(ArchiveMemoryRequest {
                scope: ScopeRef::Global,
                fact_id: 9,
                reason: None,
                actor: None,
                idempotency_key: "archive-2".to_owned(),
            })
            .await
            .unwrap_err();
        assert!(matches!(err, MemoryAdminError::FactRetired(_)), "{err:?}");

        svc.reverse(ReverseMemoryRequest {
            scope: ScopeRef::Global,
            fact_id: 9,
            reason: None,
            actor: None,
            idempotency_key: "reverse-1".to_owned(),
        })
        .await
        .unwrap();
        let restored = writes.get_fact(ScopeRef::Global, 9).await.unwrap().unwrap();
        assert!(restored.tx_to.is_none());

        // Reversing a current fact is rejected.
        let err = svc
            .reverse(ReverseMemoryRequest {
                scope: ScopeRef::Global,
                fact_id: 9,
                reason: None,
                actor: None,
                idempotency_key: "reverse-2".to_owned(),
            })
            .await
            .unwrap_err();
        assert!(
            matches!(err, MemoryAdminError::FactNotRetired(_)),
            "{err:?}"
        );

        let records = repo.records.lock().await;
        let actions: Vec<&str> = records
            .iter()
            .map(|r| r.correction.action.as_str())
            .collect();
        assert_eq!(actions, vec!["archive", "reverse"]);
        assert_eq!(records[0].correction.reason, ARCHIVE_DEFAULT_REASON);
        assert_eq!(records[1].correction.reason, REVERSE_DEFAULT_REASON);
        assert!(records[0].correction.after.as_ref().unwrap()["tx_to"].is_number());
        assert!(records[1].correction.after.as_ref().unwrap()["tx_to"].is_null());
    }

    #[tokio::test]
    async fn unwritable_scope_rejected_before_sidecar() {
        let writes = FakeWrites::seeded();
        let repo = FakeRepo::new();
        repo.writable
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let svc = service(writes.clone(), repo.clone());

        let err = svc
            .remember(remember_request("The ham is smoked"))
            .await
            .unwrap_err();
        assert!(
            matches!(err, MemoryAdminError::ScopeNotWritable(_)),
            "{err:?}"
        );
        assert_eq!(err.code(), "scope_not_writable");
        assert_eq!(writes.call_count("remember").await, 0);
    }

    #[tokio::test]
    async fn validation_rejects_bad_fields_and_agent_actors() {
        let writes = FakeWrites::seeded();
        let repo = FakeRepo::new();
        let svc = service(writes.clone(), repo.clone());

        let cases: Vec<RememberMemoryRequest> = vec![
            RememberMemoryRequest {
                statement: "  ".to_owned(),
                ..remember_request("x")
            },
            RememberMemoryRequest {
                statement: "x".repeat(MAX_STATEMENT_CHARS + 1),
                ..remember_request("x")
            },
            RememberMemoryRequest {
                reason: "".to_owned(),
                ..remember_request("x")
            },
            RememberMemoryRequest {
                reason: "r".repeat(MAX_REASON_CHARS + 1),
                ..remember_request("x")
            },
            RememberMemoryRequest {
                idempotency_key: "  ".to_owned(),
                ..remember_request("x")
            },
        ];
        for request in cases {
            let err = svc.remember(request).await.unwrap_err();
            assert!(matches!(err, MemoryAdminError::Validation(_)), "{err:?}");
        }

        let mut agent = remember_request("The ham is smoked");
        agent.actor = Some("agent:worker-1".to_owned());
        let err = svc.remember(agent).await.unwrap_err();
        assert!(
            matches!(err, MemoryAdminError::AgentActorRejected),
            "{err:?}"
        );

        assert_eq!(writes.call_count("remember").await, 0);
        assert!(repo.records.lock().await.is_empty());
    }

    #[tokio::test]
    async fn correct_missing_fact_is_not_found() {
        let writes = FakeWrites::seeded();
        let repo = FakeRepo::new();
        let svc = service(writes.clone(), repo.clone());

        let err = svc
            .correct(CorrectMemoryRequest {
                scope: ScopeRef::Global,
                old_id: 404,
                statement: "New belief".to_owned(),
                reason: "changed my mind".to_owned(),
                actor: None,
                idempotency_key: "correct-missing".to_owned(),
            })
            .await
            .unwrap_err();
        assert!(matches!(err, MemoryAdminError::NotFound(_)), "{err:?}");
        assert_eq!(writes.call_count("correct").await, 0);
    }
}
