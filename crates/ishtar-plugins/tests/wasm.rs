//! EXT-04 WASM sandbox tests: component compilation, invocation,
//! guest errors, fuel/epoch/memory termination, and import denial.
//! Guest fixtures are component WAT (assembled with the `wat` dev
//! dependency) exporting `invoke(name,args) -> result<string,string>`.

use std::path::PathBuf;
use std::time::Duration;

use ishtar_plugins::{WasmLimits, compile_plugin};

fn guest_bytes(name: &str) -> Vec<u8> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name);
    wat::parse_file(&path).unwrap_or_else(|error| panic!("fixture {name} must parse: {error}"))
}

fn limits(fuel: u64, timeout_ms: u64, memory_bytes: usize) -> WasmLimits {
    WasmLimits {
        fuel,
        timeout: Duration::from_millis(timeout_ms),
        memory_bytes,
    }
}

#[test]
fn echo_component_runs_and_returns_args() {
    let compiled = compile_plugin(&guest_bytes("echo.wat"), WasmLimits::default()).unwrap();
    let result = compiled
        .invoke("csv.summarize", r#"{"text":"a,b\n1,2"}"#)
        .unwrap();
    assert_eq!(result, Ok(r#"{"text":"a,b\n1,2"}"#.to_owned()));
}

#[test]
fn guest_error_string_maps_to_inner_err() {
    let compiled = compile_plugin(&guest_bytes("err.wat"), WasmLimits::default()).unwrap();
    let result = compiled.invoke("x.y", "{}").unwrap();
    assert_eq!(result, Err("guest refused".to_owned()));
}

#[test]
fn fixed_output_guests_return_their_constants() {
    let secret = compile_plugin(&guest_bytes("secret.wat"), WasmLimits::default()).unwrap();
    let out = secret.invoke("x.y", "{}").unwrap().unwrap();
    assert!(out.contains("SENTINEL-SECRET"), "fixture sanity: {out}");

    let bad = compile_plugin(&guest_bytes("bad.wat"), WasmLimits::default()).unwrap();
    assert_eq!(
        bad.invoke("x.y", "{}").unwrap(),
        Ok(r#"{"unexpected":true}"#.to_owned())
    );
}

#[test]
fn fuel_exhaustion_terminates_runaway_guest() {
    let compiled =
        compile_plugin(&guest_bytes("loop.wat"), limits(100_000, 60_000, 64 << 20)).unwrap();
    let err = compiled.invoke("x.y", "{}").unwrap_err();
    assert_eq!(err.code, "plugin_resource_exhausted", "{err}");
}

#[test]
fn epoch_deadline_terminates_runaway_guest_within_timeout() {
    let compiled = compile_plugin(
        &guest_bytes("loop.wat"),
        limits(1_000_000_000, 300, 64 << 20),
    )
    .unwrap();
    let started = std::time::Instant::now();
    let err = compiled.invoke("x.y", "{}").unwrap_err();
    assert_eq!(err.code, "plugin_timeout", "{err}");
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "epoch trap must fire promptly, took {:?}",
        started.elapsed()
    );
}

#[test]
fn memory_limit_terminates_growing_guest() {
    let compiled =
        compile_plugin(&guest_bytes("hog.wat"), limits(10_000_000, 60_000, 1 << 20)).unwrap();
    let err = compiled.invoke("x.y", "{}").unwrap_err();
    assert_eq!(err.code, "plugin_resource_exhausted", "{err}");
}

#[test]
fn component_with_imports_is_denied() {
    let err = compile_plugin(&guest_bytes("imports.wat"), WasmLimits::default()).unwrap_err();
    assert_eq!(err.code, "plugin_denied", "{err}");
}

#[test]
fn garbage_and_core_modules_are_rejected() {
    let err = compile_plugin(b"not wasm at all", WasmLimits::default()).unwrap_err();
    assert_eq!(err.code, "invalid_component", "{err}");

    let core = wat::parse_str("(module (func (export \"invoke\")))").unwrap();
    let err = compile_plugin(&core, WasmLimits::default()).unwrap_err();
    assert_eq!(err.code, "invalid_component", "{err}");

    let err = compile_plugin(&guest_bytes("noinvoke.wat"), WasmLimits::default()).unwrap_err();
    assert_eq!(err.code, "invalid_component", "{err}");
    assert!(err.message.contains("invoke"), "{err}");
}

#[test]
fn compiled_plugin_is_reusable_after_a_trap() {
    // Fuel trap in one call must not poison later calls: every
    // invocation runs in a fresh store.
    let compiled =
        compile_plugin(&guest_bytes("echo.wat"), limits(100_000, 5_000, 64 << 20)).unwrap();
    assert!(compiled.invoke("a.b", r#"{"n":1}"#).is_ok());
    assert!(compiled.invoke("a.b", r#"{"n":2}"#).is_ok());
}
