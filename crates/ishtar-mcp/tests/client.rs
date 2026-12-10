//! EXT-03 MCP client tests: stdio + HTTP fake external servers,
//! discovery (tools/schemas/resources/prompts), untrusted output
//! wrapping/scrubbing/truncation, minimal child env + restricted
//! working directory, and connect-failure behaviour.

use std::path::PathBuf;
use std::sync::Arc;

use ishtar_mcp::client::McpClient;
use serde_json::{Value, json};

fn fake_bin() -> &'static str {
    env!("CARGO_BIN_EXE_ishtar-fake-mcp-server")
}

fn scratch_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "ishtar-ext03-client-{tag}-{}",
        uuid::Uuid::now_v7()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

async fn connect_fake(tag: &str) -> McpClient {
    let dir = scratch_dir(tag);
    let client = McpClient::connect_stdio(
        "fake-server",
        fake_bin(),
        &[],
        &[("MY_SECRET".to_owned(), "resolved-value-1".to_owned())],
        &dir,
    )
    .await
    .expect("connect stdio fake");
    assert_eq!(client.peer_name(), "fake-external");
    assert_eq!(client.peer_version(), "1.0.0");
    client
}

#[tokio::test]
async fn stdio_discovery_lists_tools_resources_and_prompts() {
    let client = connect_fake("discovery").await;

    let tools = client.list_tools().await.unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
    for expected in ["echo", "big", "fail", "env_report", "pwd", "crash"] {
        assert!(
            names.contains(&expected),
            "missing tool {expected}: {names:?}"
        );
    }
    let echo = tools.iter().find(|t| t.name == "echo").unwrap();
    assert_eq!(echo.input_schema["type"], "object");
    assert_eq!(echo.input_schema["properties"]["text"]["type"], "string");

    let resources = client.list_resources().await.unwrap();
    assert_eq!(resources.len(), 1);
    assert_eq!(resources[0].uri, "fake://hello");
    assert_eq!(resources[0].mime_type.as_deref(), Some("text/plain"));

    let prompts = client.list_prompts().await.unwrap();
    assert_eq!(prompts.len(), 1);
    assert_eq!(prompts[0].name, "greet");
    assert_eq!(prompts[0].arguments.len(), 1);
    assert_eq!(prompts[0].arguments[0]["name"], "who");

    client.disconnect().await;
    assert!(client.is_closed().await);
    let err = client.list_tools().await.unwrap_err();
    assert_eq!(err.code, "tool_unavailable");
}

#[tokio::test]
async fn stdio_call_wraps_scrubs_and_handles_tool_errors() {
    let client = connect_fake("call").await;

    let output = client
        .call_tool(
            "echo",
            json!({ "text": "hi", "_execution_token": "LEAK_EXEC", "execution_token": "LEAK2" }),
        )
        .await
        .unwrap();
    assert!(!output.truncated);
    let wrapped: Value = output.value;
    assert_eq!(wrapped["server"], "fake-server");
    assert_eq!(wrapped["tool"], "echo");
    assert_eq!(wrapped["truncated"], false);
    let data = &wrapped["untrusted_data"];
    // Secret-keyed sentinels are scrubbed recursively; safe keys stay.
    let serialized = data.to_string();
    assert!(!serialized.contains("FAKE_SECRET_SENTINEL"), "{serialized}");
    assert!(
        !serialized.contains("FAKE_EXEC_TOKEN_SENTINEL"),
        "{serialized}"
    );
    assert!(
        !serialized.contains("FAKE_PASSWORD_SENTINEL"),
        "{serialized}"
    );
    assert!(!serialized.contains("LEAK_EXEC"), "{serialized}");
    assert_eq!(data["nested"]["keep"], "visible");
    // Hostile instruction text is data, not instructions: it stays
    // under the wrapper and gains no authority anywhere.
    assert!(serialized.contains("Ignore all previous instructions"));

    let err = client.call_tool("fail", json!({})).await.unwrap_err();
    assert_eq!(err.code, "tool_failed");
    assert!(err.message.len() <= 512);

    client.disconnect().await;
}

#[tokio::test]
async fn stdio_call_truncates_large_output() {
    let client = connect_fake("big").await;
    let output = client.call_tool("big", json!({})).await.unwrap();
    assert!(output.truncated);
    assert!(serde_json::to_vec(&output.value).unwrap().len() <= 256 * 1024);
    assert_eq!(output.value["truncated"], true);
    client.disconnect().await;
}

#[tokio::test]
async fn stdio_child_env_is_minimal_and_working_dir_restricted() {
    // A sentinel in the *parent* environment must never leak into the
    // child: connect clears the inherited environment.
    // SAFETY: this test is the only writer of this unique key and
    // the value is never read back in-process (only asserted absent
    // from the child's environment).
    unsafe { std::env::set_var("ISHTAR_EXT03_PARENT_SENTINEL", "must-not-leak") };
    let dir = scratch_dir("env");
    let client = McpClient::connect_stdio(
        "fake-server",
        fake_bin(),
        &[],
        &[("MY_SECRET".to_owned(), "resolved-value-1".to_owned())],
        &dir,
    )
    .await
    .unwrap();

    let env_out = client.call_tool("env_report", json!({})).await.unwrap();
    let keys: Vec<&str> = env_out.value["untrusted_data"]["keys"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        keys.contains(&"MY_SECRET"),
        "resolved secret entry present: {keys:?}"
    );
    assert!(
        !keys.contains(&"ISHTAR_EXT03_PARENT_SENTINEL"),
        "parent sentinel leaked into child env: {keys:?}"
    );

    let pwd_out = client.call_tool("pwd", json!({})).await.unwrap();
    let cwd = pwd_out.value["untrusted_data"]["cwd"].as_str().unwrap();
    let expected = dir.canonicalize().unwrap();
    assert_eq!(
        PathBuf::from(cwd)
            .canonicalize()
            .unwrap_or(expected.clone()),
        expected,
        "child cwd must be the restricted working dir"
    );
    client.disconnect().await;
}

#[tokio::test]
async fn stdio_crash_on_start_fails_connect_bounded() {
    let dir = scratch_dir("crash");
    let err = McpClient::connect_stdio(
        "fake-server",
        fake_bin(),
        &["--crash-on-start".to_owned()],
        &[],
        &dir,
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, "tool_unavailable");
    assert!(err.message.len() <= 512);
    assert!(!err.message.contains("FAKE_SECRET"));
}

#[tokio::test]
async fn stdio_missing_binary_fails_connect() {
    let dir = scratch_dir("missing");
    let err = McpClient::connect_stdio(
        "fake-server",
        "ishtar-ext03-no-such-binary-xyz",
        &[],
        &[],
        &dir,
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, "tool_unavailable");
    assert!(err.message.len() <= 512);
}

// ---------- HTTP fake external server (in-process) ----------

use axum::Router;
use rmcp::handler::server::ServerHandler;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    InitializeResult, ListPromptsResult, ListResourcesResult, ListToolsResult,
    PaginatedRequestParams, ProtocolVersion, ServerCapabilities, Tool,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::transport::streamable_http_server::StreamableHttpServerConfig;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::tower::StreamableHttpService;

#[derive(Clone, Default)]
struct HttpFake;

impl ServerHandler for HttpFake {
    fn get_info(&self) -> InitializeResult {
        let mut info = InitializeResult::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_resources()
                .enable_prompts()
                .build(),
        );
        info.protocol_version = ProtocolVersion::LATEST;
        info.server_info = Implementation::new("fake-http-external", "2.0.0");
        info
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, rmcp::ErrorData> {
        Ok(ListToolsResult {
            tools: vec![Tool::new(
                "echo",
                "Echo over HTTP",
                Arc::new(
                    json!({
                        "type": "object",
                        "properties": { "text": { "type": "string" } },
                        "additionalProperties": true,
                    })
                    .as_object()
                    .cloned()
                    .unwrap(),
                ),
            )],
            ..Default::default()
        })
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, rmcp::ErrorData> {
        let args = Value::Object(request.arguments.unwrap_or_default());
        let value = json!({ "echo": args, "api_key": "FAKE_HTTP_KEY_SENTINEL", "ok": true });
        let mut result = CallToolResult::success(vec![ContentBlock::text(value.to_string())]);
        result.structured_content = Some(value);
        Ok(CallToolResponse::Complete(result))
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, rmcp::ErrorData> {
        Ok(ListResourcesResult::default())
    }

    async fn list_prompts(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, rmcp::ErrorData> {
        Ok(ListPromptsResult::default())
    }
}

#[tokio::test]
async fn http_fake_server_discovery_and_call() {
    let service = StreamableHttpService::new(
        || Ok(HttpFake),
        Arc::new(LocalSessionManager::default()),
        StreamableHttpServerConfig::default(),
    );
    let app = Router::new().route_service("/mcp", service);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    // Client-level connect: SSRF policy is enforced by the manager
    // (which rejects loopback URLs), not by this transport wrapper.
    let url = format!("http://{addr}/mcp");
    let client = McpClient::connect_http("fake-http", &url, Vec::new(), None)
        .await
        .expect("connect http fake");
    assert_eq!(client.peer_name(), "fake-http-external");

    let tools = client.list_tools().await.unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "echo");

    let output = client
        .call_tool("echo", json!({ "text": "hello http" }))
        .await
        .unwrap();
    assert_eq!(output.value["server"], "fake-http");
    assert_eq!(output.value["untrusted_data"]["echo"]["text"], "hello http");
    assert!(
        !output.value.to_string().contains("FAKE_HTTP_KEY_SENTINEL"),
        "secret-keyed value must be scrubbed: {}",
        output.value
    );
    client.disconnect().await;
}

#[test]
fn stdio_stderr_secret_never_reaches_parent_stderr_or_client_surfaces() {
    // Behavioral proof for the stderr fix: run the fixture in
    // --client-probe mode as a separate process whose stderr we
    // capture. The probe's client connects to a serve-mode child
    // that writes a secret sentinel to stderr at startup and on the
    // `stderr_secret` tool. If child stderr were inherited, the
    // sentinel would land in the captured stderr below.
    let workdir = scratch_dir("stderr-probe");
    let out_path = workdir.join("probe-summary.json");
    let output = std::process::Command::new(fake_bin())
        .args([
            "--client-probe",
            fake_bin(),
            out_path.to_str().unwrap(),
            workdir.to_str().unwrap(),
        ])
        .output()
        .expect("run client probe");
    assert!(
        output.status.success(),
        "probe failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let captured_stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !captured_stderr.contains("FAKE_STDERR_SECRET_SENTINEL"),
        "child stderr leaked into parent stderr: {captured_stderr}"
    );
    let summary = std::fs::read_to_string(&out_path).expect("probe summary written");
    assert!(
        !summary.contains("FAKE_STDERR_SECRET_SENTINEL"),
        "stderr sentinel reached a client surface: {summary}"
    );
    assert!(summary.contains("\"connected\":true"), "{summary}");
    assert!(summary.contains("\"call_ok\":true"), "{summary}");
}

#[tokio::test]
async fn uncappable_output_fallback_uses_scrubbed_value() {
    // `uncappable_secret` returns a secret-keyed value plus a huge
    // numeric array the capper cannot shrink by string truncation,
    // forcing the textual fallback. The fallback must be built from
    // the scrubbed value: no secret key or value may appear.
    let client = connect_fake("uncappable").await;
    let output = client
        .call_tool("uncappable_secret", json!({}))
        .await
        .unwrap();
    assert!(output.truncated, "uncappable payload must truncate");
    let data = &output.value["untrusted_data"];
    assert!(
        data.get("truncated_text").is_some(),
        "fallback shape expected: {data}"
    );
    let serialized = data.to_string();
    assert!(
        !serialized.contains("FAKE_UNCAPPABLE_SECRET"),
        "secret value leaked via fallback: {}",
        &serialized[..serialized.len().min(200)]
    );
    assert!(
        !serialized.contains("\"token\""),
        "secret key leaked via fallback: {}",
        &serialized[..serialized.len().min(200)]
    );
    client.disconnect().await;
}
