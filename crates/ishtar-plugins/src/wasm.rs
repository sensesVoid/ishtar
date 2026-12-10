//! WASM component sandbox (EXT-04).
//!
//! Plugins are WebAssembly **components** exporting
//!
//! ```wit
//! package ishtar:plugin;
//! world plugin {
//!   export invoke: func(name: string, args: string)
//!     -> result<string, string>;
//! }
//! ```
//!
//! `invoke(tool_key, args_json)` returns `Ok(json_string)` or
//! `Err(error_string)`; both payloads are plain JSON text.
//!
//! The sandbox is deny-by-default:
//!
//! - The component [`wasmtime::component::Linker`] is **empty**:
//!   no WASI, no filesystem/network imports, no host functions at
//!   all. A component that declares imports fails instantiation
//!   (`plugin_denied`) and can never run.
//! - Every call runs in a fresh [`wasmtime::Store`] bounded by
//!   fuel (`consume_fuel`), an epoch deadline (incremented by a
//!   timer thread after the per-call timeout), and a
//!   [`wasmtime::StoreLimits`] resource limiter (memory, tables,
//!   instances) with grow-failures trapping.
//! - Calls are serialized per compiled plugin (one store at a
//!   time), so the shared engine epoch can never false-trip a
//!   concurrent call; in-flight calls finish even if the plugin
//!   is disabled meanwhile (the manager drops its cache entry,
//!   the running call keeps its `Arc`).
//! - Guest traps/panics are caught and mapped to bounded,
//!   secret-free [`PluginError`]s; output handling (scrubbing,
//!   capping, schema validation) lives in the lifecycle manager.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use wasmtime::component::{Component, Linker, Val};
use wasmtime::{Config, Engine, Store, StoreLimits, StoreLimitsBuilder};

use crate::{PluginError, bound};

/// Per-call resource bounds for plugin invocations.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WasmLimits {
    /// Deterministic instruction budget per call.
    pub fuel: u64,
    /// Wall-clock budget per call (epoch deadline).
    pub timeout: Duration,
    /// Linear-memory ceiling per instance, in bytes.
    pub memory_bytes: usize,
}

impl Default for WasmLimits {
    fn default() -> Self {
        Self {
            fuel: 10_000_000,
            timeout: Duration::from_secs(5),
            memory_bytes: 64 << 20,
        }
    }
}

/// Store data carrying the resource limiter.
struct StoreData {
    limits: StoreLimits,
}

impl StoreData {
    fn new(wasm_limits: &WasmLimits) -> Self {
        Self {
            limits: StoreLimitsBuilder::new()
                .memory_size(wasm_limits.memory_bytes)
                .instances(1)
                .memories(1)
                .tables(1)
                .table_elements(1024)
                .trap_on_grow_failure(true)
                .build(),
        }
    }
}

/// A compiled, import-checked plugin component ready to invoke
/// under its limits.
pub struct CompiledPlugin {
    engine: Engine,
    component: Component,
    limits: WasmLimits,
    /// Mirror of the engine epoch (advanced by per-call timer
    /// threads together with [`Engine::increment_epoch`]).
    epoch: Arc<AtomicU64>,
    /// Serializes invocations of this plugin (see module docs).
    invoke_lock: Mutex<()>,
}

impl std::fmt::Debug for CompiledPlugin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CompiledPlugin")
            .field("limits", &self.limits)
            .finish_non_exhaustive()
    }
}

fn engine_for_limits(limits: &WasmLimits) -> Result<Engine, PluginError> {
    let mut config = Config::new();
    config.consume_fuel(true);
    config.epoch_interruption(true);
    config.max_wasm_stack(512 * 1024);
    let _ = limits;
    Engine::new(&config).map_err(|error| {
        PluginError::new(
            "invalid_component",
            bound(&format!("failed to create wasm engine: {error}")),
        )
    })
}

fn invalid_component(message: impl Into<String>) -> PluginError {
    PluginError::new("invalid_component", bound(&message.into()))
}

/// Compile and import-check one plugin component.
///
/// Fails with `invalid_component` when the bytes are not a valid
/// component (or export no `invoke`), and with `plugin_denied`
/// when the component declares imports — EXT-04 grants no
/// filesystem/network/host capabilities, so any import is denied
/// by instantiating against an empty linker and requiring
/// success.
pub fn compile_plugin(
    bytes: &[u8],
    limits: WasmLimits,
) -> Result<Arc<CompiledPlugin>, PluginError> {
    if bytes.is_empty() {
        return Err(invalid_component("plugin.wasm is empty"));
    }
    let engine = engine_for_limits(&limits)?;
    let component = Component::new(&engine, bytes).map_err(|error| {
        invalid_component(format!(
            "plugin.wasm is not a valid WASM component: {error}"
        ))
    })?;

    // Probe instantiation against the empty linker: any declared
    // import (filesystem, network, host, ...) fails here.
    let mut store = Store::new(&engine, StoreData::new(&limits));
    store.limiter(|data| &mut data.limits);
    store
        .set_fuel(limits.fuel)
        .map_err(|error| invalid_component(format!("failed to configure probe store: {error}")))?;
    store.set_epoch_deadline(u64::MAX);
    let linker = Linker::new(&engine);
    let instance = linker
        .instantiate(&mut store, &component)
        .map_err(|error| {
            PluginError::new(
                "plugin_denied",
                bound(&format!(
                    "plugin component cannot run with an empty linker (imports are denied): {error}"
                )),
            )
        })?;
    if instance.get_func(&mut store, "invoke").is_none() {
        return Err(invalid_component(
            "plugin component does not export `invoke(name, args)`",
        ));
    }

    Ok(Arc::new(CompiledPlugin {
        engine,
        component,
        limits,
        epoch: Arc::new(AtomicU64::new(0)),
        invoke_lock: Mutex::new(()),
    }))
}

/// Classify a wasmtime trap/error into a stable plugin error
/// code. `message` is the error's `Debug` rendering (the causes
/// ride in the chain, not the top-level `Display`); `timed_out`
/// is the elapsed-time heuristic backstop (the call consumed the
/// whole per-call budget and then trapped). Messages never
/// contain guest arguments.
fn classify_trap(message: &str, timed_out: bool) -> PluginError {
    let lower = message.to_ascii_lowercase();
    if lower.contains("fuel") {
        PluginError::new(
            "plugin_resource_exhausted",
            "plugin exceeded its fuel budget",
        )
    } else if lower.contains("epoch") || lower.contains("deadline") || timed_out {
        PluginError::new("plugin_timeout", "plugin exceeded its time budget")
    } else if lower.contains("memory")
        || lower.contains("grow")
        || lower.contains("out of bounds")
        || lower.contains("allocation")
    {
        PluginError::new(
            "plugin_resource_exhausted",
            "plugin exceeded its memory limits",
        )
    } else {
        PluginError::new("plugin_error", bound(message))
    }
}

fn trap_error(
    error: &wasmtime::Error,
    started: std::time::Instant,
    timeout: Duration,
) -> PluginError {
    let timed_out = started.elapsed() >= timeout;
    classify_trap(&format!("{error:?}"), timed_out)
}

impl CompiledPlugin {
    pub fn limits(&self) -> WasmLimits {
        self.limits
    }

    /// Invoke one tool synchronously (blocking). Callers on async
    /// runtimes should wrap this in `spawn_blocking` (the plugin
    /// manager does). Returns the guest's `result` payload:
    /// `Ok(Ok(json))` on success, `Ok(Err(message))` when the
    /// guest reported an error, or a host-side [`PluginError`]
    /// for traps/limits.
    pub fn invoke(
        &self,
        tool_name: &str,
        args_json: &str,
    ) -> Result<Result<String, String>, PluginError> {
        let _guard = self
            .invoke_lock
            .lock()
            .map_err(|_| PluginError::new("plugin_error", "plugin invocation lock poisoned"))?;
        let tool_name = tool_name.to_owned();
        let args_json = args_json.to_owned();
        let limits = self.limits;
        let run = || -> Result<Result<String, String>, PluginError> {
            let started = std::time::Instant::now();
            let mut store = Store::new(&self.engine, StoreData::new(&limits));
            store.limiter(|data| &mut data.limits);
            store
                .set_fuel(limits.fuel)
                .map_err(|error| trap_error(&error, started, limits.timeout))?;
            let deadline = self.epoch.load(Ordering::SeqCst) + 1;
            store.set_epoch_deadline(deadline);
            // Timer thread: advancing the epoch past the deadline
            // traps the guest. The mirror counter stays in sync
            // so later calls compute fresh deadlines; a timer
            // firing after a fast successful call only advances
            // the epoch harmlessly.
            {
                let engine = self.engine.clone();
                let epoch = Arc::clone(&self.epoch);
                let timeout = self.limits.timeout;
                std::thread::spawn(move || {
                    std::thread::sleep(timeout);
                    epoch.fetch_add(1, Ordering::SeqCst);
                    engine.increment_epoch();
                });
            }
            let linker = Linker::new(&self.engine);
            let instance = linker
                .instantiate(&mut store, &self.component)
                .map_err(|error| trap_error(&error, started, limits.timeout))?;
            let func = instance.get_func(&mut store, "invoke").ok_or_else(|| {
                invalid_component("plugin component does not export `invoke(name, args)`")
            })?;
            let params = vec![Val::String(tool_name), Val::String(args_json)];
            let mut results = vec![Val::Result(Ok(None))];
            func.call(&mut store, &params, &mut results)
                .map_err(|error| trap_error(&error, started, limits.timeout))?;
            match results.into_iter().next() {
                Some(Val::Result(Ok(Some(payload)))) => match *payload {
                    Val::String(text) => Ok(Ok(text)),
                    _ => Err(PluginError::new(
                        "plugin_output_invalid",
                        "plugin returned a non-string success payload",
                    )),
                },
                Some(Val::Result(Err(Some(payload)))) => match *payload {
                    Val::String(text) => Ok(Err(text)),
                    _ => Err(PluginError::new(
                        "plugin_output_invalid",
                        "plugin returned a non-string error payload",
                    )),
                },
                _ => Err(PluginError::new(
                    "plugin_output_invalid",
                    "plugin returned an unrecognized result shape",
                )),
            }
        };
        // A guest (or host glue) panic must never unwind into the
        // caller: wasmtime traps are errors, and this is the
        // backstop for anything unexpected.
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(run)) {
            Ok(result) => result,
            Err(_) => Err(PluginError::new(
                "plugin_error",
                "plugin invocation panicked",
            )),
        }
    }
}
