use core_test_support::mount_call_then_message;
use core_test_support::test_chaos::TestChaosBuilder;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::LazyLock;
use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;
use tempfile::TempDir;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use chaos_kern::ChaosAuth;
use chaos_kern::Process;
use chaos_kern::config::types::McpServerConfig;
use chaos_kern::config::types::McpServerTransportConfig;
use chaos_kern::models_manager::manager::RefreshStrategy;
use chaos_kern::test_support::EnvVarGuard;

use chaos_ipc::config_types::ReasoningSummary;
use chaos_ipc::openai_models::ConfigShellToolType;
use chaos_ipc::openai_models::InputModality;
use chaos_ipc::openai_models::ModelInfo;
use chaos_ipc::openai_models::ModelVisibility;
use chaos_ipc::openai_models::ModelsResponse;
use chaos_ipc::openai_models::ReasoningEffortPreset;
use chaos_ipc::openai_models::TruncationPolicyConfig;
use chaos_ipc::protocol::ApprovalPolicy;
use chaos_ipc::protocol::EventMsg;
use chaos_ipc::protocol::McpInvocation;
use chaos_ipc::protocol::McpListToolsResponseEvent;
use chaos_ipc::protocol::McpServerRefreshConfig;
use chaos_ipc::protocol::McpToolCallBeginEvent;
use chaos_ipc::protocol::McpToolCallEndEvent;
use chaos_ipc::protocol::Op;
use chaos_ipc::protocol::SandboxPolicy;
use core_test_support::insert_mcp_server;
use core_test_support::mcp_server_config;
use core_test_support::responses;
use core_test_support::responses::ResponseMock;
use core_test_support::responses::mount_models_once;
use core_test_support::responses::mount_sse_once;
use core_test_support::skip_if_no_network;
use core_test_support::stdio_mcp_server_config;
use core_test_support::stdio_server_bin;
use core_test_support::test_chaos::TestChaos;
use core_test_support::test_chaos::test_chaos;
use core_test_support::wait_for_completion;
use core_test_support::wait_for_event;
use core_test_support::wait_for_event_with_timeout;
use serde_json::Value;
use serde_json::json;
use serial_test::serial;
use tempfile::tempdir;
use tokio::time::Instant;
use tokio::time::sleep;

mod http;
mod identity;
mod images;
mod oauth;
mod pickup;
mod stdio;
mod wake;

fn assert_mcp_success(result_is_error: Option<bool>) {
    assert_ne!(
        result_is_error,
        Some(true),
        "mcp_test tool result should not be marked as an error"
    );
}

fn streamable_http_server_config(url: String, startup_timeout: Duration) -> McpServerConfig {
    mcp_server_config(
        McpServerTransportConfig::StreamableHttp {
            url,
            bearer_token: None,
            bearer_token_env_var: None,
            http_headers: None,
            env_http_headers: None,
        },
        startup_timeout,
    )
}

async fn mount_tool_call_turn(
    server: &wiremock::MockServer,
    call_id: &str,
    tool_name: &str,
    arguments: &str,
    final_message: &str,
) -> ResponseMock {
    mount_call_then_message(
        server,
        responses::ev_function_call(call_id, tool_name, arguments),
        ["resp-1", "msg-1", "resp-2"],
        final_message,
    )
    .await
}

fn run_on_large_stack<F>(
    name: &str,
    worker_threads: usize,
    panic_message: &'static str,
    body: fn() -> F,
) -> anyhow::Result<()>
where
    F: Future<Output = anyhow::Result<()>> + 'static,
{
    std::thread::Builder::new()
        .name(name.to_string())
        .stack_size(8 * 1024 * 1024)
        .spawn(move || -> anyhow::Result<()> {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(worker_threads)
                .enable_all()
                .build()?
                .block_on(body())
        })?
        .join()
        .map_err(|_| anyhow::anyhow!(panic_message))?
}

fn isolated_chaos_home() -> anyhow::Result<(Arc<TempDir>, EnvVarGuard)> {
    let home = Arc::new(tempdir()?);
    let chaos_home_guard = EnvVarGuard::set("CHAOS_HOME", home.path().as_os_str());
    chaos_vault::testing::isolate();
    Ok((home, chaos_home_guard))
}

fn streamable_http_builder(
    server_name: &'static str,
    url: String,
    startup_timeout: Duration,
) -> TestChaosBuilder {
    test_chaos().with_config(move |config| {
        insert_mcp_server(
            config,
            server_name,
            streamable_http_server_config(url, startup_timeout),
        );
    })
}

async fn start_read_only_turn(fixture: &TestChaos, prompt: &str) -> anyhow::Result<()> {
    fixture
        .start_turn_with_policies(
            prompt,
            ApprovalPolicy::Headless,
            SandboxPolicy::new_read_only_policy(),
        )
        .await
}

async fn wait_for_mcp_tool_call_begin(process: &Process) -> McpToolCallBeginEvent {
    let begin_event =
        wait_for_event(process, |ev| matches!(ev, EventMsg::McpToolCallBegin(_))).await;
    let EventMsg::McpToolCallBegin(begin) = begin_event else {
        unreachable!("event guard guarantees McpToolCallBegin");
    };
    begin
}

async fn wait_for_mcp_tool_call_end(process: &Process) -> McpToolCallEndEvent {
    let end_event = wait_for_event(process, |ev| matches!(ev, EventMsg::McpToolCallEnd(_))).await;
    let EventMsg::McpToolCallEnd(end) = end_event else {
        unreachable!("event guard guarantees McpToolCallEnd");
    };
    end
}

async fn wait_for_echo_tool_call(process: &Process, server_name: &str) -> McpToolCallEndEvent {
    let begin = wait_for_mcp_tool_call_begin(process).await;
    assert_eq!(begin.invocation.server.as_deref(), Some(server_name));
    assert_eq!(begin.invocation.tool, "echo");

    wait_for_mcp_tool_call_end(process).await
}

async fn wait_for_mcp_tool_list(process: &Process) -> McpListToolsResponseEvent {
    let list_event = wait_for_event_with_timeout(
        process,
        |ev| matches!(ev, EventMsg::McpListToolsResponse(_)),
        Duration::from_secs(10),
    )
    .await;
    let EventMsg::McpListToolsResponse(tool_list) = list_event else {
        unreachable!("event guard guarantees McpListToolsResponse");
    };
    tool_list
}

async fn bearer_request_count(mcp: &wiremock::MockServer, token: &str) -> usize {
    mcp.received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|request| {
            request
                .headers
                .get("authorization")
                .is_some_and(|value| value == format!("Bearer {token}").as_str())
        })
        .count()
}

async fn stdio_echo_round_trip(
    server_name: &'static str,
    call_id: &str,
    env: Option<HashMap<String, String>>,
    env_vars: Vec<String>,
    expected_env_value: &str,
) -> anyhow::Result<()> {
    let server = responses::start_mock_server().await;

    let tool_name = format!("mcp__{server_name}__echo");

    mount_tool_call_turn(
        &server,
        call_id,
        &tool_name,
        "{\"message\":\"ping\"}",
        "mcp_test echo tool completed successfully.",
    )
    .await;

    let mcp_test_test_server_bin = stdio_server_bin()?;

    let fixture = test_chaos()
        .with_config(move |config| {
            insert_mcp_server(
                config,
                server_name,
                stdio_mcp_server_config(mcp_test_test_server_bin, env, env_vars),
            );
        })
        .build(&server)
        .await?;

    start_read_only_turn(&fixture, "call the mcp_test echo tool").await?;

    let end = wait_for_echo_tool_call(&fixture.process, server_name).await;

    let result = end
        .result
        .as_ref()
        .expect("mcp_test echo tool should return success");
    assert_mcp_success(result.is_error);
    assert_structured_echo_content(result, "ping", expected_env_value);

    wait_for_completion(&fixture.process).await;

    server.verify().await;

    Ok(())
}

fn response_tool_names(body: &Value) -> Vec<&str> {
    body.get("tools")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|tool| tool.get("name").and_then(Value::as_str))
        .collect()
}

/// Validates the test echo tool's response payload.
///
/// Structured tool results should expose only `structuredContent` to the model;
/// any legacy text fallback emitted by lower-level MCP helpers is stripped.
fn assert_structured_echo_content(
    result: &chaos_ipc::mcp::CallToolResult,
    expected_message: &str,
    expected_env: &str,
) {
    let Some(structured) = result.structured_content.as_ref() else {
        panic!("structured content missing on echo tool result: {result:?}");
    };
    let Value::Object(map) = structured else {
        panic!("structured content should be an object: {structured:?}");
    };
    let Some(echo_value) = map.get("echo").and_then(Value::as_str) else {
        panic!("structured echo payload missing in: {structured:?}");
    };
    assert_eq!(echo_value, format!("ECHOING: {expected_message}"));
    let Some(env_value) = map.get("env").and_then(Value::as_str) else {
        panic!("structured env snapshot missing in: {structured:?}");
    };
    assert_eq!(env_value, expected_env);

    assert!(
        result.content.is_empty(),
        "structured tool output should not include legacy content fallback: {:?}",
        result.content
    );
}

fn structured_client_identity(result: &chaos_ipc::mcp::CallToolResult) -> &str {
    result
        .structured_content
        .as_ref()
        .and_then(Value::as_object)
        .and_then(|payload| payload.get("client_id"))
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("structured client identity missing in: {result:?}"))
}

/// A streamable HTTP MCP server with one `echo` tool.
struct EchoMcpResponder;

impl wiremock::Respond for EchoMcpResponder {
    fn respond(&self, request: &wiremock::Request) -> wiremock::ResponseTemplate {
        let body: Value = serde_json::from_slice(&request.body).unwrap_or_default();
        let Some(id) = body.get("id").cloned() else {
            return wiremock::ResponseTemplate::new(202);
        };
        let result = match body["method"].as_str() {
            Some("initialize") => json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "oauth-test", "version": "1.0.0"},
            }),
            Some("tools/list") => json!({
                "tools": [{
                    "name": "echo",
                    "description": "Echo a message.",
                    "inputSchema": {"type": "object"},
                }],
            }),
            Some("tools/call") => {
                let message = body["params"]["arguments"]["message"]
                    .as_str()
                    .unwrap_or_default();
                let echo = format!("ECHOING: {message}");
                json!({"content": [], "structuredContent": {"echo": echo}})
            }
            _ => json!({}),
        };
        wiremock::ResponseTemplate::new(200)
            .set_body_json(json!({"jsonrpc": "2.0", "id": id, "result": result}))
    }
}

fn post_mcp() -> wiremock::MockBuilder {
    wiremock::Mock::given(wiremock::matchers::method("POST")).and(wiremock::matchers::path("/mcp"))
}

async fn mount_authorized_echo(mcp: &wiremock::MockServer, authorization: &str) {
    post_mcp()
        .and(wiremock::matchers::header("authorization", authorization))
        .respond_with(EchoMcpResponder)
        .with_priority(1)
        .mount(mcp)
        .await;
}

async fn mount_bearer_echo(mcp: &wiremock::MockServer, authorization: &str) {
    mount_authorized_echo(mcp, authorization).await;
    post_mcp()
        .respond_with(wiremock::ResponseTemplate::new(401))
        .with_priority(10)
        .mount(mcp)
        .await;
}

fn write_oauth_tokens(
    home: &Path,
    server_name: &str,
    server_url: &str,
    client_id: &str,
    access_token: &str,
    refresh_token: &str,
) -> anyhow::Result<()> {
    let expires_at = SystemTime::now()
        .checked_add(Duration::from_secs(3600))
        .ok_or_else(|| anyhow::anyhow!("failed to compute expiry time"))?
        .duration_since(UNIX_EPOCH)?
        .as_secs();
    let credentials = serde_json::from_value(serde_json::json!({
        "url": server_url,
        "client": {
            "server": {
                "issuer": "http://127.0.0.1",
                "authorization_endpoint": "http://127.0.0.1/authorize",
                "token_endpoint": "http://127.0.0.1/token",
            },
            "credentials": {"client_id": client_id},
            "resource": server_url,
        },
        "tokens": {
            "access_token": access_token,
            "refresh_token": refresh_token,
            "expires_at": expires_at,
        },
    }))?;
    chaos_kern::mcp::oauth::save(home, server_name, &credentials)
}
