//! In-process request metrics (EXT-06).
//!
//! These are deliberately dependency-free counters: the API's
//! `GET /api/v1/metrics` handler renders them together with the
//! database snapshot from the [`MetricsSource`](crate::ports::MetricsSource)
//! port. No labels carry user input — durations and outcomes only,
//! never prompts, payloads, or secrets.

use std::sync::Mutex;
use std::time::Duration;

/// Cumulative counters for one instrumented call path (memory recall,
/// OpenCode gateway requests). `sum_seconds` is the total latency of
/// every recorded call, failed or not.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RequestMetricsSnapshot {
    pub total: u64,
    pub failures: u64,
    pub sum_seconds: f64,
}

#[derive(Debug, Default)]
struct CounterState {
    total: u64,
    failures: u64,
    sum_seconds: f64,
}

/// Shared, lock-light counters behind a `Mutex` (recording is one
/// short critical section; snapshots clone three numbers).
#[derive(Debug, Default)]
pub struct CallMetrics {
    state: Mutex<CounterState>,
}

impl CallMetrics {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record(&self, duration: Duration, failed: bool) {
        let mut state = self.state.lock().expect("call metrics mutex poisoned");
        state.total += 1;
        if failed {
            state.failures += 1;
        }
        state.sum_seconds += duration.as_secs_f64();
    }

    pub fn snapshot(&self) -> RequestMetricsSnapshot {
        let state = self.state.lock().expect("call metrics mutex poisoned");
        RequestMetricsSnapshot {
            total: state.total,
            failures: state.failures,
            sum_seconds: state.sum_seconds,
        }
    }
}

/// Memory-recall counters (EXT-06): one record per `MemoryPort::recall`
/// attempt made by the chat memory-context service. Persistence of the
/// retrieval-provenance row is intentionally not counted — it is not
/// recall latency.
#[derive(Debug, Default)]
pub struct MemoryMetrics {
    inner: CallMetrics,
}

impl MemoryMetrics {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record one recall attempt. `failed` is true when recall itself
    /// returned an error (including `Unavailable`).
    pub fn record_recall(&self, duration: Duration, failed: bool) {
        self.inner.record(duration, failed);
    }

    pub fn snapshot(&self) -> RequestMetricsSnapshot {
        self.inner.snapshot()
    }
}
