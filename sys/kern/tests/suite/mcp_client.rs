use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::LazyLock;
use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use chaos_kern::ChaosAuth;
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
use chaos_ipc::protocol::McpServerRefreshConfig;
use chaos_ipc::protocol::McpToolCallBeginEvent;
use chaos_ipc::protocol::Op;
use chaos_ipc::protocol::SandboxPolicy;
use chaos_ipc::user_input::UserInput;
use core_test_support::responses;
use core_test_support::responses::mount_models_once;
use core_test_support::responses::mount_sse_once;
use core_test_support::skip_if_no_network;
use core_test_support::stdio_server_bin;
use core_test_support::test_chaos::test_chaos;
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
