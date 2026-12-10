//! OpenCode gateway request metrics (EXT-06).
//!
//! One record per `send_json` call (the single funnel for every
//! gateway HTTP request, including `send_empty`): total requests,
//! failures (transport error, non-2xx status, or unparsable body),
//! and summed latency. Paths, prompts, and response bodies are never
//! recorded.

use std::time::Duration;

use ishtar_core::metrics::{CallMetrics, RequestMetricsSnapshot};

/// Shared counters owned by [`OpenCodeGateway`](crate::OpenCodeGateway).
/// Cheap to clone/share via `Arc`; the API reads snapshots through
/// the `ModelGateway::opencode_metrics` port method.
#[derive(Debug, Default)]
pub struct OpenCodeMetrics {
    inner: CallMetrics,
}

impl OpenCodeMetrics {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_request(&self, duration: Duration, failed: bool) {
        self.inner.record(duration, failed);
    }

    pub fn snapshot(&self) -> RequestMetricsSnapshot {
        self.inner.snapshot()
    }
}
