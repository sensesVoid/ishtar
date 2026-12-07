//! `GET /api/v1/events` — durable event log replay plus live SSE delivery.
//!
//! The handler subscribes to the [`EventBus`] *before* reading history so an
//! event appended during the history read is not lost. It then replays every
//! event with `seq > after` and continues with live events, skipping any `seq`
//! already sent. A slow client that lags the broadcast channel ends the stream;
//! the client reconnects with `Last-Event-ID` and replays from the log.

use std::convert::Infallible;

use async_stream::stream;
use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::response::IntoResponse;
use axum::response::sse::{Event, KeepAlive, Sse};
use ishtar_core::ports::EventError;
use ishtar_protocol::EventEnvelope;
use serde::Deserialize;
use tokio::sync::broadcast::error::RecvError;

use crate::error::ApiError;
use crate::state::AppState;

/// Upper bound on events replayed from history in one pass. Live delivery is
/// unbounded; a client that needs more history reconnects with a higher `after`.
const HISTORY_LIMIT: usize = 1_000;

#[derive(Debug, Deserialize)]
pub struct EventsQuery {
    /// Explicit replay position; equivalent to `Last-Event-ID`.
    pub after: Option<i64>,
    /// `EventSource` cannot set headers, so the SSE route accepts `?token=`.
    pub token: Option<String>,
}

/// `GET /api/v1/events`
pub async fn stream(
    State(state): State<AppState>,
    Query(params): Query<EventsQuery>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, ApiError> {
    // `Last-Event-ID` wins when present; otherwise the explicit `after` query.
    let after = headers
        .get("last-event-id")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<i64>().ok())
        .or(params.after)
        .unwrap_or(0);

    // Subscribe before reading history so nothing published during the read is
    // missed.
    let mut live = state.bus().subscribe();

    let history = state
        .events()
        .after(after, HISTORY_LIMIT)
        .await
        .map_err(map_event_error)?;

    let heartbeat = state.sse_heartbeat();

    let stream = stream! {
        let mut last_sent = after;
        for event in history {
            last_sent = event.seq;
            yield Ok::<Event, Infallible>(to_sse(event));
        }
        loop {
            match live.recv().await {
                Ok(event) => {
                    if event.seq > last_sent {
                        last_sent = event.seq;
                        yield Ok::<Event, Infallible>(to_sse(event));
                    }
                }
                Err(RecvError::Lagged(skipped)) => {
                    // Slow client: end the stream. The client reconnects with
                    // `Last-Event-ID` and replays from the durable log.
                    tracing::warn!(
                        skipped,
                        last_sent,
                        "sse subscriber lagged; closing stream for replay"
                    );
                    break;
                }
                Err(RecvError::Closed) => break,
            }
        }
    };

    Ok(Sse::new(stream).keep_alive(KeepAlive::new().interval(heartbeat).text("heartbeat")))
}

/// Serialize an envelope into one SSE frame (`id`, `event`, `data`).
fn to_sse(event: EventEnvelope) -> Event {
    let data = serde_json::to_string(&event).expect("event envelope serializes");
    Event::default()
        .id(event.seq.to_string())
        .event(event.r#type)
        .data(data)
}

fn map_event_error(error: EventError) -> ApiError {
    match error {
        // Driver detail is logged by `ApiError::Internal`, never returned.
        EventError::Database(message) => ApiError::Internal(anyhow::anyhow!(message)),
    }
}
