//! Chat prompt, streaming, and message mirror use cases (COR-03).
//!
//! `prompt` validates the session, subscribes to the gateway broadcast
//! **before** sending the prompt (broadcasts have no replay), persists the
//! user message and an assistant placeholder, spawns a consumer for the
//! normalized gateway events, and only then calls `gateway.prompt`.
//! The consumer persists text/reasoning/tool parts as events arrive and,
//! on execution completion (or when the broadcast lags, i.e. the gateway
//! stream reconnected and may have dropped frames), mirrors the final
//! message projection from `GET /api/session/{id}/message`.
//!
//! ISHTAR event emission (`message.started`/`delta`/`completed`/`failed`,
//! `tool_call.*`) happens inside the message repository, in the same
//! transaction as the state change, so every event is durable before it
//! is broadcast (ADR-006).

use std::collections::HashMap;
use std::sync::Arc;

use ishtar_domain::message::{
    Message, MessageRole, MessageStatus, MessageWithParts, NewMessage, NewMessagePart, PartType,
};
use ishtar_domain::session::{Session, SessionStatus};
use serde_json::{Map, Value, json};
use tokio::sync::broadcast;
use uuid::Uuid;

use crate::ports::message_repository::tool_status;
use crate::ports::{
    GatewayError, GatewayEvent, GatewayEventKind, GatewayMessage, GatewayPrompt, MessageRepository,
    MirroredMessage, MirroredPart, ModelGateway, ModelRef, RepoError, SessionRepository,
};

/// Input to [`ChatService::prompt`].
#[derive(Clone, Debug, PartialEq)]
pub struct PromptRequest {
    pub text: String,
    pub model: Option<ModelRef>,
    /// Optional OpenCode agent name; `None` uses the session default.
    pub agent: Option<String>,
}

/// The accepted prompt: the persisted user message, the gateway turn id,
/// and the assistant placeholder that streaming events will fill.
#[derive(Clone, Debug, PartialEq)]
pub struct PromptOutcome {
    /// Local id of the persisted user message.
    pub message_id: Uuid,
    /// OpenCode id of the user turn (`msg_…`).
    pub turn_id: String,
    /// Local id of the assistant placeholder.
    pub assistant_message_id: Uuid,
}

/// Errors returned by the chat use cases.
#[derive(Debug, thiserror::Error)]
pub enum ChatServiceError {
    #[error("invalid input: {0}")]
    Validation(String),
    #[error("not found")]
    NotFound,
    #[error("conflict: {0}")]
    Conflict(String),
    /// COR-07 busy guard: the session already has one prompt in flight.
    /// Maps to HTTP 409 `session_busy` at the API layer.
    #[error("session busy: {0}")]
    SessionBusy(String),
    #[error("database error: {0}")]
    Database(String),
    #[error("model gateway error: {0}")]
    Gateway(GatewayError),
}

impl From<RepoError> for ChatServiceError {
    fn from(error: RepoError) -> Self {
        match error {
            RepoError::Validation(message) => ChatServiceError::Validation(message),
            RepoError::NotFound => ChatServiceError::NotFound,
            RepoError::Conflict(message) => ChatServiceError::Conflict(message),
            RepoError::Database(message) => ChatServiceError::Database(message),
        }
    }
}

impl From<GatewayError> for ChatServiceError {
    fn from(error: GatewayError) -> Self {
        ChatServiceError::Gateway(error)
    }
}

/// Shared per-session in-flight registry for the COR-07 busy guard: maps a
/// session id to the token of the turn currently in flight. One registry
/// per API process (`AppState` owns it and hands it to every
/// `ChatService` it builds); the persisted streaming placeholder is the
/// durable backstop.
pub type InFlightRegistry = Arc<std::sync::Mutex<HashMap<Uuid, Uuid>>>;

/// Create an empty in-flight registry.
pub fn new_in_flight_registry() -> InFlightRegistry {
    Arc::new(std::sync::Mutex::new(HashMap::new()))
}

/// Ownership token for one in-flight turn. Dropping it releases the busy
/// slot — but only when the registry still holds this token, so a stale
/// consumer finishing late cannot release a newer turn's slot.
struct InFlightToken {
    registry: InFlightRegistry,
    session_id: Uuid,
    token: Uuid,
}

impl Drop for InFlightToken {
    fn drop(&mut self) {
        release_in_flight(&self.registry, self.session_id, self.token);
    }
}

fn release_in_flight(registry: &InFlightRegistry, session_id: Uuid, token: Uuid) {
    if let Ok(mut locked) = registry.lock()
        && locked.get(&session_id) == Some(&token)
    {
        locked.remove(&session_id);
    }
}

/// Streaming chat over the session and message repositories plus the
/// model gateway. Cheap to clone (the ports are `Arc`s); a clone is moved
/// into each prompt's consumer task.
#[derive(Clone)]
pub struct ChatService {
    sessions: Arc<dyn SessionRepository>,
    messages: Arc<dyn MessageRepository>,
    gateway: Arc<dyn ModelGateway>,
    in_flight: InFlightRegistry,
}

impl ChatService {
    pub fn new(
        sessions: Arc<dyn SessionRepository>,
        messages: Arc<dyn MessageRepository>,
        gateway: Arc<dyn ModelGateway>,
    ) -> Self {
        Self::with_in_flight_registry(sessions, messages, gateway, new_in_flight_registry())
    }

    /// Build with a caller-shared in-flight registry (see
    /// [`InFlightRegistry`]). Services built per request must share the
    /// registry or the busy guard cannot see concurrent prompts.
    pub fn with_in_flight_registry(
        sessions: Arc<dyn SessionRepository>,
        messages: Arc<dyn MessageRepository>,
        gateway: Arc<dyn ModelGateway>,
        in_flight: InFlightRegistry,
    ) -> Self {
        Self {
            sessions,
            messages,
            gateway,
            in_flight,
        }
    }

    /// Acquire the one-in-flight slot for a session, checking both the
    /// shared registry and the durable streaming placeholder. The
    /// returned token is held for the turn's lifetime (by the consumer
    /// task) and releases the slot on drop.
    async fn acquire_turn(&self, session_id: Uuid) -> Result<InFlightToken, ChatServiceError> {
        let token = Uuid::now_v7();
        {
            let mut locked = self
                .in_flight
                .lock()
                .map_err(|_| ChatServiceError::Database("in-flight registry poisoned".into()))?;
            if locked.contains_key(&session_id) {
                return Err(ChatServiceError::SessionBusy(
                    "session already has a message in flight".to_owned(),
                ));
            }
            locked.insert(session_id, token);
        }
        let acquired = InFlightToken {
            registry: Arc::clone(&self.in_flight),
            session_id,
            token,
        };
        match self.messages.latest_streaming_assistant(session_id).await {
            Ok(None) => Ok(acquired),
            Ok(Some(_)) => Err(ChatServiceError::SessionBusy(
                "session already has a message in flight".to_owned(),
            )),
            Err(error) => Err(error.into()),
        }
    }

    /// Release a turn's slot explicitly (prompt failure, interrupt). The
    /// consumer token's own drop becomes a no-op afterwards because the
    /// registry no longer holds its token (or holds a newer turn's).
    fn release_turn(&self, session_id: Uuid, token: Uuid) {
        release_in_flight(&self.in_flight, session_id, token);
    }

    /// Release whatever slot a session holds, regardless of token
    /// (interrupt path: the in-flight turn is over from the user's view).
    fn clear_turn(&self, session_id: Uuid) {
        if let Ok(mut locked) = self.in_flight.lock() {
            locked.remove(&session_id);
        }
    }

    /// Send a chat prompt: persist the user message and an assistant
    /// placeholder, subscribe to gateway events before prompting, and
    /// hand the turn to the gateway. Streaming continues in the spawned
    /// consumer; callers observe progress through the message list and
    /// the durable event stream.
    pub async fn prompt(
        &self,
        session_id: Uuid,
        request: PromptRequest,
    ) -> Result<PromptOutcome, ChatServiceError> {
        validate_text(&request.text)?;
        let model = validate_model(request.model.clone())?;
        let (session, opencode_session_id) = self.load_active_session(session_id).await?;
        self.start_turn(
            &session,
            &opencode_session_id,
            &request.text,
            model,
            request.agent,
            1,
        )
        .await
    }

    /// Retry a failed (or interrupted) assistant turn: re-send the
    /// preceding user text as the next attempt. Attempt 1 stays intact.
    pub async fn retry(
        &self,
        session_id: Uuid,
        message_id: Uuid,
    ) -> Result<PromptOutcome, ChatServiceError> {
        let (session, opencode_session_id) = self.load_active_session(session_id).await?;
        let target = self
            .messages
            .get_message(message_id)
            .await?
            .filter(|message| message.session_id == session_id)
            .ok_or(ChatServiceError::NotFound)?;
        let all = self.messages.list_messages(session_id).await?;

        let (text, model, attempt) = match target.role {
            MessageRole::Assistant => {
                let index = all
                    .iter()
                    .position(|item| item.message.id == target.id)
                    .ok_or(ChatServiceError::NotFound)?;
                let user = all[..index]
                    .iter()
                    .rev()
                    .find(|item| item.message.role == MessageRole::User)
                    .ok_or_else(|| {
                        ChatServiceError::Validation(
                            "no preceding user message to retry".to_owned(),
                        )
                    })?;
                (message_text(user), model_of(&target), target.attempt + 1)
            }
            MessageRole::User => {
                let with_parts = all
                    .iter()
                    .find(|item| item.message.id == target.id)
                    .ok_or(ChatServiceError::NotFound)?;
                let attempt = all
                    .iter()
                    .filter(|item| item.message.role == MessageRole::Assistant)
                    .map(|item| item.message.attempt)
                    .max()
                    .map_or(1, |max| max + 1);
                (message_text(with_parts), model_of(&target), attempt)
            }
            MessageRole::System | MessageRole::Tool => {
                return Err(ChatServiceError::Validation(format!(
                    "cannot retry a {} message",
                    target.role.as_str()
                )));
            }
        };
        validate_text(&text)?;
        self.start_turn(&session, &opencode_session_id, &text, model, None, attempt)
            .await
    }

    /// Interrupt the in-flight turn: tell the gateway to stop, then mark
    /// the locally streaming assistant message `interrupted`. Idempotent
    /// when nothing is streaming.
    pub async fn interrupt(&self, session_id: Uuid) -> Result<(), ChatServiceError> {
        let session = self.load_session(session_id).await?;
        let opencode_session_id = session
            .opencode_session_id
            .clone()
            .filter(|id| !id.trim().is_empty())
            .ok_or_else(|| {
                ChatServiceError::Conflict("session has no gateway mapping".to_owned())
            })?;
        // Idempotent (COR-07): interrupting an idle session is a 204, so a
        // gateway that reports the session already idle/gone
        // (404/409) is treated as success; other failures still surface.
        match self.gateway.interrupt(&opencode_session_id).await {
            Ok(()) => {}
            Err(GatewayError::NotFound(_) | GatewayError::Conflict(_)) => {}
            Err(error) => return Err(error.into()),
        }
        self.clear_turn(session_id);
        if let Some(active) = self.messages.latest_streaming_assistant(session_id).await? {
            self.messages.mark_interrupted(active.id).await?;
        }
        Ok(())
    }

    /// List a session's messages with parts, oldest first. `cursor` is the
    /// last message id of the previous page; results resume after it.
    pub async fn list_messages(
        &self,
        session_id: Uuid,
        cursor: Option<Uuid>,
    ) -> Result<Vec<MessageWithParts>, ChatServiceError> {
        self.load_session(session_id).await?;
        let all = self.messages.list_messages(session_id).await?;
        match cursor {
            None => Ok(all),
            Some(cursor_id) => {
                let index = all
                    .iter()
                    .position(|item| item.message.id == cursor_id)
                    .ok_or_else(|| ChatServiceError::Validation("unknown cursor".to_owned()))?;
                Ok(all.into_iter().skip(index + 1).collect())
            }
        }
    }

    /// Fetch one message (with parts) belonging to a session.
    pub async fn get_message(
        &self,
        session_id: Uuid,
        message_id: Uuid,
    ) -> Result<MessageWithParts, ChatServiceError> {
        self.load_session(session_id).await?;
        let found = self
            .messages
            .get_message_with_parts(message_id)
            .await?
            .filter(|item| item.message.session_id == session_id)
            .ok_or(ChatServiceError::NotFound)?;
        Ok(found)
    }

    /// Handle one normalized gateway event outside a prompt consumer
    /// (routing by the event's OpenCode session id). Returns the affected
    /// local message id, if any. Events for unknown sessions and kinds
    /// with no chat projection are ignored.
    pub async fn on_gateway_event(
        &self,
        event: GatewayEvent,
    ) -> Result<Option<Uuid>, ChatServiceError> {
        let Some(opencode_session_id) = event.session_id.as_deref() else {
            return Ok(None);
        };
        let Some(session) = self
            .sessions
            .get_by_opencode_session_id(opencode_session_id)
            .await?
        else {
            return Ok(None);
        };
        self.handle_gateway_event(session.id, None, &event).await
    }

    /// Mirror the gateway's final message projection for a session into
    /// the store. Returns how many gateway messages were reconciled.
    /// Messages are ordered by their gateway creation time first because
    /// the gateway returns newest-first.
    pub async fn mirror_session_messages(
        &self,
        session_id: Uuid,
    ) -> Result<usize, ChatServiceError> {
        let session = self.load_session(session_id).await?;
        let opencode_session_id = session
            .opencode_session_id
            .clone()
            .filter(|id| !id.trim().is_empty())
            .ok_or_else(|| {
                ChatServiceError::Conflict("session has no gateway mapping".to_owned())
            })?;
        let mut gateway_messages = self.gateway.messages(&opencode_session_id).await?;
        gateway_messages.sort_by_key(|message| {
            message
                .raw
                .get("time")
                .and_then(|time| time.get("created"))
                .and_then(Value::as_i64)
                .unwrap_or_default()
        });
        let mut count = 0;
        for gateway_message in &gateway_messages {
            if let Some(mirrored) = parse_mirrored_message(gateway_message) {
                self.messages.mirror_message(session_id, mirrored).await?;
                count += 1;
            }
        }
        Ok(count)
    }

    /// Shared prompt path for `prompt` and `retry`: subscribe, persist,
    /// spawn the consumer, then call the gateway.
    async fn start_turn(
        &self,
        session: &Session,
        opencode_session_id: &str,
        text: &str,
        model: Option<ModelRef>,
        agent: Option<String>,
        attempt: i32,
    ) -> Result<PromptOutcome, ChatServiceError> {
        // COR-07 busy guard: one in-flight prompt per session. Checked
        // before anything is persisted, so a rejected second prompt
        // leaves no stray user message behind. The token moves into the
        // consumer task and releases the slot when the turn ends.
        let in_flight = self.acquire_turn(session.id).await?;
        let in_flight_token = in_flight.token;
        // Subscribe BEFORE prompting: the broadcast has no replay, so a
        // subscription created after the gateway call could miss the
        // first streamed events.
        let receiver = self.gateway.subscribe();

        let (model_provider, model_id) = effective_model(session, &model);
        let user = self
            .messages
            .create_message(NewMessage {
                session_id: session.id,
                opencode_message_id: None,
                role: MessageRole::User,
                status: MessageStatus::Completed,
                model_provider: model_provider.clone(),
                model_id: model_id.clone(),
                attempt: 1,
                content: json!({ "text": text }),
                parts: vec![NewMessagePart {
                    ordinal: 0,
                    part_type: PartType::Text,
                    content: json!({ "text": text, "status": "completed" }),
                }],
            })
            .await?;

        let placeholder = self
            .messages
            .create_message(NewMessage {
                session_id: session.id,
                opencode_message_id: None,
                role: MessageRole::Assistant,
                status: MessageStatus::Streaming,
                model_provider,
                model_id,
                attempt,
                content: json!({}),
                parts: Vec::new(),
            })
            .await?;

        let consumer = self.clone();
        let consumer_session_id = session.id;
        let consumer_opencode_id = opencode_session_id.to_owned();
        let placeholder_id = placeholder.id;
        let handle = tokio::spawn(async move {
            consumer
                .consume_events(
                    consumer_session_id,
                    consumer_opencode_id,
                    placeholder_id,
                    receiver,
                    in_flight,
                )
                .await;
        });

        let prompt_result = self
            .gateway
            .prompt(
                opencode_session_id,
                GatewayPrompt {
                    text: text.to_owned(),
                    model,
                    agent,
                    skills: Vec::new(),
                    files: Vec::new(),
                    idempotency_key: Uuid::now_v7(),
                },
            )
            .await;

        match prompt_result {
            Ok(receipt) => {
                if let Err(error) = self
                    .messages
                    .bind_opencode_message_id(user.id, &receipt.message_id, None, None)
                    .await
                {
                    tracing::warn!(
                        message_id = %user.id,
                        error = %error,
                        "failed to bind OpenCode user message id"
                    );
                }
                Ok(PromptOutcome {
                    message_id: user.id,
                    turn_id: receipt.message_id,
                    assistant_message_id: placeholder.id,
                })
            }
            Err(error) => {
                handle.abort();
                self.release_turn(session.id, in_flight_token);
                // Structured gateway error (COR-07): the stable code and
                // retry-after land on the assistant's error part, so a
                // reload still shows exactly what happened.
                if let Err(mark_error) = self
                    .messages
                    .mark_failed_with_details(placeholder.id, Some(error.stable_details()))
                    .await
                {
                    tracing::warn!(
                        message_id = %placeholder.id,
                        error = %mark_error,
                        "failed to mark assistant placeholder failed after gateway error"
                    );
                }
                Err(ChatServiceError::Gateway(error))
            }
        }
    }

    /// Consume one session's gateway events until the execution reaches a
    /// terminal state or the broadcast closes.
    async fn consume_events(
        &self,
        session_id: Uuid,
        opencode_session_id: String,
        placeholder_id: Uuid,
        mut receiver: broadcast::Receiver<GatewayEvent>,
        // Held for the turn's lifetime; dropping it (terminal event,
        // channel close, or task abort) releases the busy slot.
        _in_flight: InFlightToken,
    ) {
        loop {
            match receiver.recv().await {
                Ok(event) => {
                    if event.session_id.as_deref() != Some(opencode_session_id.as_str()) {
                        continue;
                    }
                    let terminal = matches!(
                        event.kind,
                        GatewayEventKind::ExecutionSucceeded
                            | GatewayEventKind::ExecutionFailed
                            | GatewayEventKind::ExecutionInterrupted
                    );
                    if let Err(error) = self
                        .handle_gateway_event(session_id, Some(placeholder_id), &event)
                        .await
                    {
                        tracing::warn!(
                            session_id = %session_id,
                            error = %error,
                            "failed to handle gateway chat event"
                        );
                    }
                    if terminal {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    // The gateway stream reconnected and dropped frames;
                    // reconcile from the message projection.
                    tracing::warn!(
                        session_id = %session_id,
                        skipped,
                        "gateway event consumer lagged; mirroring messages"
                    );
                    if let Err(error) = self.mirror_session_messages(session_id).await {
                        tracing::warn!(
                            session_id = %session_id,
                            error = %error,
                            "message mirror after lag failed"
                        );
                    }
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    }

    /// Apply one normalized gateway event for a known local session.
    async fn handle_gateway_event(
        &self,
        session_id: Uuid,
        placeholder_id: Option<Uuid>,
        event: &GatewayEvent,
    ) -> Result<Option<Uuid>, ChatServiceError> {
        match &event.kind {
            GatewayEventKind::SessionCreated
            | GatewayEventKind::ExecutionStarted
            | GatewayEventKind::UsageRecorded
            | GatewayEventKind::PermissionAsked
            | GatewayEventKind::PermissionReplied => Ok(None),

            GatewayEventKind::Unknown(raw) => {
                tracing::debug!(session_id = %session_id, event_type = %raw, "ignoring unknown gateway event");
                Ok(None)
            }

            GatewayEventKind::TextStarted | GatewayEventKind::ReasoningStarted => {
                let assistant = self
                    .ensure_assistant(session_id, placeholder_id, event)
                    .await?;
                Ok(Some(assistant.id))
            }

            GatewayEventKind::TextDelta | GatewayEventKind::ReasoningDelta => {
                let part_type = if event.kind == GatewayEventKind::TextDelta {
                    PartType::Text
                } else {
                    PartType::Reasoning
                };
                let assistant = self
                    .ensure_assistant(session_id, placeholder_id, event)
                    .await?;
                self.messages
                    .append_delta(
                        assistant.id,
                        part_type,
                        payload_ordinal(&event.payload),
                        payload_delta(&event.payload).unwrap_or_default(),
                    )
                    .await?;
                Ok(Some(assistant.id))
            }

            GatewayEventKind::TextEnded => {
                let assistant = self
                    .ensure_assistant(session_id, placeholder_id, event)
                    .await?;
                self.messages
                    .finalize_part(
                        assistant.id,
                        PartType::Text,
                        payload_ordinal(&event.payload),
                        payload_final_text(&event.payload),
                    )
                    .await?;
                self.messages.complete_message(assistant.id).await?;
                Ok(Some(assistant.id))
            }

            GatewayEventKind::ReasoningEnded => {
                let assistant = self
                    .ensure_assistant(session_id, placeholder_id, event)
                    .await?;
                // Reasoning ending does not complete the message: text (or
                // a tool call) follows in the same turn.
                self.messages
                    .finalize_part(
                        assistant.id,
                        PartType::Reasoning,
                        payload_ordinal(&event.payload),
                        payload_final_text(&event.payload),
                    )
                    .await?;
                Ok(Some(assistant.id))
            }

            GatewayEventKind::ToolInputStarted
            | GatewayEventKind::ToolCalled
            | GatewayEventKind::ToolSucceeded
            | GatewayEventKind::ToolFailed => {
                let assistant = self
                    .ensure_assistant(session_id, placeholder_id, event)
                    .await?;
                let (status, input, output, error) = match &event.kind {
                    GatewayEventKind::ToolInputStarted => (tool_status::STARTED, None, None, None),
                    GatewayEventKind::ToolCalled => (
                        tool_status::CALLED,
                        payload_tool_input(&event.payload),
                        None,
                        None,
                    ),
                    GatewayEventKind::ToolSucceeded => (
                        tool_status::COMPLETED,
                        payload_tool_input(&event.payload),
                        payload_tool_output(&event.payload),
                        None,
                    ),
                    _ => (
                        tool_status::FAILED,
                        payload_tool_input(&event.payload),
                        None,
                        error_text(&event.payload),
                    ),
                };
                self.messages
                    .upsert_tool_part(
                        assistant.id,
                        tool_call_id(&event.payload),
                        payload_str(&event.payload, &["name", "tool", "toolName"]),
                        input,
                        status,
                        output,
                        error,
                    )
                    .await?;
                Ok(Some(assistant.id))
            }

            GatewayEventKind::ExecutionSucceeded => {
                // Mirror first so missed frames heal from the projection.
                match self.mirror_session_messages(session_id).await {
                    Ok(count) => {
                        tracing::debug!(session_id = %session_id, mirrored = count, "mirrored final messages");
                    }
                    Err(error) => {
                        tracing::warn!(
                            session_id = %session_id,
                            error = %error,
                            "final message mirror failed; completing locally"
                        );
                    }
                }
                if let Some(active) = self.messages.latest_streaming_assistant(session_id).await? {
                    self.messages.complete_message(active.id).await?;
                    return Ok(Some(active.id));
                }
                Ok(placeholder_id)
            }

            GatewayEventKind::ExecutionFailed => {
                match self
                    .resolve_terminal_assistant(session_id, placeholder_id, event)
                    .await?
                {
                    Some(assistant) => {
                        let details =
                            error_text(&event.payload).map(|text| json!({ "message": text }));
                        self.messages
                            .mark_failed_with_details(assistant.id, details)
                            .await?;
                        Ok(Some(assistant.id))
                    }
                    None => Ok(None),
                }
            }

            GatewayEventKind::ExecutionInterrupted => {
                match self
                    .resolve_terminal_assistant(session_id, placeholder_id, event)
                    .await?
                {
                    Some(assistant) => {
                        self.messages.mark_interrupted(assistant.id).await?;
                        Ok(Some(assistant.id))
                    }
                    None => Ok(None),
                }
            }
        }
    }

    /// Find the local assistant message a streamed event belongs to:
    /// by OpenCode id, by binding the prompt placeholder, by the latest
    /// streaming assistant, or by creating a new row (attempt inherited
    /// from the placeholder when one is in play).
    async fn ensure_assistant(
        &self,
        session_id: Uuid,
        placeholder_id: Option<Uuid>,
        event: &GatewayEvent,
    ) -> Result<Message, ChatServiceError> {
        let (payload_provider, payload_model_id) = payload_model(&event.payload)
            .map_or((None, None), |(provider, model)| {
                (Some(provider), Some(model))
            });

        if let Some(opencode_id) = assistant_message_id(&event.payload) {
            if let Some(existing) = self
                .messages
                .get_by_opencode_message_id(session_id, opencode_id)
                .await?
            {
                if payload_provider.is_some() || payload_model_id.is_some() {
                    let bound = self
                        .messages
                        .bind_opencode_message_id(
                            existing.id,
                            opencode_id,
                            payload_provider,
                            payload_model_id,
                        )
                        .await?;
                    return Ok(bound);
                }
                return Ok(existing);
            }
            if let Some(placeholder) = placeholder_id {
                match self
                    .messages
                    .bind_opencode_message_id(
                        placeholder,
                        opencode_id,
                        payload_provider.clone(),
                        payload_model_id.clone(),
                    )
                    .await
                {
                    Ok(bound) => return Ok(bound),
                    // Already bound to an earlier step of this turn: this
                    // event starts the next assistant message.
                    Err(RepoError::Conflict(_)) => {}
                    Err(error) => return Err(error.into()),
                }
            }
            let attempt = self.turn_attempt(placeholder_id).await;
            let (model_provider, model_id) = self
                .event_model(session_id, payload_provider, payload_model_id)
                .await;
            return Ok(self
                .messages
                .create_message(NewMessage {
                    session_id,
                    opencode_message_id: Some(opencode_id.to_owned()),
                    role: MessageRole::Assistant,
                    status: MessageStatus::Streaming,
                    model_provider,
                    model_id,
                    attempt,
                    content: json!({}),
                    parts: Vec::new(),
                })
                .await?);
        }

        if let Some(active) = self.messages.latest_streaming_assistant(session_id).await? {
            return Ok(active);
        }
        if let Some(placeholder) = placeholder_id
            && let Some(message) = self.messages.get_message(placeholder).await?
        {
            return Ok(message);
        }
        let (model_provider, model_id) = self
            .event_model(session_id, payload_provider, payload_model_id)
            .await;
        Ok(self
            .messages
            .create_message(NewMessage {
                session_id,
                opencode_message_id: None,
                role: MessageRole::Assistant,
                status: MessageStatus::Streaming,
                model_provider,
                model_id,
                attempt: 1,
                content: json!({}),
                parts: Vec::new(),
            })
            .await?)
    }

    /// The assistant row a terminal execution event applies to, without
    /// creating one.
    async fn resolve_terminal_assistant(
        &self,
        session_id: Uuid,
        placeholder_id: Option<Uuid>,
        event: &GatewayEvent,
    ) -> Result<Option<Message>, ChatServiceError> {
        if let Some(opencode_id) = assistant_message_id(&event.payload)
            && let Some(found) = self
                .messages
                .get_by_opencode_message_id(session_id, opencode_id)
                .await?
        {
            return Ok(Some(found));
        }
        if let Some(active) = self.messages.latest_streaming_assistant(session_id).await? {
            return Ok(Some(active));
        }
        match placeholder_id {
            Some(placeholder) => Ok(self.messages.get_message(placeholder).await?),
            None => Ok(None),
        }
    }

    async fn turn_attempt(&self, placeholder_id: Option<Uuid>) -> i32 {
        match placeholder_id {
            Some(placeholder) => match self.messages.get_message(placeholder).await {
                Ok(Some(message)) => message.attempt,
                _ => 1,
            },
            None => 1,
        }
    }

    /// Model for a newly created assistant row: the event payload wins,
    /// then the session's configured model.
    async fn event_model(
        &self,
        session_id: Uuid,
        provider: Option<String>,
        model: Option<String>,
    ) -> (Option<String>, Option<String>) {
        if provider.is_some() || model.is_some() {
            return (provider, model);
        }
        match self.sessions.get(session_id).await {
            Ok(Some(session)) => (session.model_provider, session.model_id),
            _ => (None, None),
        }
    }

    async fn load_session(&self, session_id: Uuid) -> Result<Session, ChatServiceError> {
        self.sessions
            .get(session_id)
            .await?
            .ok_or(ChatServiceError::NotFound)
    }

    async fn load_active_session(
        &self,
        session_id: Uuid,
    ) -> Result<(Session, String), ChatServiceError> {
        let session = self.load_session(session_id).await?;
        if session.status != SessionStatus::Active {
            return Err(ChatServiceError::Conflict(format!(
                "session is not active (status: {})",
                session.status.as_str()
            )));
        }
        let opencode_session_id = session
            .opencode_session_id
            .clone()
            .filter(|id| !id.trim().is_empty())
            .ok_or_else(|| {
                ChatServiceError::Conflict("session has no gateway mapping".to_owned())
            })?;
        Ok((session, opencode_session_id))
    }
}

fn validate_text(text: &str) -> Result<(), ChatServiceError> {
    if text.trim().is_empty() {
        return Err(ChatServiceError::Validation(
            "text must not be blank".to_owned(),
        ));
    }
    Ok(())
}

fn validate_model(model: Option<ModelRef>) -> Result<Option<ModelRef>, ChatServiceError> {
    match model {
        None => Ok(None),
        Some(model) => {
            if model.provider_id.trim().is_empty() || model.model_id.trim().is_empty() {
                return Err(ChatServiceError::Validation(
                    "model provider_id and model_id must not be blank".to_owned(),
                ));
            }
            Ok(Some(ModelRef {
                provider_id: model.provider_id.trim().to_owned(),
                model_id: model.model_id.trim().to_owned(),
                variant: model.variant,
            }))
        }
    }
}

fn effective_model(
    session: &Session,
    model: &Option<ModelRef>,
) -> (Option<String>, Option<String>) {
    match model {
        Some(model) => (
            Some(model.provider_id.clone()),
            Some(model.model_id.clone()),
        ),
        None => (session.model_provider.clone(), session.model_id.clone()),
    }
}

fn model_of(message: &Message) -> Option<ModelRef> {
    match (&message.model_provider, &message.model_id) {
        (Some(provider_id), Some(model_id)) => Some(ModelRef {
            provider_id: provider_id.clone(),
            model_id: model_id.clone(),
            variant: None,
        }),
        _ => None,
    }
}

fn message_text(item: &MessageWithParts) -> String {
    if let Some(text) = item.message.content.get("text").and_then(Value::as_str) {
        return text.to_owned();
    }
    item.parts
        .iter()
        .find(|part| part.part_type == PartType::Text)
        .and_then(|part| part.content.get("text").and_then(Value::as_str))
        .unwrap_or_default()
        .to_owned()
}

/// First string field among `keys`, trimmed of surrounding whitespace
/// only for the returned slice boundaries (values are returned as-is).
pub(crate) fn payload_str<'a>(payload: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| payload.get(*key).and_then(Value::as_str))
        .filter(|value| !value.is_empty())
}

/// The OpenCode assistant message id carried by an event payload.
/// Deliberately excludes the bare `id` field: on tool events that is the
/// tool call id, not a message id.
pub(crate) fn assistant_message_id(payload: &Value) -> Option<&str> {
    payload_str(
        payload,
        &[
            "assistantMessageID",
            "assistantMessageId",
            "assistant_message_id",
            "messageID",
            "messageId",
            "message_id",
        ],
    )
}

pub(crate) fn tool_call_id(payload: &Value) -> Option<&str> {
    payload_str(
        payload,
        &[
            "toolCallID",
            "toolCallId",
            "tool_call_id",
            "callID",
            "callId",
            "id",
        ],
    )
}

pub(crate) fn payload_delta(payload: &Value) -> Option<&str> {
    payload_str(payload, &["delta", "text"])
}

pub(crate) fn payload_final_text(payload: &Value) -> Option<&str> {
    payload_str(payload, &["text", "fullText", "full_text"])
}

pub(crate) fn payload_ordinal(payload: &Value) -> Option<i64> {
    payload
        .get("ordinal")
        .and_then(|value| value.as_i64().or_else(|| value.as_u64().map(|v| v as i64)))
}

/// Provider/model pair from a nested `model` object or flat fields.
pub(crate) fn payload_model(payload: &Value) -> Option<(String, String)> {
    if let Some(model) = payload.get("model") {
        let provider = payload_str(model, &["providerID", "providerId", "provider_id"]);
        let model_id = payload_str(model, &["id", "modelID", "modelId", "model_id"]);
        if let (Some(provider), Some(model_id)) = (provider, model_id) {
            return Some((provider.to_owned(), model_id.to_owned()));
        }
        return None;
    }
    let provider = payload_str(payload, &["providerID", "providerId", "provider_id"]);
    let model_id = payload_str(payload, &["modelID", "modelId", "model_id"]);
    match (provider, model_id) {
        (Some(provider), Some(model_id)) => Some((provider.to_owned(), model_id.to_owned())),
        _ => None,
    }
}

pub(crate) fn error_text(payload: &Value) -> Option<String> {
    if let Some(error) = payload.get("error") {
        if let Some(text) = error.as_str() {
            if !text.is_empty() {
                return Some(text.to_owned());
            }
        } else if let Some(text) = payload_str(error, &["message", "error"]) {
            return Some(text.to_owned());
        }
    }
    payload_str(payload, &["message", "reason"])
        .filter(|text| !text.is_empty())
        .map(ToOwned::to_owned)
}

fn payload_tool_input(payload: &Value) -> Option<Value> {
    ["input", "args", "arguments"]
        .iter()
        .find_map(|key| payload.get(*key).cloned())
}

fn payload_tool_output(payload: &Value) -> Option<Value> {
    ["content", "output", "result"]
        .iter()
        .find_map(|key| payload.get(*key).cloned())
}

/// Normalize one gateway message projection into a [`MirroredMessage`].
/// Returns `None` for non-turn messages (`idle`, `system`, …) the live
/// server interleaves into the projection.
pub(crate) fn parse_mirrored_message(gateway: &GatewayMessage) -> Option<MirroredMessage> {
    let raw = &gateway.raw;
    let role_name = payload_str(raw, &["role", "type"]).unwrap_or(gateway.role.as_str());
    let role = match role_name {
        "user" => MessageRole::User,
        "assistant" => MessageRole::Assistant,
        _ => return None,
    };
    let opencode_message_id = payload_str(raw, &["id"]).unwrap_or(gateway.id.as_str());
    if opencode_message_id.is_empty() {
        return None;
    }
    let (model_provider, model_id) = payload_model(raw)
        .map_or((None, None), |(provider, model)| {
            (Some(provider), Some(model))
        });
    let failed = raw.get("error").is_some_and(|error| !error.is_null())
        || payload_str(raw, &["finish"]).is_some_and(|finish| {
            finish.eq_ignore_ascii_case("error") || finish.eq_ignore_ascii_case("failed")
        });
    let status = match role {
        MessageRole::User => MessageStatus::Completed,
        _ if failed => MessageStatus::Failed,
        _ => MessageStatus::Completed,
    };

    let mut parts: Vec<MirroredPart> = Vec::new();
    match role {
        MessageRole::User => {
            let text = raw
                .get("payload")
                .and_then(|payload| payload.get("text"))
                .and_then(Value::as_str)
                .or_else(|| payload_str(raw, &["text"]));
            if let Some(text) = text {
                parts.push(MirroredPart {
                    part_type: PartType::Text,
                    content: json!({ "text": text, "status": "completed" }),
                });
            }
        }
        MessageRole::Assistant => {
            let mut counters: Map<String, Value> = Map::new();
            let next_source = |counters: &mut Map<String, Value>, kind: &str| -> i64 {
                let entry = counters.entry(kind.to_owned()).or_insert(json!(0));
                let value = entry.as_i64().unwrap_or_default();
                *entry = json!(value + 1);
                value
            };
            if let Some(content) = raw.get("content").and_then(Value::as_array) {
                for item in content {
                    let item_type = payload_str(item, &["type", "role"]).unwrap_or_default();
                    match item_type {
                        "tool" => {
                            parts.push(mirrored_tool_part(item));
                        }
                        "reasoning" => {
                            if let Some(text) = payload_str(item, &["text", "content"]) {
                                let source = next_source(&mut counters, "reasoning");
                                parts.push(MirroredPart {
                                    part_type: PartType::Reasoning,
                                    content: json!({
                                        "text": text,
                                        "status": "completed",
                                        "source_ordinal": source,
                                    }),
                                });
                            }
                        }
                        _ => {
                            // `text` parts and any other part carrying text.
                            if let Some(text) = payload_str(item, &["text", "content"]) {
                                let source = next_source(&mut counters, "text");
                                parts.push(MirroredPart {
                                    part_type: PartType::Text,
                                    content: json!({
                                        "text": text,
                                        "status": "completed",
                                        "source_ordinal": source,
                                    }),
                                });
                            }
                        }
                    }
                }
            } else if let Some(text) = payload_str(raw, &["text"]) {
                parts.push(MirroredPart {
                    part_type: PartType::Text,
                    content: json!({
                        "text": text,
                        "status": "completed",
                        "source_ordinal": 0,
                    }),
                });
            }
        }
        MessageRole::System | MessageRole::Tool => return None,
    }

    let text = parts
        .iter()
        .filter(|part| part.part_type == PartType::Text)
        .filter_map(|part| part.content.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("");

    Some(MirroredMessage {
        opencode_message_id: opencode_message_id.to_owned(),
        role,
        status,
        model_provider,
        model_id,
        attempt: 1,
        content: json!({ "text": text }),
        parts,
    })
}

/// Normalize one mirrored tool content item:
/// `{type:"tool", id, name, state:{status, input, content}}`.
fn mirrored_tool_part(item: &Value) -> MirroredPart {
    let state = item.get("state");
    let state_status = state
        .and_then(|state| state.get("status"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let executed = item
        .get("executed")
        .and_then(Value::as_bool)
        .unwrap_or_default();
    let status = match state_status {
        "completed" | "success" | "succeeded" | "done" => tool_status::COMPLETED,
        "error" | "failed" => tool_status::FAILED,
        "running" | "pending" | "started" => tool_status::CALLED,
        _ if executed => tool_status::COMPLETED,
        _ => tool_status::CALLED,
    };

    let mut object = Map::new();
    if let Some(id) = payload_str(item, &["id", "toolCallID", "toolCallId"]) {
        object.insert("tool_call_id".to_owned(), json!(id));
    }
    if let Some(name) = payload_str(item, &["name", "tool"]) {
        object.insert("name".to_owned(), json!(name));
    }
    object.insert("status".to_owned(), json!(status));
    let input = state
        .and_then(|state| state.get("input"))
        .or_else(|| item.get("input"))
        .cloned();
    if let Some(input) = input.filter(|value| !value.is_null()) {
        object.insert("input".to_owned(), input);
    }
    let output = state
        .and_then(|state| state.get("content"))
        .or_else(|| item.get("output"))
        .or_else(|| item.get("result"))
        .cloned();
    if let Some(output) = output.filter(|value| !value.is_null()) {
        object.insert("output".to_owned(), output);
    }
    if status == tool_status::FAILED
        && let Some(error) = state
            .and_then(|state| state.get("error"))
            .and_then(Value::as_str)
    {
        object.insert("error".to_owned(), json!(error));
    }

    MirroredPart {
        part_type: PartType::Tool,
        content: Value::Object(object),
    }
}
