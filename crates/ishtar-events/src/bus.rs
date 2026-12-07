//! In-process fan-out for live event delivery.
//!
//! The bus is a `tokio` broadcast channel: every subscriber receives every
//! event published after it subscribed. A slow subscriber that falls behind the
//! channel capacity yields [`tokio::sync::broadcast::error::RecvError::Lagged`];
//! the SSE handler treats that as a signal to end the stream so the client can
//! reconnect and replay from the durable log.

use tokio::sync::broadcast;

use ishtar_protocol::EventEnvelope;

/// Number of events buffered per subscriber before the slowest one lags.
const CAPACITY: usize = 1_024;

/// A cloneable handle to the process-wide event fan-out.
#[derive(Clone, Debug)]
pub struct EventBus {
    sender: broadcast::Sender<EventEnvelope>,
}

impl EventBus {
    /// Create a bus with no subscribers.
    pub fn new() -> Self {
        let (sender, _) = broadcast::channel(CAPACITY);
        Self { sender }
    }

    /// Subscribe a new receiver. Call this **before** reading history so no
    /// event published during the history read is missed.
    pub fn subscribe(&self) -> broadcast::Receiver<EventEnvelope> {
        self.sender.subscribe()
    }

    /// Broadcast an event to every current subscriber. With no subscribers the
    /// send is a no-op.
    pub fn publish(&self, event: &EventEnvelope) {
        // A send error only means there are no receivers; nothing to do.
        let _ = self.sender.send(event.clone());
    }
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new()
    }
}
