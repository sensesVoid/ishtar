//! Registry contract tests (AGT-02): duplicate keys, schema
//! validation before execution, timeout, output cap/validation.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use ishtar_core::ports::{Risk, ToolContext, ToolDescriptor, ToolError, ToolExecutor, ToolOutput};
use ishtar_tools::{MAX_TOOL_OUTPUT_BYTES, RegistryError, ToolRegistry};
use serde_json::{Value, json};
use uuid::Uuid;

struct FakeTool {
    descriptor: ToolDescriptor,
    calls: Arc<AtomicUsize>,
    output: Value,
    delay_ms: u64,
}

#[async_trait]
impl ToolExecutor for FakeTool {
    fn descriptor(&self) -> &ToolDescriptor {
        &self.descriptor
    }

    async fn execute(&self, _ctx: ToolContext, _args: Value) -> Result<ToolOutput, ToolError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(self.delay_ms)).await;
        }
        Ok(ToolOutput::new(self.output.clone()))
    }
}

fn descriptor(key: &str) -> ToolDescriptor {
    ToolDescriptor {
        key: key.to_owned(),
        name: "Fake".to_owned(),
        description: "Fake tool".to_owned(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "name": {"type": "string", "minLength": 1},
                "count": {"type": "integer", "minimum": 0}
            },
            "required": ["name"],
            "additionalProperties": false
        }),
        output_schema: json!({
            "type": "object",
            "properties": {
                "echo": {"type": "string"},
                "text": {"type": "string"}
            },
            "required": ["echo"],
            "additionalProperties": false
        }),
        risk: Risk::Low,
        timeout: Duration::from_secs(30),
    }
}

fn fake_tool(key: &str, output: Value) -> (Arc<FakeTool>, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let tool = Arc::new(FakeTool {
        descriptor: descriptor(key),
        calls: calls.clone(),
        output,
        delay_ms: 0,
    });
    (tool, calls)
}

fn registry_with(tool: Arc<FakeTool>) -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    registry.register(tool).unwrap();
    registry
}

#[test]
fn register_rejects_duplicate_keys() {
    let (tool, _) = fake_tool("fake.echo", json!({"echo": "x"}));
    let mut registry = registry_with(tool);
    let (again, _) = fake_tool("fake.echo", json!({"echo": "y"}));
    let error = registry.register(again).unwrap_err();
    assert!(
        matches!(error, RegistryError::DuplicateKey(ref key) if key == "fake.echo"),
        "{error:?}"
    );
    assert_eq!(registry.list().len(), 1);
}

#[test]
fn register_rejects_invalid_json_schemas() {
    let mut bad = descriptor("fake.bad");
    bad.input_schema = json!({"type": "not-a-real-type"});
    let calls = Arc::new(AtomicUsize::new(0));
    let tool: Arc<dyn ToolExecutor> = Arc::new(FakeTool {
        descriptor: bad,
        calls,
        output: json!({"echo": "x"}),
        delay_ms: 0,
    });
    let mut registry = ToolRegistry::new();
    let error = registry.register(tool).unwrap_err();
    assert!(
        matches!(error, RegistryError::InvalidSchema { .. }),
        "{error:?}"
    );

    let mut bad_out = descriptor("fake.bad_out");
    bad_out.output_schema = json!({"type": 42});
    let tool2: Arc<dyn ToolExecutor> = Arc::new(FakeTool {
        descriptor: bad_out,
        calls: Arc::new(AtomicUsize::new(0)),
        output: json!({"echo": "x"}),
        delay_ms: 0,
    });
    assert!(matches!(
        registry.register(tool2).unwrap_err(),
        RegistryError::InvalidSchema { .. }
    ));
    assert!(registry.list().is_empty());
}

#[tokio::test]
async fn execute_rejects_missing_extra_and_wrong_type_args_before_running() {
    let (tool, calls) = fake_tool("fake.echo", json!({"echo": "x"}));
    let registry = registry_with(tool);
    let ctx = ToolContext::new(Uuid::now_v7());

    for args in [
        json!({}),                           // missing required
        json!({"name": "a", "surprise": 1}), // extra property
        json!({"name": 3}),                  // wrong type
        json!({"name": ""}),                 // minLength
        json!({"name": "a", "count": -1}),   // minimum
        Value::Null,                         // not an object
        Value::Array(vec![json!(1)]),        // not an object
        Value::String("nope".to_owned()),    // not an object
    ] {
        let error = registry
            .execute("fake.echo", ctx.clone(), args.clone())
            .await
            .unwrap_err();
        assert_eq!(error.code(), "invalid_args", "args={args}");
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0, "tool must not run");
}

#[tokio::test]
async fn execute_unknown_tool_is_tool_not_found() {
    let registry = ToolRegistry::new();
    let error = registry
        .execute("nope.nope", ToolContext::default(), json!({}))
        .await
        .unwrap_err();
    assert_eq!(error.code(), "tool_not_found");
}

#[tokio::test]
async fn execute_validates_output_schema_and_returns_error_not_panic() {
    // Output lacks the required "echo" field.
    let (tool, _) = fake_tool("fake.echo", json!({"text": "no echo here"}));
    let registry = registry_with(tool);
    let error = registry
        .execute("fake.echo", ToolContext::default(), json!({"name": "a"}))
        .await
        .unwrap_err();
    assert_eq!(error.code(), "invalid_output");
}

#[tokio::test]
async fn execute_caps_oversized_output_and_marks_truncated() {
    let huge = "x".repeat(MAX_TOOL_OUTPUT_BYTES + 4096);
    let (tool, _) = fake_tool("fake.echo", json!({"echo": huge}));
    let registry = registry_with(tool);
    let output = registry
        .execute("fake.echo", ToolContext::default(), json!({"name": "a"}))
        .await
        .unwrap();
    assert!(output.truncated, "oversized output must be marked");
    let serialized = serde_json::to_vec(&output.value).unwrap();
    assert!(
        serialized.len() <= MAX_TOOL_OUTPUT_BYTES,
        "capped output is {} bytes",
        serialized.len()
    );
    assert!(output.value["echo"].as_str().unwrap().len() > 1024);
}

#[tokio::test]
async fn execute_enforces_descriptor_timeout() {
    let calls = Arc::new(AtomicUsize::new(0));
    let mut desc = descriptor("fake.slow");
    desc.timeout = Duration::from_millis(10);
    let tool: Arc<dyn ToolExecutor> = Arc::new(FakeTool {
        descriptor: desc,
        calls: calls.clone(),
        output: json!({"echo": "late"}),
        delay_ms: 5_000,
    });
    let mut registry = ToolRegistry::new();
    registry.register(tool).unwrap();
    let error = registry
        .execute("fake.slow", ToolContext::default(), json!({"name": "a"}))
        .await
        .unwrap_err();
    assert_eq!(error.code(), "tool_timeout");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn list_and_find_return_descriptors_in_key_order() {
    let (b, _) = fake_tool("fake.b", json!({"echo": "b"}));
    let (a, _) = fake_tool("fake.a", json!({"echo": "a"}));
    let mut registry = ToolRegistry::new();
    registry.register(b).unwrap();
    registry.register(a).unwrap();
    let keys: Vec<&str> = registry.list().iter().map(|d| d.key.as_str()).collect();
    assert_eq!(keys, vec!["fake.a", "fake.b"]);
    assert_eq!(
        registry.find("fake.b").map(|d| d.name.as_str()),
        Some("Fake")
    );
    assert!(registry.find("fake.missing").is_none());
}
