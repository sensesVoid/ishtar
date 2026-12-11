//! PostgreSQL-backed message repository (COR-03).
//!
//! Every mutating method writes the row change and its domain event in one
//! transaction, then publishes the committed envelope on the [`EventBus`]
//! (persist before broadcast, ADR-006). Message creation and mirroring
//! also advance `sessions.last_message_at` in the same transaction.

use std::collections::HashSet;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ishtar_core::ports::message_repository::{openui_parse_status, tool_status};
use ishtar_core::ports::{
    MessageRepository, MirroredMessage, MirroredPart, OpenUiPartUpdate, RepoError,
};
use ishtar_domain::message::{
    Message, MessagePart, MessageRole, MessageStatus, MessageWithParts, NewMessage, OutputMode,
    PartType,
};
use ishtar_events::EventBus;
use ishtar_protocol::{AggregateRef, EventEnvelope};
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use crate::tx::{AppendedEvent, NewEventRow, append_event};

const MESSAGE_COLUMNS: &str = "id, session_id, opencode_message_id, role, status, \
    model_provider, model_id, attempt, output_mode, content, metadata, created_at, deleted_at";
const PART_COLUMNS: &str = "id, message_id, ordinal, part_type, content, metadata, created_at";

#[derive(sqlx::FromRow)]
struct MessageRow {
    id: Uuid,
    session_id: Uuid,
    opencode_message_id: Option<String>,
    role: String,
    status: String,
    model_provider: Option<String>,
    model_id: Option<String>,
    attempt: i32,
    output_mode: String,
    content: Value,
    metadata: Value,
    created_at: DateTime<Utc>,
    deleted_at: Option<DateTime<Utc>>,
}

impl MessageRow {
    fn into_domain(self) -> Message {
        Message {
            id: self.id,
            session_id: self.session_id,
            opencode_message_id: self.opencode_message_id,
            role: MessageRole::from_db(&self.role),
            status: MessageStatus::from_db(&self.status),
            model_provider: self.model_provider,
            model_id: self.model_id,
            attempt: self.attempt,
            output_mode: OutputMode::from_db(&self.output_mode),
            content: self.content,
            metadata: self.metadata,
            created_at: self.created_at,
        }
    }
}

#[derive(sqlx::FromRow)]
struct PartRow {
    id: Uuid,
    message_id: Uuid,
    ordinal: i32,
    part_type: String,
    content: Value,
    metadata: Value,
    created_at: DateTime<Utc>,
}

impl PartRow {
    fn into_domain(self) -> MessagePart {
        MessagePart {
            id: self.id,
            message_id: self.message_id,
            ordinal: self.ordinal,
            part_type: PartType::from_db(&self.part_type),
            content: self.content,
            metadata: self.metadata,
            created_at: self.created_at,
        }
    }
}

/// Message repository backed by a Postgres connection pool.
pub struct PgMessageRepository {
    pool: PgPool,
    bus: EventBus,
}

impl PgMessageRepository {
    pub fn new(pool: PgPool, bus: EventBus) -> Self {
        Self { pool, bus }
    }

    fn publish(&self, event: &NewEventRow, appended: &AppendedEvent) {
        // Persist before broadcast: only called after the transaction commits.
        self.bus.publish(&EventEnvelope {
            id: event.id,
            seq: appended.seq,
            r#type: event.r#type.clone(),
            occurred_at: appended.occurred_at,
            aggregate: AggregateRef {
                r#type: event.aggregate_type.clone(),
                id: event.aggregate_id,
            },
            data: event.payload.clone(),
        });
    }

    fn publish_all(&self, events: &[(NewEventRow, AppendedEvent)]) {
        for (event, appended) in events {
            self.publish(event, appended);
        }
    }
}

fn map_err(error: sqlx::Error, what: &str) -> RepoError {
    match &error {
        sqlx::Error::RowNotFound => RepoError::NotFound,
        sqlx::Error::Database(db) if db.code().as_deref() == Some("23505") => {
            RepoError::Conflict(format!("{what} already exists"))
        }
        _ => RepoError::Database(error.to_string()),
    }
}

fn db_err(error: sqlx::Error) -> RepoError {
    map_err(error, "message")
}

fn event_row(r#type: &str, session_id: Uuid, payload: Value) -> NewEventRow {
    NewEventRow {
        id: Uuid::now_v7(),
        r#type: r#type.to_owned(),
        aggregate_type: "session".to_owned(),
        aggregate_id: session_id,
        payload,
    }
}

fn started_payload(message: &Message) -> Value {
    json!({
        "id": message.id,
        "message_id": message.id,
        "session_id": message.session_id,
        "role": message.role.as_str(),
        "status": message.status.as_str(),
        "attempt": message.attempt,
        "output_mode": message.output_mode.as_str(),
        "model_provider": message.model_provider,
        "model_id": message.model_id,
        "opencode_message_id": message.opencode_message_id,
    })
}

fn completed_payload(message: &Message) -> Value {
    json!({
        "id": message.id,
        "message_id": message.id,
        "session_id": message.session_id,
        "role": message.role.as_str(),
        "status": "completed",
        "attempt": message.attempt,
        "output_mode": message.output_mode.as_str(),
        "model_provider": message.model_provider,
        "model_id": message.model_id,
        "opencode_message_id": message.opencode_message_id,
    })
}

async fn touch_session<'e, E>(executor: E, session_id: Uuid) -> Result<(), sqlx::Error>
where
    E: sqlx::PgExecutor<'e>,
{
    sqlx::query("UPDATE sessions SET last_message_at = now(), updated_at = now() WHERE id = $1")
        .bind(session_id)
        .execute(executor)
        .await?;
    Ok(())
}

async fn select_parts<'e, E>(executor: E, message_id: Uuid) -> Result<Vec<MessagePart>, sqlx::Error>
where
    E: sqlx::PgExecutor<'e>,
{
    let rows = sqlx::query_as::<_, PartRow>(&format!(
        "SELECT {PART_COLUMNS} FROM message_parts WHERE message_id = $1 ORDER BY ordinal ASC, id ASC"
    ))
    .bind(message_id)
    .fetch_all(executor)
    .await?;
    Ok(rows.into_iter().map(PartRow::into_domain).collect())
}

async fn lock_message(tx: &mut sqlx::PgConnection, message_id: Uuid) -> Result<Message, RepoError> {
    let row = sqlx::query_as::<_, MessageRow>(&format!(
        "SELECT {MESSAGE_COLUMNS} FROM messages WHERE id = $1 FOR UPDATE"
    ))
    .bind(message_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db_err)?;
    row.map(MessageRow::into_domain).ok_or(RepoError::NotFound)
}

fn content_str<'a>(content: &'a Value, key: &str) -> Option<&'a str> {
    content.get(key).and_then(Value::as_str)
}

fn content_status(part: &MessagePart) -> &str {
    content_str(&part.content, "status").unwrap_or_default()
}

fn source_ordinal_of(content: &Value) -> Option<i64> {
    content.get("source_ordinal").and_then(Value::as_i64)
}

fn tool_call_id_of(content: &Value) -> Option<&str> {
    content_str(content, "tool_call_id")
}

fn text_of(content: &Value) -> &str {
    content_str(content, "text").unwrap_or_default()
}

fn next_ordinal(parts: &[MessagePart]) -> i32 {
    parts
        .iter()
        .map(|part| part.ordinal)
        .max()
        .map_or(0, |max| max + 1)
}

/// Find the streamed part a delta/finalize applies to: the part of this
/// type whose recorded OpenCode segment ordinal matches, else (when no
/// ordinal is supplied) the latest part of the type.
fn find_stream_part(
    parts: &[MessagePart],
    part_type: PartType,
    source_ordinal: Option<i64>,
) -> Option<&MessagePart> {
    if let Some(source) = source_ordinal {
        return parts.iter().rev().find(|part| {
            part.part_type == part_type && source_ordinal_of(&part.content) == Some(source)
        });
    }
    parts
        .iter()
        .rev()
        .find(|part| part.part_type == part_type && content_status(part) != "completed")
        .or_else(|| parts.iter().rev().find(|part| part.part_type == part_type))
}

fn with_text_status(content: &Value, text: &str, status: &str) -> Value {
    let mut object = content.as_object().cloned().unwrap_or_default();
    object.insert("text".to_owned(), Value::String(text.to_owned()));
    object.insert("status".to_owned(), Value::String(status.to_owned()));
    Value::Object(object)
}

fn part_content(
    part_type: PartType,
    source_ordinal: Option<i64>,
    text: &str,
    status: &str,
) -> Value {
    let mut object = Map::new();
    object.insert("text".to_owned(), Value::String(text.to_owned()));
    object.insert("status".to_owned(), Value::String(status.to_owned()));
    if (part_type == PartType::Text
        || part_type == PartType::Reasoning
        || part_type == PartType::Openui)
        && let Some(source) = source_ordinal
    {
        object.insert("source_ordinal".to_owned(), json!(source));
    }
    Value::Object(object)
}

#[async_trait]
impl MessageRepository for PgMessageRepository {
    async fn create_message(&self, new: NewMessage) -> Result<Message, RepoError> {
        if new.attempt < 1 {
            return Err(RepoError::Validation(
                "attempt must be at least 1".to_owned(),
            ));
        }
        let mut ordinals: HashSet<i32> = HashSet::new();
        for part in &new.parts {
            if part.ordinal < 0 {
                return Err(RepoError::Validation(
                    "part ordinal must not be negative".to_owned(),
                ));
            }
            if !ordinals.insert(part.ordinal) {
                return Err(RepoError::Validation(format!(
                    "duplicate part ordinal {}",
                    part.ordinal
                )));
            }
        }

        let id = Uuid::now_v7();
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let row = sqlx::query_as::<_, MessageRow>(&format!(
            "INSERT INTO messages \
             (id, session_id, opencode_message_id, role, status, model_provider, model_id, attempt, output_mode, content) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) RETURNING {MESSAGE_COLUMNS}"
        ))
        .bind(id)
        .bind(new.session_id)
        .bind(&new.opencode_message_id)
        .bind(new.role.as_str())
        .bind(new.status.as_str())
        .bind(&new.model_provider)
        .bind(&new.model_id)
        .bind(new.attempt)
        .bind(new.output_mode.as_str())
        .bind(&new.content)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| map_err(e, "opencode_message_id"))?;
        let message = row.into_domain();

        for part in &new.parts {
            sqlx::query(
                "INSERT INTO message_parts (id, message_id, ordinal, part_type, content, metadata) \
                 VALUES ($1, $2, $3, $4, $5, $6)",
            )
            .bind(Uuid::now_v7())
            .bind(id)
            .bind(part.ordinal)
            .bind(part.part_type.as_str())
            .bind(&part.content)
            .bind(&part.metadata)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        }

        touch_session(&mut *tx, new.session_id)
            .await
            .map_err(db_err)?;

        let event = event_row("message.started", new.session_id, started_payload(&message));
        let appended = append_event(&mut *tx, &event).await.map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        self.publish(&event, &appended);
        Ok(message)
    }

    async fn get_message(&self, id: Uuid) -> Result<Option<Message>, RepoError> {
        let row = sqlx::query_as::<_, MessageRow>(&format!(
            "SELECT {MESSAGE_COLUMNS} FROM messages WHERE id = $1 AND deleted_at IS NULL"
        ))
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.map(MessageRow::into_domain))
    }

    async fn get_message_with_parts(
        &self,
        id: Uuid,
    ) -> Result<Option<MessageWithParts>, RepoError> {
        let Some(message) = self.get_message(id).await? else {
            return Ok(None);
        };
        let parts = select_parts(&self.pool, id).await.map_err(db_err)?;
        Ok(Some(MessageWithParts { message, parts }))
    }

    async fn list_messages(&self, session_id: Uuid) -> Result<Vec<MessageWithParts>, RepoError> {
        let rows = sqlx::query_as::<_, MessageRow>(&format!(
            "SELECT {MESSAGE_COLUMNS} FROM messages WHERE session_id = $1 AND deleted_at IS NULL \
             ORDER BY created_at ASC, id ASC"
        ))
        .bind(session_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let message = row.into_domain();
            let parts = select_parts(&self.pool, message.id).await.map_err(db_err)?;
            out.push(MessageWithParts { message, parts });
        }
        Ok(out)
    }

    async fn get_by_opencode_message_id(
        &self,
        session_id: Uuid,
        opencode_message_id: &str,
    ) -> Result<Option<Message>, RepoError> {
        let row = sqlx::query_as::<_, MessageRow>(&format!(
            "SELECT {MESSAGE_COLUMNS} FROM messages \
             WHERE session_id = $1 AND opencode_message_id = $2"
        ))
        .bind(session_id)
        .bind(opencode_message_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.map(MessageRow::into_domain))
    }

    async fn bind_opencode_message_id(
        &self,
        message_id: Uuid,
        opencode_message_id: &str,
        model_provider: Option<String>,
        model_id: Option<String>,
    ) -> Result<Message, RepoError> {
        let row = sqlx::query_as::<_, MessageRow>(&format!(
            "UPDATE messages SET \
             opencode_message_id = COALESCE(opencode_message_id, $2), \
             model_provider = COALESCE(model_provider, $3), \
             model_id = COALESCE(model_id, $4) \
             WHERE id = $1 RETURNING {MESSAGE_COLUMNS}"
        ))
        .bind(message_id)
        .bind(opencode_message_id)
        .bind(&model_provider)
        .bind(&model_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| map_err(e, "opencode_message_id"))?;
        let message = row
            .map(MessageRow::into_domain)
            .ok_or(RepoError::NotFound)?;
        if message.opencode_message_id.as_deref() != Some(opencode_message_id) {
            return Err(RepoError::Conflict(
                "message is already bound to a different OpenCode message".to_owned(),
            ));
        }
        Ok(message)
    }

    async fn merge_metadata(&self, message_id: Uuid, patch: Value) -> Result<Message, RepoError> {
        if !patch.is_object() {
            return Err(RepoError::Validation(
                "metadata patch must be a JSON object".to_owned(),
            ));
        }
        // Internal bookkeeping (MEM-03 provenance): shallow-merge the
        // patch into `metadata` with no event, mirroring the session
        // repository's merge. JSONB `||` is a shallow top-level merge.
        let row = sqlx::query_as::<_, MessageRow>(&format!(
            "UPDATE messages SET metadata = COALESCE(metadata, '{{}}'::jsonb) || $2::jsonb \
             WHERE id = $1 RETURNING {MESSAGE_COLUMNS}"
        ))
        .bind(message_id)
        .bind(&patch)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        row.map(MessageRow::into_domain).ok_or(RepoError::NotFound)
    }

    async fn latest_streaming_assistant(
        &self,
        session_id: Uuid,
    ) -> Result<Option<Message>, RepoError> {
        let row = sqlx::query_as::<_, MessageRow>(&format!(
            "SELECT {MESSAGE_COLUMNS} FROM messages \
             WHERE session_id = $1 AND role = 'assistant' AND status IN ('pending', 'streaming') \
             ORDER BY created_at DESC, id DESC LIMIT 1"
        ))
        .bind(session_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.map(MessageRow::into_domain))
    }

    async fn append_delta(
        &self,
        message_id: Uuid,
        part_type: PartType,
        source_ordinal: Option<i64>,
        delta: &str,
    ) -> Result<MessagePart, RepoError> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let message = lock_message(&mut tx, message_id).await?;
        let parts = select_parts(&mut *tx, message_id).await.map_err(db_err)?;
        let candidate = find_stream_part(&parts, part_type, source_ordinal).cloned();

        // Replayed delta against a completed part: ignore it (idempotent
        // re-delivery after a reconnect must not duplicate text).
        if let Some(part) = &candidate
            && content_status(part) == "completed"
        {
            tx.commit().await.map_err(db_err)?;
            return Ok(part.clone());
        }

        let (part, event) = match candidate {
            Some(existing) => {
                let combined = format!("{}{}", text_of(&existing.content), delta);
                let content = with_text_status(&existing.content, &combined, "streaming");
                let row = sqlx::query_as::<_, PartRow>(&format!(
                    "UPDATE message_parts SET content = $2 WHERE id = $1 RETURNING {PART_COLUMNS}"
                ))
                .bind(existing.id)
                .bind(&content)
                .fetch_one(&mut *tx)
                .await
                .map_err(db_err)?;
                let part = row.into_domain();
                let event = (!delta.is_empty()).then(|| {
                    event_row(
                        "message.delta",
                        message.session_id,
                        json!({
                            "message_id": message_id,
                            "session_id": message.session_id,
                            "part_id": part.id,
                            "part_type": part_type.as_str(),
                            "delta": delta,
                        }),
                    )
                });
                (part, event)
            }
            None => {
                let content = part_content(part_type, source_ordinal, delta, "streaming");
                let row = sqlx::query_as::<_, PartRow>(&format!(
                    "INSERT INTO message_parts (id, message_id, ordinal, part_type, content) \
                     VALUES ($1, $2, $3, $4, $5) RETURNING {PART_COLUMNS}"
                ))
                .bind(Uuid::now_v7())
                .bind(message_id)
                .bind(next_ordinal(&parts))
                .bind(part_type.as_str())
                .bind(&content)
                .fetch_one(&mut *tx)
                .await
                .map_err(db_err)?;
                let part = row.into_domain();
                let event = (!delta.is_empty()).then(|| {
                    event_row(
                        "message.delta",
                        message.session_id,
                        json!({
                            "message_id": message_id,
                            "session_id": message.session_id,
                            "part_id": part.id,
                            "part_type": part_type.as_str(),
                            "delta": delta,
                        }),
                    )
                });
                (part, event)
            }
        };

        let appended = match &event {
            Some(event) => Some(append_event(&mut *tx, event).await.map_err(db_err)?),
            None => None,
        };
        tx.commit().await.map_err(db_err)?;
        if let (Some(event), Some(appended)) = (&event, &appended) {
            self.publish(event, appended);
        }
        Ok(part)
    }

    async fn finalize_part(
        &self,
        message_id: Uuid,
        part_type: PartType,
        source_ordinal: Option<i64>,
        final_text: Option<&str>,
    ) -> Result<MessagePart, RepoError> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let _message = lock_message(&mut tx, message_id).await?;
        let parts = select_parts(&mut *tx, message_id).await.map_err(db_err)?;
        let candidate = find_stream_part(&parts, part_type, source_ordinal).cloned();

        let part = match candidate {
            Some(existing) => {
                let text = final_text.unwrap_or_else(|| text_of(&existing.content));
                let content = with_text_status(&existing.content, text, "completed");
                let row = sqlx::query_as::<_, PartRow>(&format!(
                    "UPDATE message_parts SET content = $2 WHERE id = $1 RETURNING {PART_COLUMNS}"
                ))
                .bind(existing.id)
                .bind(&content)
                .fetch_one(&mut *tx)
                .await
                .map_err(db_err)?;
                row.into_domain()
            }
            None => {
                let content = part_content(
                    part_type,
                    source_ordinal,
                    final_text.unwrap_or_default(),
                    "completed",
                );
                let row = sqlx::query_as::<_, PartRow>(&format!(
                    "INSERT INTO message_parts (id, message_id, ordinal, part_type, content) \
                     VALUES ($1, $2, $3, $4, $5) RETURNING {PART_COLUMNS}"
                ))
                .bind(Uuid::now_v7())
                .bind(message_id)
                .bind(next_ordinal(&parts))
                .bind(part_type.as_str())
                .bind(&content)
                .fetch_one(&mut *tx)
                .await
                .map_err(db_err)?;
                row.into_domain()
            }
        };
        tx.commit().await.map_err(db_err)?;
        Ok(part)
    }

    async fn complete_message(&self, message_id: Uuid) -> Result<bool, RepoError> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let row = sqlx::query_as::<_, MessageRow>(&format!(
            "UPDATE messages SET status = 'completed' \
             WHERE id = $1 AND status IN ('pending', 'streaming') \
             RETURNING {MESSAGE_COLUMNS}"
        ))
        .bind(message_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?;
        let Some(row) = row else {
            // Distinguish "missing" from "already terminal".
            let exists: Option<Uuid> = sqlx::query_scalar("SELECT id FROM messages WHERE id = $1")
                .bind(message_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(db_err)?;
            tx.commit().await.map_err(db_err)?;
            if exists.is_none() {
                return Err(RepoError::NotFound);
            }
            return Ok(false);
        };
        let message = row.into_domain();
        let event = event_row(
            "message.completed",
            message.session_id,
            completed_payload(&message),
        );
        let appended = append_event(&mut *tx, &event).await.map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        self.publish(&event, &appended);
        Ok(true)
    }

    #[allow(clippy::too_many_arguments)]
    async fn upsert_tool_part(
        &self,
        message_id: Uuid,
        tool_call_id: Option<&str>,
        name: Option<&str>,
        input: Option<Value>,
        status: &str,
        output: Option<Value>,
        error: Option<String>,
    ) -> Result<MessagePart, RepoError> {
        const TERMINAL: [&str; 2] = [tool_status::COMPLETED, tool_status::FAILED];
        if !matches!(
            status,
            tool_status::STARTED
                | tool_status::CALLED
                | tool_status::COMPLETED
                | tool_status::FAILED
        ) {
            return Err(RepoError::Validation(format!(
                "unknown tool part status '{status}'"
            )));
        }

        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let message = lock_message(&mut tx, message_id).await?;
        let parts = select_parts(&mut *tx, message_id).await.map_err(db_err)?;

        let candidate = tool_call_id
            .and_then(|id| {
                parts.iter().rev().find(|part| {
                    part.part_type == PartType::Tool && tool_call_id_of(&part.content) == Some(id)
                })
            })
            .or_else(|| {
                parts.iter().rev().find(|part| {
                    part.part_type == PartType::Tool
                        && name.is_some_and(|n| content_str(&part.content, "name") == Some(n))
                        && !TERMINAL.contains(&content_status(part))
                })
            })
            .cloned();

        let (part, event) = match candidate {
            Some(existing) => {
                let previous = content_status(&existing).to_owned();
                if TERMINAL.contains(&previous.as_str()) {
                    // Late/replayed tool event for a finished call: ignore.
                    tx.commit().await.map_err(db_err)?;
                    return Ok(existing);
                }
                let mut object = existing.content.as_object().cloned().unwrap_or_default();
                if let Some(id) = tool_call_id {
                    object.insert("tool_call_id".to_owned(), json!(id));
                }
                if let Some(name) = name {
                    object.insert("name".to_owned(), json!(name));
                }
                if let Some(input) = input {
                    object.insert("input".to_owned(), input);
                }
                if let Some(output) = output {
                    object.insert("output".to_owned(), output);
                }
                if let Some(error) = &error {
                    object.insert("error".to_owned(), json!(error));
                }
                object.insert("status".to_owned(), json!(status));
                let content = Value::Object(object);
                let row = sqlx::query_as::<_, PartRow>(&format!(
                    "UPDATE message_parts SET content = $2 WHERE id = $1 RETURNING {PART_COLUMNS}"
                ))
                .bind(existing.id)
                .bind(&content)
                .fetch_one(&mut *tx)
                .await
                .map_err(db_err)?;
                let part = row.into_domain();
                let event_type = match status {
                    tool_status::COMPLETED if previous != tool_status::COMPLETED => {
                        Some("tool_call.completed")
                    }
                    tool_status::FAILED if previous != tool_status::FAILED => {
                        Some("tool_call.failed")
                    }
                    _ => None,
                };
                let event = event_type.map(|r#type| {
                    event_row(
                        r#type,
                        message.session_id,
                        json!({
                            "message_id": message_id,
                            "session_id": message.session_id,
                            "part_id": part.id,
                            "tool_call_id": tool_call_id,
                            "name": name,
                            "status": status,
                        }),
                    )
                });
                (part, event)
            }
            None => {
                let mut object = Map::new();
                if let Some(id) = tool_call_id {
                    object.insert("tool_call_id".to_owned(), json!(id));
                }
                if let Some(name) = name {
                    object.insert("name".to_owned(), json!(name));
                }
                if let Some(input) = input {
                    object.insert("input".to_owned(), input);
                }
                if let Some(output) = output {
                    object.insert("output".to_owned(), output);
                }
                if let Some(error) = &error {
                    object.insert("error".to_owned(), json!(error));
                }
                object.insert("status".to_owned(), json!(status));
                let content = Value::Object(object);
                let row = sqlx::query_as::<_, PartRow>(&format!(
                    "INSERT INTO message_parts (id, message_id, ordinal, part_type, content) \
                     VALUES ($1, $2, $3, $4, $5) RETURNING {PART_COLUMNS}"
                ))
                .bind(Uuid::now_v7())
                .bind(message_id)
                .bind(next_ordinal(&parts))
                .bind(PartType::Tool.as_str())
                .bind(&content)
                .fetch_one(&mut *tx)
                .await
                .map_err(db_err)?;
                let part = row.into_domain();
                let event = event_row(
                    "tool_call.started",
                    message.session_id,
                    json!({
                        "message_id": message_id,
                        "session_id": message.session_id,
                        "part_id": part.id,
                        "tool_call_id": tool_call_id,
                        "name": name,
                        "status": status,
                    }),
                );
                (part, Some(event))
            }
        };

        let appended = match &event {
            Some(event) => Some(append_event(&mut *tx, event).await.map_err(db_err)?),
            None => None,
        };
        tx.commit().await.map_err(db_err)?;
        if let (Some(event), Some(appended)) = (&event, &appended) {
            self.publish(event, appended);
        }
        Ok(part)
    }

    async fn update_openui_part(
        &self,
        message_id: Uuid,
        part_id: Uuid,
        update: OpenUiPartUpdate,
    ) -> Result<MessagePart, RepoError> {
        if let Some(status) = &update.parse_status
            && !matches!(
                status.as_str(),
                openui_parse_status::OK | openui_parse_status::ERROR
            )
        {
            return Err(RepoError::Validation(format!(
                "parse_status must be 'ok' or 'error', got '{status}'"
            )));
        }

        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let message = lock_message(&mut tx, message_id).await?;
        let parts = select_parts(&mut *tx, message_id).await.map_err(db_err)?;
        let part = parts
            .iter()
            .find(|part| part.id == part_id)
            .ok_or(RepoError::NotFound)?;
        if part.part_type != PartType::Openui {
            return Err(RepoError::Validation(
                "part is not an openui part".to_owned(),
            ));
        }

        let mut content = part.content.as_object().cloned().unwrap_or_default();
        if let Some(source) = &update.source {
            content.insert("text".to_owned(), json!(source));
            content.insert("status".to_owned(), json!("completed"));
        }
        if let Some(status) = &update.parse_status {
            content.insert("parse_status".to_owned(), json!(status));
        }
        if let Some(hash) = &update.registry_hash {
            content.insert("registry_hash".to_owned(), json!(hash));
        }
        let reports_ok = update.parse_status.as_deref() == Some(openui_parse_status::OK);
        if reports_ok {
            content.remove("error");
        } else if update.parse_status.as_deref() == Some(openui_parse_status::ERROR)
            && let Some(error) = &update.error
        {
            content.insert("error".to_owned(), json!(error));
        }

        let mut metadata = part.metadata.as_object().cloned().unwrap_or_default();
        if let Some(hash) = &update.registry_hash {
            metadata.insert("registry_hash".to_owned(), json!(hash));
        }
        if let Some(status) = &update.parse_status {
            metadata.insert("parse_status".to_owned(), json!(status));
        }
        if reports_ok {
            metadata.remove("error");
        } else if let Some(error) = &update.error {
            metadata.insert("error".to_owned(), json!(error));
        }
        if let Some(summary) = &update.rendered_summary {
            metadata.insert("rendered_summary".to_owned(), json!(summary));
        }

        let content = Value::Object(content);
        let metadata_value = Value::Object(metadata.clone());
        let row = sqlx::query_as::<_, PartRow>(&format!(
            "UPDATE message_parts SET content = $2, metadata = $3 WHERE id = $1 RETURNING {PART_COLUMNS}"
        ))
        .bind(part_id)
        .bind(&content)
        .bind(&metadata_value)
        .fetch_one(&mut *tx)
        .await
        .map_err(db_err)?;
        let updated = row.into_domain();

        let effective_status = update.parse_status.clone().or_else(|| {
            metadata
                .get("parse_status")
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
        let effective_hash = update.registry_hash.clone().or_else(|| {
            metadata
                .get("registry_hash")
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
        let event = event_row(
            "openui.completed",
            message.session_id,
            json!({
                "message_id": message_id,
                "session_id": message.session_id,
                "part_id": part_id,
                "parse_status": effective_status,
                "registry_hash": effective_hash,
                "error": metadata.get("error").cloned().unwrap_or(Value::Null),
            }),
        );
        let appended = append_event(&mut *tx, &event).await.map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        self.publish(&event, &appended);
        Ok(updated)
    }

    async fn mark_failed(
        &self,
        message_id: Uuid,
        error: Option<String>,
    ) -> Result<bool, RepoError> {
        self.mark_terminal(message_id, MessageStatus::Failed, error.map(Value::String))
            .await
    }

    async fn mark_failed_with_details(
        &self,
        message_id: Uuid,
        error: Option<Value>,
    ) -> Result<bool, RepoError> {
        self.mark_terminal(message_id, MessageStatus::Failed, error)
            .await
    }

    async fn mark_interrupted(&self, message_id: Uuid) -> Result<bool, RepoError> {
        self.mark_terminal(message_id, MessageStatus::Interrupted, None)
            .await
    }

    async fn delete_message(&self, session_id: Uuid, message_id: Uuid) -> Result<bool, RepoError> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let existing = sqlx::query_as::<_, MessageRow>(&format!(
            "SELECT {MESSAGE_COLUMNS} FROM messages WHERE id = $1 FOR UPDATE"
        ))
        .bind(message_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?;

        let Some(row) = existing else {
            return Ok(false);
        };
        if row.session_id != session_id {
            return Ok(false);
        }
        if row.deleted_at.is_some() {
            return Ok(true);
        }
        if !MessageStatus::from_db(&row.status).is_terminal() {
            return Err(RepoError::Conflict(
                "only completed, failed, or interrupted messages can be deleted".to_owned(),
            ));
        }

        sqlx::query("DELETE FROM message_parts WHERE message_id = $1")
            .bind(message_id)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        sqlx::query(
            "UPDATE messages SET content = '{}'::jsonb, metadata = '{}'::jsonb, deleted_at = now() \
             WHERE id = $1",
        )
        .bind(message_id)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;

        let event = event_row(
            "message.deleted",
            session_id,
            json!({ "message_id": message_id, "session_id": session_id }),
        );
        let appended = append_event(&mut *tx, &event).await.map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        self.publish(&event, &appended);
        Ok(true)
    }

    async fn mirror_message(
        &self,
        session_id: Uuid,
        mirrored: MirroredMessage,
    ) -> Result<Message, RepoError> {
        if mirrored.opencode_message_id.trim().is_empty() {
            return Err(RepoError::Validation(
                "mirrored message requires an OpenCode message id".to_owned(),
            ));
        }
        if mirrored.attempt < 1 {
            return Err(RepoError::Validation(
                "attempt must be at least 1".to_owned(),
            ));
        }

        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let existing = sqlx::query_as::<_, MessageRow>(&format!(
            "SELECT {MESSAGE_COLUMNS} FROM messages \
             WHERE session_id = $1 AND opencode_message_id = $2 FOR UPDATE"
        ))
        .bind(session_id)
        .bind(&mirrored.opencode_message_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?;

        let mut events: Vec<(NewEventRow, AppendedEvent)> = Vec::new();

        let message = match existing {
            None => {
                let id = Uuid::now_v7();
                let row = sqlx::query_as::<_, MessageRow>(&format!(
                    "INSERT INTO messages \
                     (id, session_id, opencode_message_id, role, status, model_provider, model_id, attempt, output_mode, content) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) RETURNING {MESSAGE_COLUMNS}"
                ))
                .bind(id)
                .bind(session_id)
                .bind(&mirrored.opencode_message_id)
                .bind(mirrored.role.as_str())
                .bind(mirrored.status.as_str())
                .bind(&mirrored.model_provider)
                .bind(&mirrored.model_id)
                .bind(mirrored.attempt)
                .bind(mirrored.output_mode.as_str())
                .bind(&mirrored.content)
                .fetch_one(&mut *tx)
                .await
                .map_err(db_err)?;
                let message = row.into_domain();
                for (index, part) in mirrored.parts.iter().enumerate() {
                    sqlx::query(
                        "INSERT INTO message_parts (id, message_id, ordinal, part_type, content, metadata) \
                         VALUES ($1, $2, $3, $4, $5, $6)",
                    )
                    .bind(Uuid::now_v7())
                    .bind(id)
                    .bind(index as i32)
                    .bind(part.part_type.as_str())
                    .bind(&part.content)
                    .bind(&part.metadata)
                    .execute(&mut *tx)
                    .await
                    .map_err(db_err)?;
                }
                touch_session(&mut *tx, session_id).await.map_err(db_err)?;

                let started = event_row("message.started", session_id, started_payload(&message));
                let appended = append_event(&mut *tx, &started).await.map_err(db_err)?;
                events.push((started, appended));
                match mirrored.status {
                    MessageStatus::Completed => {
                        let event =
                            event_row("message.completed", session_id, completed_payload(&message));
                        let appended = append_event(&mut *tx, &event).await.map_err(db_err)?;
                        events.push((event, appended));
                    }
                    MessageStatus::Failed => {
                        let event = event_row(
                            "message.failed",
                            session_id,
                            failed_payload(&message, "failed", None),
                        );
                        let appended = append_event(&mut *tx, &event).await.map_err(db_err)?;
                        events.push((event, appended));
                    }
                    MessageStatus::Interrupted => {
                        let event = event_row(
                            "message.failed",
                            session_id,
                            failed_payload(&message, "interrupted", None),
                        );
                        let appended = append_event(&mut *tx, &event).await.map_err(db_err)?;
                        events.push((event, appended));
                    }
                    MessageStatus::Pending | MessageStatus::Streaming => {}
                }
                message
            }
            Some(row) if row.deleted_at.is_some() => row.into_domain(),
            Some(row) => {
                let existing = row.into_domain();
                let parts = select_parts(&mut *tx, existing.id).await.map_err(db_err)?;
                let new_status = if !existing.status.is_terminal() && mirrored.status.is_terminal()
                {
                    mirrored.status
                } else {
                    existing.status
                };
                let content = if existing.content == json!({}) {
                    mirrored.content.clone()
                } else {
                    existing.content.clone()
                };
                let row = sqlx::query_as::<_, MessageRow>(&format!(
                    "UPDATE messages SET status = $2, content = $3, \
                     model_provider = COALESCE(model_provider, $4), \
                     model_id = COALESCE(model_id, $5) \
                     WHERE id = $1 RETURNING {MESSAGE_COLUMNS}"
                ))
                .bind(existing.id)
                .bind(new_status.as_str())
                .bind(&content)
                .bind(&mirrored.model_provider)
                .bind(&mirrored.model_id)
                .fetch_one(&mut *tx)
                .await
                .map_err(db_err)?;
                let message = row.into_domain();

                reconcile_parts(&mut tx, existing.id, &mirrored.parts, parts).await?;

                touch_session(&mut *tx, session_id).await.map_err(db_err)?;

                if new_status != existing.status {
                    let event = match new_status {
                        MessageStatus::Completed => {
                            event_row("message.completed", session_id, completed_payload(&message))
                        }
                        MessageStatus::Failed => event_row(
                            "message.failed",
                            session_id,
                            failed_payload(&message, "failed", None),
                        ),
                        MessageStatus::Interrupted => event_row(
                            "message.failed",
                            session_id,
                            failed_payload(&message, "interrupted", None),
                        ),
                        MessageStatus::Pending | MessageStatus::Streaming => {
                            unreachable!("terminal-only transition guarded above")
                        }
                    };
                    let appended = append_event(&mut *tx, &event).await.map_err(db_err)?;
                    events.push((event, appended));
                }
                message
            }
        };

        tx.commit().await.map_err(db_err)?;
        self.publish_all(&events);
        Ok(message)
    }
}

impl PgMessageRepository {
    async fn mark_terminal(
        &self,
        message_id: Uuid,
        target: MessageStatus,
        error: Option<Value>,
    ) -> Result<bool, RepoError> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let row = sqlx::query_as::<_, MessageRow>(&format!(
            "UPDATE messages SET status = $2 \
             WHERE id = $1 AND status IN ('pending', 'streaming') \
             RETURNING {MESSAGE_COLUMNS}"
        ))
        .bind(message_id)
        .bind(target.as_str())
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?;
        let Some(row) = row else {
            let exists: Option<Uuid> = sqlx::query_scalar("SELECT id FROM messages WHERE id = $1")
                .bind(message_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(db_err)?;
            tx.commit().await.map_err(db_err)?;
            if exists.is_none() {
                return Err(RepoError::NotFound);
            }
            return Ok(false);
        };
        let message = row.into_domain();

        if target == MessageStatus::Failed
            && let Some(error) = &error
        {
            let parts = select_parts(&mut *tx, message_id).await.map_err(db_err)?;
            sqlx::query(
                "INSERT INTO message_parts (id, message_id, ordinal, part_type, content) \
                 VALUES ($1, $2, $3, 'error', $4)",
            )
            .bind(Uuid::now_v7())
            .bind(message_id)
            .bind(next_ordinal(&parts))
            .bind(error_part_content(error))
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        }

        touch_session(&mut *tx, message.session_id)
            .await
            .map_err(db_err)?;

        let (reason, error_value) = match target {
            MessageStatus::Failed => ("failed", error.clone()),
            _ => ("interrupted", None),
        };
        let event = event_row(
            "message.failed",
            message.session_id,
            failed_payload(&message, reason, error_value.as_ref()),
        );
        let appended = append_event(&mut *tx, &event).await.map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        self.publish(&event, &appended);
        Ok(true)
    }
}

/// Build the persisted `error` part content for a failed message. A plain
/// string keeps the legacy `{error, reason, status}` shape; a structured
/// object (COR-07 gateway details) is stored with those fields plus an
/// `error` mirror of its message, so a reload shows what happened.
fn error_part_content(error: &Value) -> Value {
    match error {
        Value::String(text) => json!({"error": text, "reason": "failed", "status": "failed"}),
        Value::Object(map) => {
            let mut object = map.clone();
            if !object.contains_key("error")
                && let Some(message) = object.get("message").and_then(Value::as_str)
            {
                object.insert("error".to_owned(), json!(message));
            }
            object.insert("reason".to_owned(), json!("failed"));
            object.insert("status".to_owned(), json!("failed"));
            Value::Object(object)
        }
        other => json!({"error": other, "reason": "failed", "status": "failed"}),
    }
}

fn failed_payload(message: &Message, reason: &str, error: Option<&Value>) -> Value {
    json!({
        "id": message.id,
        "message_id": message.id,
        "session_id": message.session_id,
        "role": message.role.as_str(),
        "status": message.status.as_str(),
        "reason": reason,
        "error": error,
    })
}

/// Content to store for a matched mirrored part. A mirror of an
/// `openui` part carries no `registry_hash` (the gateway projection
/// knows only the source text), so overwriting the matched row would
/// drop the hash stamped on it at finalization when the mirror runs
/// afterwards. Preserve the existing hash -- from content, falling
/// back to metadata -- unless the mirror supplies one of its own.
/// Other part types are stored unchanged.
fn with_preserved_openui_registry_hash(existing: &MessagePart, mirrored: &MirroredPart) -> Value {
    if mirrored.part_type != PartType::Openui {
        return mirrored.content.clone();
    }
    let Value::Object(mut object) = mirrored.content.clone() else {
        return mirrored.content.clone();
    };
    if object
        .get("registry_hash")
        .and_then(Value::as_str)
        .is_none()
        && let Some(hash) = existing
            .content
            .get("registry_hash")
            .and_then(Value::as_str)
            .or_else(|| {
                existing
                    .metadata
                    .get("registry_hash")
                    .and_then(Value::as_str)
            })
    {
        object.insert("registry_hash".to_owned(), json!(hash));
    }
    Value::Object(object)
}

/// Reconcile mirrored parts into the existing part rows: match by
/// `(part_type, source_ordinal)` or tool identity where possible, update
/// matched rows with the authoritative content, insert the rest at the
/// next ordinal.
async fn reconcile_parts(
    tx: &mut sqlx::PgConnection,
    message_id: Uuid,
    mirrored_parts: &[MirroredPart],
    existing_parts: Vec<MessagePart>,
) -> Result<(), RepoError> {
    let mut current = existing_parts;
    let mut matched: HashSet<Uuid> = HashSet::new();

    for mirrored in mirrored_parts {
        let candidate = find_mirror_candidate(&current, mirrored, &matched);
        match candidate {
            Some(existing) => {
                let content = with_preserved_openui_registry_hash(existing, mirrored);
                let row = sqlx::query_as::<_, PartRow>(&format!(
                    "UPDATE message_parts SET content = $2 WHERE id = $1 RETURNING {PART_COLUMNS}"
                ))
                .bind(existing.id)
                .bind(&content)
                .fetch_one(&mut *tx)
                .await
                .map_err(db_err)?;
                let updated = row.into_domain();
                matched.insert(updated.id);
                if let Some(slot) = current.iter_mut().find(|part| part.id == updated.id) {
                    *slot = updated;
                }
            }
            None => {
                let ordinal = next_ordinal(&current);
                let row = sqlx::query_as::<_, PartRow>(&format!(
                    "INSERT INTO message_parts (id, message_id, ordinal, part_type, content, metadata) \
                     VALUES ($1, $2, $3, $4, $5, $6) RETURNING {PART_COLUMNS}"
                ))
                .bind(Uuid::now_v7())
                .bind(message_id)
                .bind(ordinal)
                .bind(mirrored.part_type.as_str())
                .bind(&mirrored.content)
                .bind(&mirrored.metadata)
                .fetch_one(&mut *tx)
                .await
                .map_err(db_err)?;
                let inserted = row.into_domain();
                matched.insert(inserted.id);
                current.push(inserted);
            }
        }
    }
    Ok(())
}

fn find_mirror_candidate<'a>(
    parts: &'a [MessagePart],
    mirrored: &MirroredPart,
    matched: &HashSet<Uuid>,
) -> Option<&'a MessagePart> {
    let candidates: Vec<&MessagePart> = parts
        .iter()
        .filter(|part| part.part_type == mirrored.part_type && !matched.contains(&part.id))
        .collect();

    // Exact identity first: source ordinal for text/reasoning, tool call
    // id for tools.
    if mirrored.part_type == PartType::Tool {
        if let Some(id) = tool_call_id_of(&mirrored.content)
            && let Some(found) = candidates
                .iter()
                .find(|part| tool_call_id_of(&part.content) == Some(id))
        {
            return Some(found);
        }
        let name = content_str(&mirrored.content, "name");
        if let Some(found) = candidates.iter().rev().find(|part| {
            content_str(&part.content, "name") == name
                && !matches!(content_status(part), "completed" | "failed")
        }) {
            return Some(found);
        }
    } else if let Some(source) = source_ordinal_of(&mirrored.content)
        && let Some(found) = candidates
            .iter()
            .find(|part| source_ordinal_of(&part.content) == Some(source))
    {
        return Some(found);
    }

    // A single unmatched candidate of this type is the same part (e.g. the
    // user text part created without a source ordinal).
    if candidates.len() == 1 {
        return candidates.first().copied();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn existing_part(part_type: PartType, content: Value, metadata: Value) -> MessagePart {
        MessagePart {
            id: Uuid::now_v7(),
            message_id: Uuid::now_v7(),
            ordinal: 0,
            part_type,
            content,
            metadata,
            created_at: Utc::now(),
        }
    }

    fn mirrored_part(part_type: PartType, content: Value) -> MirroredPart {
        MirroredPart {
            part_type,
            content,
            metadata: json!({}),
        }
    }

    #[test]
    fn openui_mirror_preserves_existing_content_registry_hash() {
        let existing = existing_part(
            PartType::Openui,
            json!({"text": "src", "registry_hash": "sha256:stamped"}),
            json!({"registry_hash": "sha256:stamped"}),
        );
        let mirrored = mirrored_part(
            PartType::Openui,
            json!({"text": "src", "status": "completed", "source_ordinal": 0}),
        );

        let stored = with_preserved_openui_registry_hash(&existing, &mirrored);

        assert_eq!(stored["registry_hash"], "sha256:stamped");
        assert_eq!(stored["text"], "src");
    }

    #[test]
    fn openui_mirror_falls_back_to_metadata_registry_hash() {
        let existing = existing_part(
            PartType::Openui,
            json!({"text": "src"}),
            json!({"registry_hash": "sha256:metadata"}),
        );
        let mirrored = mirrored_part(PartType::Openui, json!({"text": "src"}));

        let stored = with_preserved_openui_registry_hash(&existing, &mirrored);

        assert_eq!(stored["registry_hash"], "sha256:metadata");
    }

    #[test]
    fn openui_mirror_keeps_newly_supplied_registry_hash() {
        let existing = existing_part(
            PartType::Openui,
            json!({"text": "src", "registry_hash": "sha256:stamped"}),
            json!({}),
        );
        let mirrored = mirrored_part(
            PartType::Openui,
            json!({"text": "src", "registry_hash": "sha256:new"}),
        );

        let stored = with_preserved_openui_registry_hash(&existing, &mirrored);

        assert_eq!(stored["registry_hash"], "sha256:new");
    }

    #[test]
    fn non_openui_mirror_is_stored_unchanged() {
        let existing = existing_part(
            PartType::Text,
            json!({"text": "hi", "registry_hash": "sha256:stamped"}),
            json!({}),
        );
        let mirrored = mirrored_part(PartType::Text, json!({"text": "hi"}));

        let stored = with_preserved_openui_registry_hash(&existing, &mirrored);

        assert_eq!(stored, json!({"text": "hi"}));
    }

    #[test]
    fn openui_mirror_without_any_hash_stays_hashless() {
        let existing = existing_part(PartType::Openui, json!({"text": "src"}), json!({}));
        let mirrored = mirrored_part(PartType::Openui, json!({"text": "src"}));

        let stored = with_preserved_openui_registry_hash(&existing, &mirrored);

        assert_eq!(stored, json!({"text": "src"}));
    }

    #[test]
    fn openui_mirror_with_non_object_content_is_stored_unchanged() {
        let existing = existing_part(
            PartType::Openui,
            json!({"text": "src", "registry_hash": "sha256:stamped"}),
            json!({}),
        );
        let mirrored = mirrored_part(PartType::Openui, json!("src"));

        let stored = with_preserved_openui_registry_hash(&existing, &mirrored);

        assert_eq!(stored, json!("src"));
    }
}
