//! HTTP metrics registry, route normalization, middleware, and
//! Prometheus text rendering (EXT-06).
//!
//! Labels are bounded-cardinality: routes are the matched route
//! template (or a normalized raw path with ids replaced), status is
//! the numeric code plus its class, and the registry collapses to a
//! single `overflow` route once distinct series exceed
//! [`MAX_HTTP_SERIES`]. No label ever carries a raw id, query
//! string, token, prompt, or payload.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::extract::{MatchedPath, Request, State};
use axum::middleware::Next;
use axum::response::Response;
use ishtar_core::metrics::RequestMetricsSnapshot;
use ishtar_core::ports::DbMetrics;
use uuid::Uuid;

use crate::state::AppState;

/// Histogram bucket upper bounds (seconds) for HTTP durations.
pub const DURATION_BUCKETS: &[f64] = &[
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];

/// Hard cap on distinct HTTP series; beyond it new routes collapse
/// to `overflow` instead of growing cardinality without bound.
pub const MAX_HTTP_SERIES: usize = 1024;

/// Route label used for collapsed high-cardinality overflow.
const OVERFLOW_ROUTE: &str = "overflow";

/// Maximum route label length (characters).
const MAX_ROUTE_CHARS: usize = 256;

struct HttpSeries {
    count: u64,
    sum_seconds: f64,
    /// Non-cumulative observations per bucket in `DURATION_BUCKETS`.
    buckets: Vec<u64>,
}

impl Default for HttpSeries {
    fn default() -> Self {
        Self::new()
    }
}

impl HttpSeries {
    fn new() -> Self {
        Self {
            count: 0,
            sum_seconds: 0.0,
            buckets: vec![0; DURATION_BUCKETS.len()],
        }
    }

    fn record(&mut self, duration: Duration) {
        let secs = duration.as_secs_f64();
        self.count += 1;
        self.sum_seconds += secs;
        for (i, bound) in DURATION_BUCKETS.iter().enumerate() {
            if secs <= *bound {
                self.buckets[i] += 1;
                break;
            }
        }
    }
}

/// In-process HTTP request counters fed by [`metrics_middleware`].
#[derive(Default)]
pub struct MetricsRegistry {
    series: Mutex<BTreeMap<(String, String, String, String), HttpSeries>>,
}

impl MetricsRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record one completed request. `route` must already be a
    /// normalized template (see [`normalize_route`]); the registry
    /// additionally bounds cardinality and label length.
    pub fn record(&self, method: &str, route: &str, status: u16, duration: Duration) {
        let route = bound_route(route);
        let status_class = format!("{}xx", status / 100);
        let key = (
            route.to_owned(),
            status.to_string(),
            status_class,
            method.to_ascii_uppercase(),
        );
        let mut guard = self.series.lock().expect("http metrics mutex poisoned");
        // Reserve one slot for the overflow series itself.
        if !guard.contains_key(&key) && guard.len() >= MAX_HTTP_SERIES - 1 {
            let key = (OVERFLOW_ROUTE.to_owned(), key.1, key.2, key.3);
            guard.entry(key).or_default().record(duration);
            return;
        }
        guard.entry(key).or_default().record(duration);
    }

    /// Number of distinct HTTP series currently tracked.
    pub fn series_count(&self) -> usize {
        self.series
            .lock()
            .expect("http metrics mutex poisoned")
            .len()
    }

    /// Render the HTTP families in Prometheus text exposition format.
    pub fn render_http(&self) -> String {
        let mut out = String::new();
        out.push_str(
            "# HELP ishtar_http_requests_total Total HTTP requests by route and status.\n",
        );
        out.push_str("# TYPE ishtar_http_requests_total counter\n");
        out.push_str("# HELP ishtar_http_request_duration_seconds HTTP request duration by route and status.\n");
        out.push_str("# TYPE ishtar_http_request_duration_seconds histogram\n");
        let guard = self.series.lock().expect("http metrics mutex poisoned");
        for ((route, status, status_class, method), series) in guard.iter() {
            let labels = format!(
                "route=\"{}\",status=\"{}\",status_class=\"{}\",method=\"{}\"",
                escape_label(route),
                escape_label(status),
                escape_label(status_class),
                escape_label(method)
            );
            out.push_str(&format!(
                "ishtar_http_requests_total{{{labels}}} {}\n",
                series.count
            ));
            let mut cumulative = 0u64;
            for (i, bound) in DURATION_BUCKETS.iter().enumerate() {
                cumulative += series.buckets[i];
                out.push_str(&format!(
                    "ishtar_http_request_duration_seconds_bucket{{{labels},le=\"{}\"}} {}\n",
                    fmt_f64(*bound),
                    cumulative
                ));
            }
            out.push_str(&format!(
                "ishtar_http_request_duration_seconds_bucket{{{labels},le=\"+Inf\"}} {}\n",
                series.count
            ));
            out.push_str(&format!(
                "ishtar_http_request_duration_seconds_count{{{labels}}} {}\n",
                series.count
            ));
            out.push_str(&format!(
                "ishtar_http_request_duration_seconds_sum{{{labels}}} {}\n",
                fmt_f64(series.sum_seconds)
            ));
        }
        out
    }
}

fn bound_route(route: &str) -> String {
    let mut bounded: String = route.chars().take(MAX_ROUTE_CHARS).collect();
    if bounded.is_empty() {
        bounded.push_str(OVERFLOW_ROUTE);
    }
    bounded
}

/// Normalize a raw request path into a bounded-cardinality route
/// label: query dropped, UUID/numeric/overlong segments become
/// `{id}`. Matched Axum templates need no normalization but pass
/// through unchanged (they contain `{id}` placeholders already).
pub fn normalize_route(path: &str) -> String {
    let raw = path.split('?').next().unwrap_or_default();
    let mut segments: Vec<String> = Vec::new();
    for segment in raw.split('/') {
        if segment.is_empty() {
            continue;
        }
        if Uuid::parse_str(segment).is_ok()
            || segment.chars().all(|c| c.is_ascii_digit())
            || segment.chars().count() > 48
        {
            segments.push("{id}".to_owned());
        } else {
            segments.push(segment.to_owned());
        }
    }
    let joined = format!("/{}", segments.join("/"));
    joined.chars().take(MAX_ROUTE_CHARS).collect()
}

/// Escape a Prometheus label value.
pub fn escape_label(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            other => out.push(other),
        }
    }
    out
}

fn fmt_f64(value: f64) -> String {
    if value == value.trunc() && value.abs() < 1e15 {
        format!("{}", value as i64)
    } else {
        format!("{value}")
    }
}

/// Axum middleware: times every request and records
/// route/method/status into the registry held in [`AppState`].
/// Must wrap the auth layer so 401s are counted too.
pub async fn metrics_middleware(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    let method = request.method().as_str().to_owned();
    let fallback_route = normalize_route(request.uri().path());
    let matched = request
        .extensions()
        .get::<MatchedPath>()
        .map(|m| m.as_str().to_owned());
    let started = Instant::now();
    let response: Response = next.run(request).await;
    let route = matched.unwrap_or(fallback_route);
    let status = response.status().as_u16();
    state
        .http_metrics()
        .record(&method, &route, status, started.elapsed());
    response
}

/// Render one in-process call-counter family (memory recall /
/// OpenCode gateway): total, failures, duration count/sum.
fn render_call_metrics(out: &mut String, prefix: &str, help: &str, snap: &RequestMetricsSnapshot) {
    out.push_str(&format!("# HELP {prefix}_total {help}.\n"));
    out.push_str(&format!("# TYPE {prefix}_total counter\n"));
    out.push_str(&format!("{prefix}_total {}\n", snap.total));
    out.push_str(&format!(
        "# HELP {prefix}_failures_total {help} failures.\n"
    ));
    out.push_str(&format!("# TYPE {prefix}_failures_total counter\n"));
    out.push_str(&format!("{prefix}_failures_total {}\n", snap.failures));
    out.push_str(&format!(
        "# HELP {prefix}_duration_seconds {help} duration.\n"
    ));
    out.push_str(&format!("# TYPE {prefix}_duration_seconds summary\n"));
    out.push_str(&format!("{prefix}_duration_seconds_count {}\n", snap.total));
    out.push_str(&format!(
        "{prefix}_duration_seconds_sum {}\n",
        fmt_f64(snap.sum_seconds)
    ));
}

/// Append memory-recall series.
pub fn render_memory_metrics(out: &mut String, snap: &RequestMetricsSnapshot) {
    render_call_metrics(out, "ishtar_memory_recall", "Memory recall requests", snap);
    // Historical alias name for latency count/sum consumers.
    out.push_str("# HELP ishtar_memory_recall_latency_seconds Memory recall latency.\n");
    out.push_str("# TYPE ishtar_memory_recall_latency_seconds summary\n");
    out.push_str(&format!(
        "ishtar_memory_recall_latency_seconds_count {}\n",
        snap.total
    ));
    out.push_str(&format!(
        "ishtar_memory_recall_latency_seconds_sum {}\n",
        fmt_f64(snap.sum_seconds)
    ));
}

/// Append OpenCode gateway series.
pub fn render_opencode_metrics(out: &mut String, snap: &RequestMetricsSnapshot) {
    out.push_str("# HELP ishtar_opencode_requests_total OpenCode gateway requests.\n");
    out.push_str("# TYPE ishtar_opencode_requests_total counter\n");
    out.push_str(&format!("ishtar_opencode_requests_total {}\n", snap.total));
    out.push_str("# HELP ishtar_opencode_errors_total OpenCode gateway errors.\n");
    out.push_str("# TYPE ishtar_opencode_errors_total counter\n");
    out.push_str(&format!("ishtar_opencode_errors_total {}\n", snap.failures));
    out.push_str(
        "# HELP ishtar_opencode_request_duration_seconds OpenCode gateway request duration.\n",
    );
    out.push_str("# TYPE ishtar_opencode_request_duration_seconds summary\n");
    out.push_str(&format!(
        "ishtar_opencode_request_duration_seconds_count {}\n",
        snap.total
    ));
    out.push_str(&format!(
        "ishtar_opencode_request_duration_seconds_sum {}\n",
        fmt_f64(snap.sum_seconds)
    ));
}

/// Append the database snapshot series.
pub fn render_db_metrics(out: &mut String, db: &DbMetrics) {
    out.push_str("# HELP ishtar_tasks Tasks by status.\n# TYPE ishtar_tasks gauge\n");
    out.push_str("# HELP ishtar_tasks_total Tasks by status (counter alias).\n");
    out.push_str("# TYPE ishtar_tasks_total gauge\n");
    for (status, count) in &db.tasks {
        let labels = format!("status=\"{}\"", escape_label(status));
        out.push_str(&format!("ishtar_tasks{{{labels}}} {count}\n"));
        out.push_str(&format!("ishtar_tasks_total{{{labels}}} {count}\n"));
    }
    out.push_str("# HELP ishtar_scheduler_due Scheduled jobs due now.\n");
    out.push_str("# TYPE ishtar_scheduler_due gauge\n");
    out.push_str(&format!("ishtar_scheduler_due {}\n", db.scheduler_due));
    out.push_str("# HELP ishtar_scheduled_jobs_due Scheduled jobs due now (alias).\n");
    out.push_str("# TYPE ishtar_scheduled_jobs_due gauge\n");
    out.push_str(&format!("ishtar_scheduled_jobs_due {}\n", db.scheduler_due));
    out.push_str("# HELP ishtar_scheduler_claimed Job runs currently claimed (running).\n");
    out.push_str("# TYPE ishtar_scheduler_claimed gauge\n");
    out.push_str(&format!(
        "ishtar_scheduler_claimed {}\n",
        db.scheduler_claimed
    ));
    out.push_str("# HELP ishtar_scheduler_failed Job runs in failed status.\n");
    out.push_str("# TYPE ishtar_scheduler_failed gauge\n");
    out.push_str(&format!(
        "ishtar_scheduler_failed {}\n",
        db.scheduler_failed
    ));
    out.push_str("# HELP ishtar_job_runs Job runs by status.\n# TYPE ishtar_job_runs gauge\n");
    for (status, count) in &db.job_runs {
        out.push_str(&format!(
            "ishtar_job_runs{{status=\"{}\"}} {count}\n",
            escape_label(status)
        ));
    }
    out.push_str("# HELP ishtar_tool_calls_total Tool calls by key, status, and risk.\n");
    out.push_str("# TYPE ishtar_tool_calls_total counter\n");
    for (tool_key, status, risk, count) in &db.tool_calls {
        out.push_str(&format!(
            "ishtar_tool_calls_total{{tool_key=\"{}\",status=\"{}\",risk=\"{}\"}} {count}\n",
            escape_label(tool_key),
            escape_label(status),
            escape_label(risk)
        ));
    }
    out.push_str("# HELP ishtar_artifact_bytes Live artifact bytes.\n");
    out.push_str("# TYPE ishtar_artifact_bytes gauge\n");
    out.push_str(&format!("ishtar_artifact_bytes {}\n", db.artifact_bytes));
    out.push_str("# HELP ishtar_artifacts_bytes Live artifact bytes (alias).\n");
    out.push_str("# TYPE ishtar_artifacts_bytes gauge\n");
    out.push_str(&format!("ishtar_artifacts_bytes {}\n", db.artifact_bytes));
    out.push_str("# HELP ishtar_artifact_count Live artifacts.\n");
    out.push_str("# TYPE ishtar_artifact_count gauge\n");
    out.push_str(&format!("ishtar_artifact_count {}\n", db.artifact_count));
    out.push_str("# HELP ishtar_artifacts Live artifacts (alias).\n");
    out.push_str("# TYPE ishtar_artifacts gauge\n");
    out.push_str(&format!("ishtar_artifacts {}\n", db.artifact_count));
    if let Some(age) = db.worker_heartbeat_age_seconds {
        out.push_str(
            "# HELP ishtar_worker_heartbeat_age_seconds Age of the newest worker heartbeat.\n",
        );
        out.push_str("# TYPE ishtar_worker_heartbeat_age_seconds gauge\n");
        out.push_str(&format!(
            "ishtar_worker_heartbeat_age_seconds {}\n",
            fmt_f64(age)
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_route_replaces_ids_and_drops_query() {
        let id = Uuid::now_v7();
        assert_eq!(
            normalize_route(&format!("/api/v1/tasks/{id}?status=RUNNING")),
            "/api/v1/tasks/{id}"
        );
        assert_eq!(normalize_route("/api/v1/tasks/42"), "/api/v1/tasks/{id}");
        assert_eq!(normalize_route("/api/v1/projects"), "/api/v1/projects");
        assert_eq!(
            normalize_route("/api/v1/tasks/{id}/executions"),
            "/api/v1/tasks/{id}/executions"
        );
        assert_eq!(normalize_route("/"), "/");
        assert!(
            normalize_route(&format!("/{}", "x".repeat(300)))
                .chars()
                .count()
                <= 256
        );
    }

    #[test]
    fn registry_renders_histogram_buckets_cumulatively() {
        let registry = MetricsRegistry::new();
        registry.record("GET", "/api/v1/projects", 200, Duration::from_millis(3));
        registry.record("GET", "/api/v1/projects", 200, Duration::from_millis(700));
        registry.record("POST", "/api/v1/projects", 201, Duration::from_secs(20));
        let text = registry.render_http();
        assert!(text.contains("ishtar_http_requests_total{route=\"/api/v1/projects\",status=\"200\",status_class=\"2xx\",method=\"GET\"} 2"), "{text}");
        assert!(text.contains("le=\"0.005\"} 1"), "{text}");
        assert!(text.contains("le=\"+Inf\"} 2"), "{text}");
        assert!(text.contains("ishtar_http_request_duration_seconds_count{route=\"/api/v1/projects\",status=\"200\""), "{text}");
    }

    #[test]
    fn registry_bounds_cardinality_with_overflow() {
        let registry = MetricsRegistry::new();
        for i in 0..(MAX_HTTP_SERIES + 50) {
            registry.record(
                "GET",
                &format!("/api/v1/r{i}"),
                200,
                Duration::from_millis(1),
            );
        }
        assert!(registry.series_count() <= MAX_HTTP_SERIES);
        let text = registry.render_http();
        assert!(text.contains("route=\"overflow\""), "{text}");
    }

    #[test]
    fn db_render_escapes_labels_and_omits_missing_heartbeat() {
        let db = DbMetrics {
            tasks: vec![("RUN\"NING".to_owned(), 1)],
            ..DbMetrics::default()
        };
        let mut out = String::new();
        render_db_metrics(&mut out, &db);
        assert!(out.contains("status=\"RUN\\\"NING\""), "{out}");
        assert!(
            !out.contains("ishtar_worker_heartbeat_age_seconds "),
            "{out}"
        );
    }
}
