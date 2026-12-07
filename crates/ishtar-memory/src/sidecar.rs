//! Supervised Mem_Gods sidecar process (MEM-01).
//!
//! Spawns the Python sidecar (`MEM_GODS_PYTHON` + `MEM_GODS_SIDECAR`),
//! performs the `health` handshake (protocol + schema version check), and
//! dispatches newline-delimited JSON-RPC 2.0 responses to callers by id from
//! a dedicated reader task; child stderr is forwarded to `tracing` at
//! `warn`.
//!
//! Failure model (per plan): startup/handshake failure after 3 attempts
//! leaves memory `Unavailable`, never fatal to the API. A child exit marks
//! the supervisor `Degraded`, rejects in-flight calls, and restarts in the
//! background with exponential backoff (1 s → 30 s, max 5 attempts) before
//! staying `Unavailable` until [`Sidecar::manual_retry`]. Calls time out
//! (`MEM_GODS_RECALL_TIMEOUT_MS` for recall, `MEM_GODS_TIMEOUT_MS` for
//! everything else) without harming supervisor health; timed-out writes are
//! the caller's to retry under the same idempotency key.

use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::sync::{Mutex, RwLock, oneshot};
use tokio::time::{Instant, sleep, timeout as tokio_timeout};
use tracing::warn;

use crate::error::MemoryError;
use crate::protocol::{
    CorrectParams, CorrectResponse, EXPECTED_SCHEMA_VERSION, EnsureDbParams, EnsureDbResponse,
    GetFactParams, GetFactResponse, GetSkillParams, GetSkillResponse, HealthParams, HealthReport,
    ListSkillsParams, ListSkillsResponse, OkResponse, PROTOCOL_VERSION, RecallParams,
    RecallResponse, RememberParams, RememberResponse, ReverseParams, SearchParams, SearchResponse,
};

/// Supervisor configuration. Production values come from [`SidecarConfig::from_env`]
/// (`MEM_GODS_*`); tests construct it directly with shortened deadlines.
#[derive(Clone, Debug)]
pub struct SidecarConfig {
    /// Python interpreter for the sidecar (`MEM_GODS_PYTHON`).
    pub python: String,
    /// Sidecar entrypoint script (`MEM_GODS_SIDECAR`).
    pub sidecar: PathBuf,
    /// Scope database root, passed to the child as `MEM_GODS_DB_ROOT`.
    pub db_root: PathBuf,
    /// Deadline for non-recall requests (`MEM_GODS_TIMEOUT_MS`).
    pub request_timeout: Duration,
    /// Deadline for `recall` (`MEM_GODS_RECALL_TIMEOUT_MS`); must be below
    /// `request_timeout`.
    pub recall_timeout: Duration,
    /// Deadline for each startup health handshake.
    pub handshake_timeout: Duration,
    /// Startup spawn+handshake attempts before reporting `Unavailable`.
    pub handshake_attempts: u32,
    /// Background restart attempts after a crash before `Unavailable`.
    pub max_restart_attempts: u32,
    /// First restart backoff delay; doubles up to `restart_backoff_max`.
    pub restart_backoff_base: Duration,
    /// Upper bound for restart backoff delays.
    pub restart_backoff_max: Duration,
    /// Grace period after the `shutdown` RPC before the child is killed.
    pub shutdown_grace: Duration,
}

impl Default for SidecarConfig {
    fn default() -> Self {
        Self {
            python: "python".to_owned(),
            sidecar: PathBuf::from("integrations/mem-gods/sidecar.py"),
            db_root: PathBuf::from("./.dev/memory"),
            request_timeout: Duration::from_millis(10_000),
            recall_timeout: Duration::from_millis(2_000),
            handshake_timeout: Duration::from_secs(10),
            handshake_attempts: 3,
            max_restart_attempts: 5,
            restart_backoff_base: Duration::from_secs(1),
            restart_backoff_max: Duration::from_secs(30),
            shutdown_grace: Duration::from_secs(2),
        }
    }
}

impl SidecarConfig {
    /// Read configuration from the `MEM_GODS_*` environment variables
    /// (architecture §6), applying the documented defaults. Invalid values
    /// fail fast naming the offending variable.
    pub fn from_env() -> Result<Self, ishtar_core::config::ConfigError> {
        use ishtar_core::config::ConfigError;
        let mut config = Self::default();
        if let Ok(value) = std::env::var("MEM_GODS_PYTHON") {
            config.python = non_empty("MEM_GODS_PYTHON", value)?;
        }
        if let Ok(value) = std::env::var("MEM_GODS_SIDECAR") {
            config.sidecar = PathBuf::from(non_empty("MEM_GODS_SIDECAR", value)?);
        }
        if let Ok(value) = std::env::var("MEM_GODS_DB_ROOT") {
            config.db_root = PathBuf::from(non_empty("MEM_GODS_DB_ROOT", value)?);
        }
        if let Ok(value) = std::env::var("MEM_GODS_TIMEOUT_MS") {
            config.request_timeout =
                Duration::from_millis(parse_ms("MEM_GODS_TIMEOUT_MS", &value)?);
        }
        if let Ok(value) = std::env::var("MEM_GODS_RECALL_TIMEOUT_MS") {
            config.recall_timeout =
                Duration::from_millis(parse_ms("MEM_GODS_RECALL_TIMEOUT_MS", &value)?);
        }
        if config.recall_timeout >= config.request_timeout {
            return Err(ConfigError::new(
                "MEM_GODS_RECALL_TIMEOUT_MS",
                format!(
                    "must be below MEM_GODS_TIMEOUT_MS ({} ms >= {} ms)",
                    config.recall_timeout.as_millis(),
                    config.request_timeout.as_millis(),
                ),
            ));
        }
        Ok(config)
    }
}

fn non_empty(field: &str, value: String) -> Result<String, ishtar_core::config::ConfigError> {
    if value.trim().is_empty() {
        Err(ishtar_core::config::ConfigError::new(
            field,
            "must not be empty",
        ))
    } else {
        Ok(value)
    }
}

fn parse_ms(field: &str, value: &str) -> Result<u64, ishtar_core::config::ConfigError> {
    let millis: u64 = value.trim().parse().map_err(|_| {
        ishtar_core::config::ConfigError::new(
            field,
            format!("{value:?} is not a valid millisecond count"),
        )
    })?;
    if millis == 0 {
        return Err(ishtar_core::config::ConfigError::new(
            field,
            "must be greater than zero",
        ));
    }
    Ok(millis)
}

/// Supervisor health states. `Degraded` means the last child exited and a
/// background restart is in flight; `Unavailable` means restart attempts
/// are exhausted (or startup never succeeded) and only
/// [`Sidecar::manual_retry`] revives the supervisor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SidecarStatus {
    /// A startup attempt is in progress.
    Starting,
    /// The child is running and the handshake passed.
    Healthy,
    /// The child exited; restart is being attempted in the background.
    Degraded(String),
    /// No child is running and none will be started automatically.
    Unavailable(String),
    /// Graceful shutdown is in progress.
    ShuttingDown,
    /// `shutdown()` completed; the supervisor will not restart.
    Stopped,
}

impl SidecarStatus {
    /// Whether the sidecar is running and accepting calls.
    pub fn is_healthy(&self) -> bool {
        matches!(self, SidecarStatus::Healthy)
    }
}

type CallResult = Result<Value, MemoryError>;
type PendingMap = Arc<Mutex<HashMap<u64, oneshot::Sender<CallResult>>>>;

struct Process {
    generation: u64,
    child: Child,
    stdin: Arc<Mutex<ChildStdin>>,
    pending: PendingMap,
}

struct State {
    status: SidecarStatus,
    process: Option<Process>,
}

struct Inner {
    config: SidecarConfig,
    state: RwLock<State>,
    next_id: AtomicU64,
    next_generation: AtomicU64,
    shutting_down: AtomicBool,
    restarting: AtomicBool,
    start_lock: Mutex<()>,
}

/// The supervised Mem_Gods sidecar. Cheap to clone (all state is behind
/// `Arc`); one instance per process is the intended deployment.
#[derive(Clone)]
pub struct Sidecar {
    inner: Arc<Inner>,
}

impl fmt::Debug for Sidecar {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Sidecar")
            .field("status", &self.try_status())
            .finish_non_exhaustive()
    }
}

impl Sidecar {
    /// Spawn the sidecar and run the health handshake. Never fatal: after
    /// `handshake_attempts` failures the returned supervisor reports
    /// [`SidecarStatus::Unavailable`] and calls return
    /// [`MemoryError::Unavailable`] until [`Sidecar::manual_retry`].
    pub async fn start(config: SidecarConfig) -> Self {
        let inner = Arc::new(Inner {
            config,
            state: RwLock::new(State {
                status: SidecarStatus::Starting,
                process: None,
            }),
            next_id: AtomicU64::new(1),
            next_generation: AtomicU64::new(1),
            shutting_down: AtomicBool::new(false),
            restarting: AtomicBool::new(false),
            start_lock: Mutex::new(()),
        });
        let sidecar = Self { inner };
        let mut last_error = "no startup attempt made".to_owned();
        for _attempt in 0..sidecar.inner.config.handshake_attempts.max(1) {
            match spawn_and_handshake(&sidecar.inner).await {
                Ok(process) => {
                    sidecar.install(process).await;
                    return sidecar;
                }
                Err(err) => last_error = err.to_string(),
            }
        }
        sidecar
            .set_status(SidecarStatus::Unavailable(last_error))
            .await;
        sidecar
    }

    /// Current supervisor status (no RPC).
    pub async fn status(&self) -> SidecarStatus {
        self.inner.state.read().await.status.clone()
    }

    fn try_status(&self) -> SidecarStatus {
        // Debug-only snapshot; never blocks formatting.
        match self.inner.state.try_read() {
            Ok(state) => state.status.clone(),
            Err(_) => SidecarStatus::Starting,
        }
    }

    async fn set_status(&self, status: SidecarStatus) {
        self.inner.state.write().await.status = status;
    }

    async fn install(&self, process: Process) {
        let mut state = self.inner.state.write().await;
        state.process = Some(process);
        state.status = SidecarStatus::Healthy;
    }

    /// Revive an `Unavailable` supervisor by re-running the startup
    /// attempts. A no-op success when already healthy; an error once
    /// `shutdown()` has run.
    pub async fn manual_retry(&self) -> Result<(), MemoryError> {
        if self.inner.shutting_down.load(Ordering::SeqCst) {
            return Err(MemoryError::Unavailable(
                "sidecar has been shut down".to_owned(),
            ));
        }
        if self.status().await.is_healthy() {
            return Ok(());
        }
        let _guard = self.inner.start_lock.lock().await;
        if self.inner.shutting_down.load(Ordering::SeqCst) {
            return Err(MemoryError::Unavailable(
                "sidecar has been shut down".to_owned(),
            ));
        }
        if self.status().await.is_healthy() {
            return Ok(());
        }
        self.set_status(SidecarStatus::Starting).await;
        let mut last_error = "no startup attempt made".to_owned();
        for _attempt in 0..self.inner.config.handshake_attempts.max(1) {
            match spawn_and_handshake(&self.inner).await {
                Ok(process) => {
                    self.install(process).await;
                    return Ok(());
                }
                Err(err) => last_error = err.to_string(),
            }
        }
        self.set_status(SidecarStatus::Unavailable(last_error.clone()))
            .await;
        Err(MemoryError::Unavailable(last_error))
    }

    /// Graceful shutdown: send the `shutdown` RPC, wait up to the grace
    /// period for the child to exit, then kill it. Idempotent; no restart
    /// is attempted afterwards.
    pub async fn shutdown(&self) {
        self.inner.shutting_down.store(true, Ordering::SeqCst);
        let process = {
            let mut state = self.inner.state.write().await;
            state.status = SidecarStatus::ShuttingDown;
            state.process.take()
        };
        let Some(mut process) = process else {
            self.set_status(SidecarStatus::Stopped).await;
            return;
        };
        let id = self.inner.next_id.fetch_add(1, Ordering::SeqCst);
        let request = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "shutdown",
            "params": {},
        });
        if let Ok(line) = serde_json::to_string(&request) {
            let mut stdin = process.stdin.lock().await;
            let _ = stdin.write_all(line.as_bytes()).await;
            let _ = stdin.write_all(b"\n").await;
            let _ = stdin.flush().await;
        }
        let grace = self.inner.config.shutdown_grace;
        match tokio_timeout(grace, process.child.wait()).await {
            Ok(_) => {}
            Err(_) => {
                let _ = process.child.kill().await;
                let _ = process.child.wait().await;
            }
        }
        drain_pending(&process.pending, || {
            MemoryError::Unavailable("sidecar shut down".to_owned())
        })
        .await;
        self.set_status(SidecarStatus::Stopped).await;
    }

    /// `health` RPC. Fails with [`MemoryError::Unavailable`] when no child
    /// is running; use [`Sidecar::status`] for a non-RPC snapshot.
    pub async fn health(&self, db_paths: &[PathBuf]) -> Result<HealthReport, MemoryError> {
        self.call_typed("health", &HealthParams::from_paths(db_paths), None)
            .await
    }

    /// `ensure_db` RPC: create/open one scope database (schema v1) under
    /// the request deadline. Idempotent; safe to race across callers.
    pub async fn ensure_db(
        &self,
        params: &EnsureDbParams,
    ) -> Result<EnsureDbResponse, MemoryError> {
        self.call_typed("ensure_db", params, None).await
    }

    /// `recall` RPC under the recall deadline (`MEM_GODS_RECALL_TIMEOUT_MS`).
    pub async fn recall(&self, params: &RecallParams) -> Result<RecallResponse, MemoryError> {
        self.call_typed("recall", params, Some(self.inner.config.recall_timeout))
            .await
    }

    /// `search` RPC under the request deadline.
    pub async fn search(&self, params: &SearchParams) -> Result<SearchResponse, MemoryError> {
        self.call_typed("search", params, None).await
    }

    /// `get_fact` RPC under the request deadline.
    pub async fn get_fact(&self, params: &GetFactParams) -> Result<GetFactResponse, MemoryError> {
        self.call_typed("get_fact", params, None).await
    }

    /// `list_skills` RPC under the request deadline.
    pub async fn list_skills(
        &self,
        params: &ListSkillsParams,
    ) -> Result<ListSkillsResponse, MemoryError> {
        self.call_typed("list_skills", params, None).await
    }

    /// `get_skill` RPC under the request deadline.
    pub async fn get_skill(
        &self,
        params: &GetSkillParams,
    ) -> Result<GetSkillResponse, MemoryError> {
        self.call_typed("get_skill", params, None).await
    }

    /// `remember` RPC under the request deadline. A timed-out write is not
    /// retried by the supervisor; retrying with the same idempotency key in
    /// `params` is safe.
    pub async fn remember(&self, params: &RememberParams) -> Result<RememberResponse, MemoryError> {
        self.call_typed("remember", params, None).await
    }

    /// `correct` RPC under the request deadline (see [`Sidecar::remember`]
    /// for retry semantics).
    pub async fn correct(&self, params: &CorrectParams) -> Result<CorrectResponse, MemoryError> {
        self.call_typed("correct", params, None).await
    }

    /// `reverse` RPC under the request deadline.
    pub async fn reverse(&self, params: &ReverseParams) -> Result<OkResponse, MemoryError> {
        self.call_typed("reverse", params, None).await
    }

    /// `archive` RPC under the request deadline.
    pub async fn archive(&self, params: &ReverseParams) -> Result<OkResponse, MemoryError> {
        self.call_typed("archive", params, None).await
    }

    /// Serialize params, run one RPC under `deadline` (default: the request
    /// timeout), and deserialize the result. Shape drift on either side is
    /// [`MemoryError::Protocol`], never a leaked serde error.
    async fn call_typed<P, R>(
        &self,
        method: &str,
        params: &P,
        deadline: Option<Duration>,
    ) -> Result<R, MemoryError>
    where
        P: Serialize + ?Sized,
        R: for<'de> Deserialize<'de>,
    {
        let deadline = deadline.unwrap_or(self.inner.config.request_timeout);
        self.wait_healthy(deadline).await?;
        let (stdin, pending, generation) = {
            let state = self.inner.state.read().await;
            match state.process.as_ref() {
                Some(process) => (
                    Arc::clone(&process.stdin),
                    Arc::clone(&process.pending),
                    process.generation,
                ),
                None => {
                    return Err(MemoryError::Unavailable(
                        "sidecar is not running".to_owned(),
                    ));
                }
            }
        };
        let params_value = serde_json::to_value(params).map_err(|err| {
            MemoryError::Protocol(format!("{method} request serialization failed: {err}"))
        })?;
        match request_on_process(
            &self.inner,
            &stdin,
            &pending,
            method,
            params_value,
            deadline,
        )
        .await
        {
            Ok(value) => serde_json::from_value(value)
                .map_err(|err| MemoryError::Protocol(format!("invalid {method} response: {err}"))),
            Err(err @ MemoryError::Unavailable(_)) => {
                // Write/channel failure: the child is presumed dead. Let the
                // shared exit path mark Degraded and start the restart;
                // the reader's own EOF handling will no-op as stale.
                self.note_process_dead(generation).await;
                Err(err)
            }
            Err(err) => Err(err),
        }
    }

    async fn note_process_dead(&self, generation: u64) {
        if self.inner.shutting_down.load(Ordering::SeqCst) {
            let mut state = self.inner.state.write().await;
            if state
                .process
                .as_ref()
                .is_none_or(|p| p.generation == generation)
            {
                state.status = SidecarStatus::Stopped;
            }
            return;
        }
        {
            let mut state = self.inner.state.write().await;
            let is_current = state
                .process
                .as_ref()
                .is_none_or(|p| p.generation == generation);
            if !is_current {
                return; // stale reader for a process already replaced
            }
            state.process = None;
            state.status = SidecarStatus::Degraded("sidecar process exited".to_owned());
        }
        self.spawn_restart_task();
    }

    fn spawn_restart_task(&self) {
        if self.inner.restarting.swap(true, Ordering::SeqCst) {
            return;
        }
        let inner = Arc::clone(&self.inner);
        tokio::spawn(async move {
            restart_loop(&inner).await;
            inner.restarting.store(false, Ordering::SeqCst);
        });
    }

    /// Wait (within `wait`) for a healthy child, e.g. while a background
    /// restart is in flight. `Unavailable` and `Stopped` fail fast.
    async fn wait_healthy(&self, wait: Duration) -> Result<(), MemoryError> {
        let deadline = Instant::now() + wait;
        loop {
            {
                let state = self.inner.state.read().await;
                match &state.status {
                    SidecarStatus::Healthy => return Ok(()),
                    SidecarStatus::Unavailable(message) => {
                        return Err(MemoryError::Unavailable(message.clone()));
                    }
                    SidecarStatus::ShuttingDown | SidecarStatus::Stopped => {
                        return Err(MemoryError::Unavailable("sidecar is shut down".to_owned()));
                    }
                    SidecarStatus::Starting | SidecarStatus::Degraded(_) => {}
                }
            }
            if Instant::now() >= deadline {
                return Err(MemoryError::Unavailable(
                    "sidecar is not running".to_owned(),
                ));
            }
            sleep(Duration::from_millis(10)).await;
        }
    }
}

#[async_trait::async_trait]
impl ishtar_core::Readiness for Sidecar {
    async fn check(&self) -> Result<(), String> {
        match self.status().await {
            SidecarStatus::Healthy => Ok(()),
            other => Err(format!("memory sidecar is {other:?}")),
        }
    }

    /// MEM-06: supervisor-level memory reporting (no RPC). The scope-aware
    /// probe lives on `MemGodsMemoryAdapter::memory_readiness`; this maps
    /// the bare supervisor state for composition roots that wire the
    /// sidecar directly.
    async fn memory_status(&self) -> Option<ishtar_core::MemoryReadiness> {
        use ishtar_core::MemoryReadiness;
        Some(match self.status().await {
            SidecarStatus::Healthy => MemoryReadiness::Healthy,
            SidecarStatus::Starting => MemoryReadiness::Degraded("sidecar is starting".to_owned()),
            SidecarStatus::Degraded(message) => MemoryReadiness::Degraded(message),
            SidecarStatus::Unavailable(message) => MemoryReadiness::Unavailable(message),
            SidecarStatus::ShuttingDown | SidecarStatus::Stopped => {
                MemoryReadiness::Unavailable("sidecar is shut down".to_owned())
            }
        })
    }
}

async fn drain_pending<F>(pending: &PendingMap, make_error: F)
where
    F: Fn() -> MemoryError,
{
    let senders: Vec<oneshot::Sender<CallResult>> = {
        let mut map = pending.lock().await;
        map.drain().map(|(_, sender)| sender).collect()
    };
    for sender in senders {
        let _ = sender.send(Err(make_error()));
    }
}

fn backoff_delay(config: &SidecarConfig, attempt: u32) -> Duration {
    let exponent = attempt.saturating_sub(1).min(16);
    let factor = 1u32 << exponent;
    config
        .restart_backoff_base
        .checked_mul(factor)
        .map_or(config.restart_backoff_max, |d| {
            d.min(config.restart_backoff_max)
        })
}

async fn restart_loop(inner: &Arc<Inner>) {
    let mut last_error = "no restart attempt made".to_owned();
    for attempt in 1..=inner.config.max_restart_attempts.max(1) {
        sleep(backoff_delay(&inner.config, attempt)).await;
        if inner.shutting_down.load(Ordering::SeqCst) {
            return;
        }
        let _guard = inner.start_lock.lock().await;
        if inner.shutting_down.load(Ordering::SeqCst) {
            return;
        }
        {
            let state = inner.state.read().await;
            if state.status.is_healthy() {
                return; // a manual retry already revived the supervisor
            }
        }
        match spawn_and_handshake(inner).await {
            Ok(process) => {
                let mut state = inner.state.write().await;
                state.process = Some(process);
                state.status = SidecarStatus::Healthy;
                return;
            }
            Err(err) => {
                last_error = err.to_string();
                inner.state.write().await.status = SidecarStatus::Degraded(last_error.clone());
            }
        }
    }
    if !inner.shutting_down.load(Ordering::SeqCst) {
        inner.state.write().await.status = SidecarStatus::Unavailable(last_error);
    }
}

/// Spawn one child, wire its reader/stderr tasks, and prove liveness with a
/// `health` handshake (protocol + schema version). On any failure the child
/// is killed and the error returned; the process is not installed yet, so
/// its reader's exit handling correctly treats it as stale.
async fn spawn_and_handshake(inner: &Arc<Inner>) -> Result<Process, MemoryError> {
    let generation = inner.next_generation.fetch_add(1, Ordering::SeqCst);
    let mut command = tokio::process::Command::new(&inner.config.python);
    command
        .arg(&inner.config.sidecar)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .env("MEM_GODS_DB_ROOT", &inner.config.db_root)
        .kill_on_drop(true);
    let mut child = command.spawn().map_err(|err| {
        MemoryError::Io(format!(
            "failed to spawn {:?} {:?}: {err}",
            inner.config.python, inner.config.sidecar
        ))
    })?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| MemoryError::Io("child stdin was not piped".to_owned()))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| MemoryError::Io("child stdout was not piped".to_owned()))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| MemoryError::Io("child stderr was not piped".to_owned()))?;

    let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
    let stdin = Arc::new(Mutex::new(stdin));

    spawn_stderr_task(stderr);
    spawn_reader_task(Arc::clone(inner), generation, Arc::clone(&pending), stdout);

    let handshake = async {
        let result = request_on_process(
            inner,
            &stdin,
            &pending,
            "health",
            serde_json::json!({ "db_paths": [] }),
            inner.config.handshake_timeout,
        )
        .await?;
        let report: HealthReport = serde_json::from_value(result)
            .map_err(|err| MemoryError::Protocol(format!("invalid health response: {err}")))?;
        if report.protocol_version != Some(PROTOCOL_VERSION) {
            return Err(MemoryError::Protocol(format!(
                "sidecar protocol version {:?} != {PROTOCOL_VERSION}",
                report.protocol_version
            )));
        }
        if report.schema_version != EXPECTED_SCHEMA_VERSION {
            return Err(MemoryError::Protocol(format!(
                "sidecar schema version {} != {EXPECTED_SCHEMA_VERSION}",
                report.schema_version
            )));
        }
        if !report.ok {
            return Err(MemoryError::Protocol(
                "sidecar health handshake reported not-ok".to_owned(),
            ));
        }
        Ok::<(), MemoryError>(())
    }
    .await;

    if let Err(err) = handshake {
        let _ = child.kill().await;
        let _ = child.wait().await;
        drain_pending(&pending, || {
            MemoryError::Unavailable("sidecar handshake failed".to_owned())
        })
        .await;
        return Err(err);
    }

    Ok(Process {
        generation,
        child,
        stdin,
        pending,
    })
}

fn spawn_stderr_task(stderr: tokio::process::ChildStderr) {
    tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            warn!(target: "ishtar_memory::sidecar", "{}", line);
        }
    });
}

fn spawn_reader_task(inner: Arc<Inner>, generation: u64, pending: PendingMap, stdout: ChildStdout) {
    tokio::spawn(async move {
        let mut lines = BufReader::new(stdout).lines();
        loop {
            match lines.next_line().await {
                Ok(Some(line)) => {
                    handle_response_line(&pending, &line).await;
                }
                Ok(None) => break,
                Err(err) => {
                    warn!(target: "ishtar_memory::sidecar", "stdout read failed: {err}");
                    break;
                }
            }
        }
        drain_pending(&pending, || {
            MemoryError::Unavailable("sidecar exited".to_owned())
        })
        .await;
        // Mirror Sidecar::note_process_dead on the shared inner state.
        if inner.shutting_down.load(Ordering::SeqCst) {
            let mut state = inner.state.write().await;
            if state
                .process
                .as_ref()
                .is_none_or(|p| p.generation == generation)
            {
                state.status = SidecarStatus::Stopped;
            }
        } else {
            let is_current = {
                let mut state = inner.state.write().await;
                let current = state
                    .process
                    .as_ref()
                    .is_none_or(|p| p.generation == generation);
                if current {
                    state.process = None;
                    state.status = SidecarStatus::Degraded("sidecar process exited".to_owned());
                }
                current
            };
            if is_current && !inner.restarting.swap(true, Ordering::SeqCst) {
                let restart_inner = Arc::clone(&inner);
                tokio::spawn(async move {
                    restart_loop(&restart_inner).await;
                    restart_inner.restarting.store(false, Ordering::SeqCst);
                });
            }
        }
    });
}

/// Parse one stdout line and dispatch it to the pending caller by id. A
/// malformed line has no trustworthy id, so every in-flight call fails with
/// [`MemoryError::Protocol`] (the child itself is left running; the next
/// well-formed response resumes normal dispatch).
async fn handle_response_line(pending: &PendingMap, line: &str) {
    let value: Value = match serde_json::from_str(line) {
        Ok(value) => value,
        Err(err) => {
            warn!(target: "ishtar_memory::sidecar", "malformed sidecar response: {err}");
            drain_pending(pending, || {
                MemoryError::Protocol(format!("malformed sidecar response: {err}"))
            })
            .await;
            return;
        }
    };
    let id = value.get("id").and_then(Value::as_u64);
    let Some(id) = id else {
        drain_pending(pending, || {
            MemoryError::Protocol("sidecar response missing id".to_owned())
        })
        .await;
        return;
    };
    let outcome: CallResult = if let Some(error) = value.get("error") {
        let code = error.get("code").and_then(Value::as_i64).unwrap_or(-32603);
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("sidecar error")
            .to_owned();
        Err(MemoryError::from_rpc(code, message))
    } else if let Some(result) = value.get("result") {
        Ok(result.clone())
    } else {
        Err(MemoryError::Protocol(
            "sidecar response has neither result nor error".to_owned(),
        ))
    };
    let sender = pending.lock().await.remove(&id);
    if let Some(sender) = sender {
        let _ = sender.send(outcome);
    }
}

/// Write one request to `stdin`, register its pending slot first, and await
/// the reader's dispatch under `deadline`.
async fn request_on_process(
    inner: &Arc<Inner>,
    stdin: &Arc<Mutex<ChildStdin>>,
    pending: &PendingMap,
    method: &str,
    params: Value,
    deadline: Duration,
) -> Result<Value, MemoryError> {
    let id = inner.next_id.fetch_add(1, Ordering::SeqCst);
    let (tx, rx) = oneshot::channel::<CallResult>();
    pending.lock().await.insert(id, tx);
    let request = serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    });
    let line = serde_json::to_string(&request)
        .map_err(|err| MemoryError::Protocol(format!("request serialization failed: {err}")))?;
    {
        let mut stdin = stdin.lock().await;
        let write_result = async {
            stdin.write_all(line.as_bytes()).await?;
            stdin.write_all(b"\n").await?;
            stdin.flush().await
        }
        .await;
        if let Err(err) = write_result {
            pending.lock().await.remove(&id);
            return Err(MemoryError::Unavailable(format!(
                "failed to write to sidecar: {err}"
            )));
        }
    }
    match tokio_timeout(deadline, rx).await {
        Ok(Ok(result)) => result,
        Ok(Err(_closed)) => Err(MemoryError::Unavailable(
            "sidecar response channel closed".to_owned(),
        )),
        Err(_elapsed) => {
            pending.lock().await.remove(&id);
            Err(MemoryError::Timeout {
                timeout_ms: deadline.as_millis() as u64,
            })
        }
    }
}
