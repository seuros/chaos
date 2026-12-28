use std::collections::HashMap;
use std::env;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context;
use chaos_ipc::api::SettingsScope;
use chaos_ipc::protocol::FileChange;
use chaos_kern::spawn::CHAOS_SANDBOX_NETWORK_DISABLED_ENV_VAR;
use chaos_kern::user_settings;
use chaos_mcpd::ApprovalElicitationAction;
use chaos_mcpd::ChaosToolParams;
use chaos_mcpd::PatchApprovalElicitRequestMeta;
use chaos_mcpd::PatchApprovalElicitRequestParams;
use chaos_mcpd::PatchApprovalResponse;
use mcp_host::protocol::types::JsonRpcMessage;
use mcp_host::protocol::types::JsonRpcRequest;
use mcp_host::protocol::types::RequestId;
use pretty_assertions::assert_eq;
use serde_json::json;
use tempfile::TempDir;
use tokio::time::timeout;
use wiremock::MockServer;

use core_test_support::skip_if_no_network;
use mcp_test_support::McpProcess;
use mcp_test_support::create_apply_patch_sse_response;
use mcp_test_support::create_enable_tools_sse_response;
use mcp_test_support::create_final_assistant_message_sse_response;
use mcp_test_support::create_mock_responses_server;

// Allow ample time on slower CI or under load to avoid flakes.
const DEFAULT_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// Test that patch approval triggers an elicitation request to the MCP and that
/// sending the approval applies the patch, as expected.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_patch_approval_triggers_elicitation() {
    if env::var(CHAOS_SANDBOX_NETWORK_DISABLED_ENV_VAR).is_ok() {
        println!(
            "Skipping test because it cannot execute when network is disabled in a Chaos sandbox."
        );
        return;
    }

    if let Err(err) = patch_approval_triggers_elicitation().await {
        panic!("failure: {err}");
    }
}

async fn patch_approval_triggers_elicitation() -> anyhow::Result<()> {
    let cwd = TempDir::new()?;
    let test_file = cwd.path().join("destination_file.txt");
    std::fs::write(&test_file, "original content\n")?;

    let patch_content = format!(
        "*** Begin Patch\n*** Update File: {}\n-original content\n+modified content\n*** End Patch",
        test_file.as_path().to_string_lossy()
    );

    let McpHandle {
        process: mut mcp_process,
        server: _server,
        dir: _dir,
    } = create_mcp_process(vec![
        create_enable_tools_sse_response(&["editing"], "enable-editing")?,
        create_apply_patch_sse_response(&patch_content, "call1234")?,
        create_final_assistant_message_sse_response("Patch has been applied successfully!")?,
    ])
    .await?;

    // Send a "chaos" tool request that will trigger the apply_patch command
    let (chaos_request_id, elicitation_request, request_params) =
        send_tool_call_and_read_elicitation(
            &mut mcp_process,
            ChaosToolParams {
                cwd: Some(cwd.path().to_string_lossy().to_string()),
                prompt: "please modify the test file".to_string(),
                ..Default::default()
            },
        )
        .await?;
    let params =
        serde_json::from_value::<PatchApprovalElicitRequestParams>(request_params.clone())?;

    let mut expected_changes = HashMap::new();
    expected_changes.insert(
        test_file.as_path().to_path_buf(),
        FileChange::Update {
            unified_diff: "@@ -1 +1 @@\n-original content\n+modified content\n".to_string(),
            move_path: None,
        },
    );

    assert_eq!(
        request_params,
        create_expected_patch_approval_elicitation_request_params(
            expected_changes,
            None, // No grant_root expected
            None, // No reason expected
            chaos_request_id.to_string(),
            params.meta.chaos_event_id.clone(),
            params.meta.process_id,
        )?
    );

    // Accept the patch approval request by responding to the elicitation
    accept_elicitation_response(
        &mut mcp_process,
        &elicitation_request,
        &PatchApprovalResponse {
            action: ApprovalElicitationAction::Accept,
            content: Some(json!({})),
            meta: None,
        },
    )
    .await?;

    // Verify the original `chaos` tool call completes
    assert_tool_response_content(
        &mut mcp_process,
        chaos_request_id,
        params.meta.process_id,
        "Patch has been applied successfully!",
    )
    .await?;

    let file_contents = std::fs::read_to_string(test_file.as_path())?;
    assert_eq!(file_contents, "modified content\n");

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_chaos_tool_passes_base_instructions() {
    skip_if_no_network!();

    // Apparently `#[tokio::test]` must return `()`, so we create a helper
    // function that returns `Result` so we can use `?` in favor of `unwrap`.
    if let Err(err) = chaos_tool_passes_base_instructions().await {
        panic!("failure: {err}");
    }
}

async fn chaos_tool_passes_base_instructions() -> anyhow::Result<()> {
    let server =
        create_mock_responses_server(vec![create_final_assistant_message_sse_response("Enjoy!")?])
            .await;

    // Run `chaos mcp` with specific user settings.
    let chaos_home = TempDir::new()?;
    seed_mock_provider(chaos_home.path(), &server.uri()).await?;
    let mut mcp_process = McpProcess::new(chaos_home.path()).await?;
    timeout(DEFAULT_READ_TIMEOUT, mcp_process.initialize()).await??;

    // Send a "chaos" tool request, which should hit the responses endpoint.
    let chaos_request_id = mcp_process
        .send_chaos_tool_call(ChaosToolParams {
            prompt: "How are you?".to_string(),
            base_instructions: Some("You are a helpful assistant.".to_string()),
            developer_instructions: Some("Foreshadow upcoming tool calls.".to_string()),
            ..Default::default()
        })
        .await?;

    let chaos_response = timeout(
        DEFAULT_READ_TIMEOUT,
        mcp_process.read_stream_until_response_message(RequestId::Number(chaos_request_id.into())),
    )
    .await??;
    let result = chaos_response
        .result
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("result should be present"))?;
    let process_id = result
        .get("structuredContent")
        .and_then(|value| value.get("processId"))
        .and_then(serde_json::Value::as_str)
        .context("chaos tool response should include structuredContent.processId")?;
    assert_eq!(serde_json::to_value(chaos_response.jsonrpc)?, json!("2.0"));
    assert_eq!(chaos_response.id, Some(json!(chaos_request_id)));
    assert_structured_tool_result(
        result,
        &json!({
            "processId": process_id, "content": "Enjoy!"
        }),
    )?;

    let requests = server
        .received_requests()
        .await
        .context("mock model server should record requests")?;
    let request = requests
        .iter()
        .find(|r| r.method == wiremock::http::Method::POST)
        .context("expected a POST request to the mock model server")?
        .body_json::<serde_json::Value>()?;
    let instructions = request
        .get("instructions")
        .and_then(serde_json::Value::as_str)
        .context("responses request should include instructions")?;
    assert!(instructions.starts_with("You are a helpful assistant."));

    let instruction_messages: Vec<&serde_json::Value> = request
        .get("input")
        .and_then(serde_json::Value::as_array)
        .context("responses request should include input items")?
        .iter()
        .filter(|msg| {
            matches!(
                msg.get("role").and_then(|role| role.as_str()),
                Some("developer" | "system")
            )
        })
        .collect();
    // Compatible endpoints hoist developer items into `instructions`; the
    // permissions text must be present in one of the two places.
    let mut instruction_contents: Vec<&str> = instruction_messages
        .iter()
        .filter_map(|msg| msg.get("content").and_then(serde_json::Value::as_array))
        .flat_map(|content| content.iter())
        .filter(|span| span.get("type").and_then(serde_json::Value::as_str) == Some("input_text"))
        .filter_map(|span| span.get("text").and_then(serde_json::Value::as_str))
        .collect();
    instruction_contents.push(instructions);
    assert!(
        instruction_contents
            .iter()
            .any(|content| content.contains("`sandbox_mode`")),
        "expected permissions instruction message, got {instruction_contents:?}"
    );
    assert!(
        instruction_contents
            .iter()
            .any(|content| content.contains("Foreshadow upcoming tool calls.")),
        "expected developer instructions in instruction messages, got {instruction_contents:?}"
    );
    // MCP clients have no way to answer a question asked mid-turn.
    let tools = request["tools"]
        .as_array()
        .context("responses request should include tools")?;
    assert!(!tools.is_empty());
    assert!(
        !tools
            .iter()
            .any(|tool| tool["name"] == "request_user_input")
    );
    assert!(
        instruction_contents
            .iter()
            .any(|content| content.contains("nobody can answer while it runs")),
        "expected unattended guidance, got {instruction_contents:?}"
    );

    Ok(())
}

/// In mcp-host, `_meta` is already part of `params`, so we just return params directly.
fn request_params_with_meta(request: &JsonRpcRequest) -> anyhow::Result<serde_json::Value> {
    let params = request
        .params
        .clone()
        .ok_or_else(|| anyhow::anyhow!("elicitation request params must be set"))?;
    Ok(params)
}

async fn send_tool_call_and_read_elicitation(
    mcp_process: &mut McpProcess,
    params: ChaosToolParams,
) -> anyhow::Result<(i64, JsonRpcRequest, serde_json::Value)> {
    let chaos_request_id = mcp_process.send_chaos_tool_call(params).await?;
    let elicitation_request = timeout(
        DEFAULT_READ_TIMEOUT,
        mcp_process.read_stream_until_request_message(),
    )
    .await??;

    assert_eq!(
        serde_json::to_value(elicitation_request.jsonrpc)?,
        json!("2.0")
    );
    assert_eq!(elicitation_request.method, "elicitation/create");

    let request_params = request_params_with_meta(&elicitation_request)?;
    Ok((chaos_request_id, elicitation_request, request_params))
}

async fn accept_elicitation_response<T: serde::Serialize>(
    mcp_process: &mut McpProcess,
    elicitation_request: &JsonRpcRequest,
    response: &T,
) -> anyhow::Result<()> {
    let elicitation_id = elicitation_request
        .id
        .clone()
        .ok_or_else(|| anyhow::anyhow!("elicitation request should have an id"))?;
    mcp_process
        .send_response(
            RequestId::from_value(&elicitation_id)
                .ok_or_else(|| anyhow::anyhow!("invalid request id"))?,
            serde_json::to_value(response)?,
        )
        .await?;
    Ok(())
}

async fn assert_tool_response_content(
    mcp_process: &mut McpProcess,
    chaos_request_id: i64,
    process_id: chaos_ipc::ProcessId,
    content: &str,
) -> anyhow::Result<()> {
    let chaos_response = timeout(
        DEFAULT_READ_TIMEOUT,
        mcp_process.read_stream_until_response_message(RequestId::Number(chaos_request_id.into())),
    )
    .await??;
    assert_eq!(serde_json::to_value(chaos_response.jsonrpc)?, json!("2.0"));
    assert_eq!(chaos_response.id, Some(json!(chaos_request_id)));
    assert!(chaos_response.error.is_none());
    let result = chaos_response
        .result
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("result should be present"))?;
    assert_structured_tool_result(
        result,
        &json!({
            "processId": process_id, "content": content
        }),
    )?;
    Ok(())
}

fn assert_structured_tool_result(
    result: &serde_json::Value,
    expected: &serde_json::Value,
) -> anyhow::Result<()> {
    let text = result["content"][0]["text"]
        .as_str()
        .context("text fallback")?;
    // Object key order is not part of the JSON contract. Check that both
    // representations carry exactly the same structured result.
    assert_eq!(&serde_json::from_str::<serde_json::Value>(text)?, expected);
    assert_eq!(
        result,
        &json!({
            "content": [{
                "type": "text",
                "text": text
            }],
            "structuredContent": expected
        })
    );
    Ok(())
}

fn create_expected_patch_approval_elicitation_request_params(
    changes: HashMap<PathBuf, FileChange>,
    grant_root: Option<PathBuf>,
    reason: Option<String>,
    codex_mcp_tool_call_id: String,
    chaos_event_id: String,
    process_id: chaos_ipc::ProcessId,
) -> anyhow::Result<serde_json::Value> {
    let mut message_lines = Vec::new();
    if let Some(r) = &reason {
        message_lines.push(r.clone());
    }
    message_lines.push("Allow Chaos to apply proposed code changes?".to_string());
    let params_json = serde_json::to_value(PatchApprovalElicitRequestParams {
        message: message_lines.join("\n"),
        requested_schema: json!({"type":"object","properties":{}}),
        meta: PatchApprovalElicitRequestMeta {
            process_id,
            codex_elicitation: "patch-approval".to_string(),
            codex_mcp_tool_call_id,
            chaos_event_id,
            codex_reason: reason,
            codex_grant_root: grant_root,
            codex_changes: changes,
            codex_call_id: "call1234".to_string(),
        },
    })?;

    Ok(params_json)
}

/// The `provider` argument has to do two things: reach `ConfigOverrides` so the
/// session actually runs against the chosen provider, and reject ids that are
/// not configured instead of silently falling back to the default.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_chaos_tool_provider_override() {
    if env::var(CHAOS_SANDBOX_NETWORK_DISABLED_ENV_VAR).is_ok() {
        println!(
            "Skipping test because it cannot execute when network is disabled in a Chaos sandbox."
        );
        return;
    }
    if let Err(err) = chaos_tool_provider_override().await {
        panic!("failure: {err}");
    }
}

async fn chaos_tool_provider_override() -> anyhow::Result<()> {
    let server = create_mock_responses_server(vec![create_final_assistant_message_sse_response(
        "Answered by the overridden provider.",
    )?])
    .await;
    let chaos_home = TempDir::new()?;
    // The default provider points nowhere: only an override that really lands
    // in the config can reach the mock server.
    seed_two_providers(chaos_home.path(), &server.uri()).await?;
    let mut mcp = McpProcess::new(chaos_home.path()).await?;
    timeout(DEFAULT_READ_TIMEOUT, mcp.initialize()).await??;
    mount_model_catalog(&server).await;
    let refresh = mcp
        .send_custom_request(
            "tools/call",
            Some(json!({"name": "refresh_models", "arguments": {"provider": "mock_provider"}})),
        )
        .await?;
    let refreshed = timeout(
        DEFAULT_READ_TIMEOUT,
        mcp.read_stream_until_response_or_error_message(refresh),
    )
    .await??;
    assert!(serde_json::to_string(&refreshed)?.contains("mock-model"));

    let request_id = mcp
        .send_custom_request(
            "tools/call",
            Some(json!({
                "name": "chaos",
                "arguments": {
                    "prompt": "say hi",
                    "process-id": "new",
                    "provider": "no_such_provider",
                },
            })),
        )
        .await?;
    let response = timeout(
        DEFAULT_READ_TIMEOUT,
        mcp.read_stream_until_response_or_error_message(request_id),
    )
    .await??;
    let JsonRpcMessage::Response(response) = response else {
        anyhow::bail!("expected JSON-RPC response, got: {response:?}");
    };
    let rendered = serde_json::to_string(&response)?;
    assert!(
        rendered.contains("Model provider `no_such_provider` not found"),
        "unknown provider should be rejected rather than falling back, got {rendered}"
    );

    let request_id = mcp
        .send_custom_request(
            "tools/call",
            Some(json!({
                "name": "chaos",
                "arguments": {
                    "prompt": "say hi",
                    "process-id": "new",
                    "provider": "mock_provider",
                    "model": "mock-model",
                },
            })),
        )
        .await?;
    let response = timeout(
        DEFAULT_READ_TIMEOUT,
        mcp.read_stream_until_response_or_error_message(request_id),
    )
    .await??;
    let JsonRpcMessage::Response(response) = response else {
        anyhow::bail!("expected JSON-RPC response, got: {response:?}");
    };
    assert!(response.error.is_none(), "unexpected error: {response:?}");
    assert_eq!(
        response
            .result
            .as_ref()
            .and_then(|r| r.get("structuredContent"))
            .and_then(|c| c.get("content")),
        Some(&json!("Answered by the overridden provider."))
    );

    Ok(())
}

/// Default provider is deliberately unreachable so a `provider` override is the
/// only way to get a successful turn.
async fn seed_two_providers(chaos_home: &Path, server_uri: &str) -> anyhow::Result<()> {
    seed_installation_settings(
        chaos_home,
        json!({
            "model": "dead-model",
            "approval_policy": "headless",
            "model_provider": "dead_provider",
            "model_providers": {
                "dead_provider": {
                    "name": "Unreachable provider",
                    "base_url": "http://127.0.0.1:1/v1",
                    "wire_api": "responses",
                    "request_max_retries": 0,
                    "stream_max_retries": 0,
                },
                "mock_provider": {
                    "name": "Mock provider for test",
                    "base_url": format!("{server_uri}/v1"),
                    "wire_api": "responses",
                    "request_max_retries": 0,
                    "stream_max_retries": 0,
                }
            }
        }),
    )
    .await
}

/// Use the same validated, revision-checked write as `chaos config import`.
async fn seed_installation_settings(
    chaos_home: &Path,
    settings: serde_json::Value,
) -> anyhow::Result<()> {
    mcp_test_support::bootstrap_sqlite(chaos_home)?;
    let scope = SettingsScope::Installation;
    let snapshot = user_settings::scoped_snapshot(chaos_home, scope).await?;
    user_settings::commit(
        chaos_home,
        scope,
        snapshot.revision,
        serde_json::from_value(settings)?,
    )
    .await
}

/// This handle is used to ensure that the MockServer and TempDir are not dropped while
/// the McpProcess is still running.
pub struct McpHandle {
    pub process: McpProcess,
    /// Retain the server for the lifetime of the McpProcess.
    #[allow(dead_code)]
    server: MockServer,
    /// Retain the temporary directory for the lifetime of the McpProcess.
    #[allow(dead_code)]
    dir: TempDir,
}

async fn create_mcp_process(responses: Vec<String>) -> anyhow::Result<McpHandle> {
    let server = create_mock_responses_server(responses).await;
    let chaos_home = TempDir::new()?;
    seed_mock_provider(chaos_home.path(), &server.uri()).await?;
    let mut mcp_process = McpProcess::new(chaos_home.path()).await?;
    timeout(DEFAULT_READ_TIMEOUT, mcp_process.initialize()).await??;
    Ok(McpHandle {
        process: mcp_process,
        server,
        dir: chaos_home,
    })
}

/// Create a Chaos config that uses the mock server as the model provider.
/// It also uses `approval_policy = "supervised"` so that we exercise the
/// elicitation code path for shell commands.
pub(super) async fn seed_mock_provider(chaos_home: &Path, server_uri: &str) -> anyhow::Result<()> {
    let catalog = chaos_home.join("models.json");
    let models = chaos_kern::test_support::test_models_response(&["mock-model", "other-model"]);
    std::fs::write(&catalog, serde_json::to_vec(&models)?)?;
    seed_installation_settings(
        chaos_home,
        json!({
            "model": "mock-model",
            "model_catalog_json": catalog,
            "approval_policy": "supervised",
            "model_provider": "mock_provider",
            "model_providers": {
                "mock_provider": {
                    "name": "Mock provider for test",
                    "base_url": format!("{server_uri}/v1"),
                    "wire_api": "responses",
                    "request_max_retries": 0,
                    "stream_max_retries": 0,
                }
            }
        }),
    )
    .await
}

/// Task-augmented `chaos` call: tools/call with `task` metadata returns a
/// task immediately; tasks/get reaches `completed`; tasks/result carries the
/// final tool output.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_chaos_tool_task_augmented_call() {
    if env::var(CHAOS_SANDBOX_NETWORK_DISABLED_ENV_VAR).is_ok() {
        println!(
            "Skipping test because it cannot execute when network is disabled in a Chaos sandbox."
        );
        return;
    }
    if let Err(err) = chaos_tool_task_augmented_call().await {
        panic!("failure: {err}");
    }
}

async fn chaos_tool_task_augmented_call() -> anyhow::Result<()> {
    let server = create_mock_responses_server(vec![create_final_assistant_message_sse_response(
        "Task path works!",
    )?])
    .await;
    let dir = TempDir::new()?;
    seed_mock_provider(dir.path(), &server.uri()).await?;
    let mut mcp = McpProcess::new(dir.path()).await?;
    // A positive task test must negotiate task calls. Leave the shared
    // no-task initializer unchanged for ordinary/capability-negative clients.
    let initialized = timeout(
        DEFAULT_READ_TIMEOUT,
        mcp.initialize_with_protocol_version_and_capabilities(
            "2025-11-25",
            serde_json::from_value(json!({
                "elicitation": {"form": {}},
                "tasks": {"requests": {"tools": {"call": {}}}}
            }))?,
        ),
    )
    .await??;
    let JsonRpcMessage::Response(response) = initialized else {
        anyhow::bail!("expected initialization response, got {initialized:?}");
    };
    anyhow::ensure!(
        response.error.is_none(),
        "task client initialization failed: {:?}",
        response.error
    );
    mcp.send_initialized_notification().await?;

    let request_id = mcp
        .send_custom_request(
            "tools/call",
            Some(json!({
                "name": "chaos",
                "arguments": { "prompt": "say hi" },
                "task": { "ttl": 60_000 }
            })),
        )
        .await?;
    let response = timeout(
        DEFAULT_READ_TIMEOUT,
        mcp.read_stream_until_response_message(request_id),
    )
    .await??;
    let task = response
        .result
        .as_ref()
        .and_then(|r| r.get("task"))
        .context("tools/call response should carry a task")?;
    assert_eq!(task.get("status"), Some(&json!("working")));
    let task_id = task
        .get("taskId")
        .and_then(|v| v.as_str())
        .context("taskId")?
        .to_string();

    let deadline = tokio::time::Instant::now() + DEFAULT_READ_TIMEOUT;
    let mut status = "working".to_string();
    while status == "working" {
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "task did not settle before timeout"
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let get_id = mcp
            .send_custom_request("tasks/get", Some(json!({ "taskId": task_id })))
            .await?;
        let get_response = timeout(
            DEFAULT_READ_TIMEOUT,
            mcp.read_stream_until_response_message(get_id),
        )
        .await??;
        status = get_response
            .result
            .as_ref()
            .and_then(|r| r.get("status"))
            .and_then(|v| v.as_str())
            .context("tasks/get status")?
            .to_string();
    }
    assert_eq!(status, "completed");

    let result_id = mcp
        .send_custom_request("tasks/result", Some(json!({ "taskId": task_id })))
        .await?;
    let result_response = timeout(
        DEFAULT_READ_TIMEOUT,
        mcp.read_stream_until_response_message(result_id),
    )
    .await??;
    let result = result_response.result.context("tasks/result payload")?;
    assert_eq!(
        result
            .get("structuredContent")
            .and_then(|v| v.get("content")),
        Some(&json!("Task path works!"))
    );
    assert_eq!(
        result
            .get("_meta")
            .and_then(|m| m.get("io.modelcontextprotocol/related-task"))
            .and_then(|t| t.get("taskId"))
            .and_then(|v| v.as_str()),
        Some(task_id.as_str())
    );
    Ok(())
}

async fn offline_fixture(response: String) -> anyhow::Result<(McpProcess, TempDir, PathBuf)> {
    let home = TempDir::new()?;
    seed_mock_provider(home.path(), "http://127.0.0.1:1").await?;
    let fixture = home.path().join("response.sse");
    std::fs::write(&fixture, response)?;
    let mut mcp = McpProcess::new_with_env(
        home.path(),
        &[("CHAOS_RS_SSE_FIXTURE", fixture.to_str()), ("TMPDIR", None)],
    )
    .await?;
    timeout(DEFAULT_READ_TIMEOUT, mcp.initialize()).await??;
    Ok((mcp, home, fixture))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn requested_catalog_owns_model_selection_and_rejection_keeps_target() -> anyhow::Result<()> {
    let (mut mcp, home, _) =
        offline_fixture(create_final_assistant_message_sse_response("ready")?).await?;
    let catalog = home.path().join("custom.json");
    let write_catalog = |model: &str| -> anyhow::Result<()> {
        let models = chaos_kern::test_support::test_models_response(&[model]);
        std::fs::write(&catalog, serde_json::to_vec(&models)?)?;
        Ok(())
    };
    write_catalog("custom")?;
    let config = json!({
        "model_catalog_json": catalog,
        "model_providers": {"mock_provider": {
            "name": "Request endpoint",
            "base_url": "http://127.0.0.1:2/v1",
            "wire_api": "responses",
        }}
    });
    let refused = call_chaos(
        &mut mcp,
        json!({"prompt":"one", "model":"mock-model", "config":config}),
    )
    .await?;
    assert_eq!(refused["result"]["isError"], true, "{refused}");
    let first = call_chaos(
        &mut mcp,
        json!({"prompt":"two", "model":"custom", "config":config}),
    )
    .await?;
    let a = structured_field(&first, "processId")?;
    write_catalog("reloaded")?;
    let resumed = call_chaos(
        &mut mcp,
        json!({
            "prompt":"three", "cwd":home.path(),
            "model": r#"chaos:model:["mock_provider","reloaded"]"#,
        }),
    )
    .await?;
    assert_eq!(structured_field(&resumed, "processId")?, a);
    let second = call_chaos(&mut mcp, json!({"prompt":"four", "process-id":"new"})).await?;
    let b = structured_field(&second, "processId")?;
    assert_ne!(a, b);
    let rejected = call_chaos(
        &mut mcp,
        json!({"prompt":"five", "model":"mock-model", "process-id":a}),
    )
    .await?;
    assert_eq!(rejected["result"]["isError"], true, "{rejected}");
    let last = call_chaos(&mut mcp, json!({"prompt":"six"})).await?;
    assert_eq!(structured_field(&last, "processId")?, b);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn explicit_models_are_checked_on_start_and_resume() -> anyhow::Result<()> {
    let (mut mcp, _home, _) =
        offline_fixture(create_final_assistant_message_sse_response("ready")?).await?;
    let first = call_chaos(&mut mcp, json!({"prompt": "one", "model": "mock-model"})).await?;
    let id = structured_field(&first, "processId")?;
    for (process, prefix) in [
        ("new", "model"),
        (id.as_str(), "model selection is unavailable"),
    ] {
        for model in ["missing-model", ""] {
            let qualified = format!(r#"chaos:model:["mock_provider","{model}"]"#);
            let expected = format!("{prefix}: account `mock_provider` does not offer `{model}`");
            for choice in [model, &qualified] {
                let result = call_chaos(
                    &mut mcp,
                    json!({"prompt": "two", "process-id": process, "model": choice}),
                )
                .await?;
                assert_eq!(result["result"]["isError"], true);
                assert_eq!(result["result"]["content"][0]["text"], expected);
            }
        }
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resume_after_provider_error_waits_for_its_own_response() -> anyhow::Result<()> {
    let failure = json!({
        "type": "response.failed",
        "response": {"error": {"code": "invalid_prompt", "message": "invalid prompt"}},
    });
    let (mut mcp, _home, fixture) = offline_fixture(format!("data: {failure}\n\n")).await?;
    let failed = call_chaos(&mut mcp, json!({"prompt": "fail"})).await?;
    assert!(failed.to_string().contains("invalid prompt"), "{failed}");

    let response = create_final_assistant_message_sse_response("recovered")?;
    std::fs::write(fixture, response)?;
    let invalid = call_chaos(&mut mcp, json!({"prompt": "retry", "model": "missing"})).await?;
    assert!(
        invalid
            .to_string()
            .contains("model selection is unavailable"),
        "{invalid}"
    );
    let resumed = call_chaos(&mut mcp, json!({"prompt": "retry"})).await?;
    assert_eq!(structured_field(&resumed, "content")?, "recovered");
    Ok(())
}

/// A resumed process takes model, sandbox and approval policy for the turn
/// through `Op::UserTurn` instead of silently dropping them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_chaos_tool_resume_applies_turn_overrides() {
    skip_if_no_network!();
    if let Err(err) = chaos_tool_resume_applies_turn_overrides().await {
        panic!("failure: {err}");
    }
}

async fn chaos_tool_resume_applies_turn_overrides() -> anyhow::Result<()> {
    let (mut mcp, server, _home) = resume_fixture(vec![
        create_final_assistant_message_sse_response("first")?,
        create_final_assistant_message_sse_response("second")?,
        create_final_assistant_message_sse_response("third")?,
    ])
    .await?;
    let first = call_chaos(&mut mcp, json!({ "prompt": "one" })).await?;
    let process_id = structured_field(&first, "processId")?;

    let second = call_chaos(
        &mut mcp,
        json!({
            "prompt": "two",
            "process-id": process_id,
            "model": "other-model",
            "sandbox": "read-only",
            "approval-policy": "headless",
        }),
    )
    .await?;
    assert_eq!(structured_field(&second, "processId")?, process_id);
    assert_eq!(structured_field(&second, "content")?, "second");

    let third = call_chaos(&mut mcp, json!({ "prompt": "three" })).await?;
    assert_eq!(structured_field(&third, "processId")?, process_id);
    let bodies = model_request_bodies(&server).await?;
    assert_eq!(bodies.len(), 3);
    assert_eq!(bodies[0]["model"], json!("mock-model"));
    assert_eq!(bodies[1]["model"], json!("other-model"));
    assert_eq!(bodies[2]["model"], json!("other-model"));
    let rendered = bodies[1].to_string();
    assert!(
        rendered.contains("`sandbox_mode` is `read-only`"),
        "resumed turn should run read-only, got {rendered}"
    );
    Ok(())
}

/// A relative cwd on resume resolves against the server's working directory,
/// exactly as it does for a new process, even without a sandbox override.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_chaos_tool_resume_resolves_relative_cwd() {
    skip_if_no_network!();
    if let Err(err) = chaos_tool_resume_resolves_relative_cwd().await {
        panic!("failure: {err}");
    }
}

async fn chaos_tool_resume_resolves_relative_cwd() -> anyhow::Result<()> {
    let (mut mcp, server, home) = resume_fixture(vec![
        create_final_assistant_message_sse_response("first")?,
        create_final_assistant_message_sse_response("second")?,
    ])
    .await?;
    std::fs::create_dir(home.path().join("work"))?;
    let first = call_chaos(&mut mcp, json!({ "prompt": "one" })).await?;
    let process_id = structured_field(&first, "processId")?;

    let second = call_chaos(
        &mut mcp,
        json!({ "prompt": "two", "process-id": process_id, "cwd": "work" }),
    )
    .await?;
    assert_eq!(structured_field(&second, "content")?, "second");

    let bodies = model_request_bodies(&server).await?;
    assert_eq!(bodies.len(), 2);
    let expected = home.path().canonicalize()?.join("work");
    let rendered = bodies[1].to_string();
    assert!(
        rendered.contains(&format!("<cwd>{}</cwd>", expected.display())),
        "resumed turn should run in {}, got {rendered}",
        expected.display()
    );
    Ok(())
}

async fn turn_permissions(
    mcp: &mut McpProcess,
    arguments: serde_json::Value,
) -> anyhow::Result<String> {
    let id = mcp
        .send_custom_request(
            "tools/call",
            Some(json!({"name": "chaos", "arguments": arguments})),
        )
        .await?
        .to_value();
    let mut permissions = None;
    loop {
        let message: serde_json::Value =
            timeout(DEFAULT_READ_TIMEOUT, mcp.read_jsonrpc_message()).await??;
        if message["id"] == id {
            assert_eq!(structured_field(&message, "content")?, "done");
            return permissions.context("missing permissions update");
        }
        let item = &message["params"]["msg"]["item"];
        if item["role"] == "system"
            && let Some(text) = item["content"][0]["text"].as_str()
            && text.contains("<permissions instructions>")
        {
            permissions = Some(text.to_owned());
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cwd_only_resume_applies_new_trust_defaults() -> anyhow::Result<()> {
    use chaos_ipc::config_types::TrustLevel;
    use chaos_kern::config::set_project_trust_level;

    let (mut mcp, home, _) =
        offline_fixture(create_final_assistant_message_sse_response("done")?).await?;
    let scope = SettingsScope::Installation;
    let mut snapshot = user_settings::scoped_snapshot(home.path(), scope).await?;
    let table = snapshot.settings.as_table_mut().context("settings")?;
    table.remove("approval_policy");
    user_settings::commit(home.path(), scope, snapshot.revision, snapshot.settings).await?;
    let trusted = TempDir::new()?;
    let untrusted = TempDir::new()?;
    set_project_trust_level(home.path(), trusted.path(), TrustLevel::Trusted)?;
    set_project_trust_level(home.path(), untrusted.path(), TrustLevel::Untrusted)?;
    let first = call_chaos(&mut mcp, json!({"prompt":"one", "cwd": trusted.path()})).await?;
    let id = structured_field(&first, "processId")?;
    let text = turn_permissions(
        &mut mcp,
        json!({"prompt":"two", "process-id": id, "cwd": untrusted.path()}),
    )
    .await?;
    assert!(text.contains("`sandbox_mode` is `read-only`"), "{text}");
    assert!(
        text.contains("`approval_policy` is `unless-trusted`"),
        "{text}"
    );
    Ok(())
}

/// A sandbox switch on resume keeps the session flags the process started with.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_chaos_tool_resume_sandbox_keeps_process_config() -> anyhow::Result<()> {
    let (mut mcp, home, _) =
        offline_fixture(create_final_assistant_message_sse_response("done")?).await?;
    let first = call_chaos(
        &mut mcp,
        json!({
            "prompt": "one",
            "sandbox": "read-only",
        }),
    )
    .await?;
    let process_id = structured_field(&first, "processId")?;
    let text = turn_permissions(
        &mut mcp,
        json!({"prompt": "two", "process-id": process_id, "sandbox": "workspace-write"}),
    )
    .await?;
    let cwd = home.path().canonicalize()?;
    assert!(text.contains("`sandbox_mode` is `workspace-write`"));
    assert!(text.contains(&format!("`{}`", cwd.display())), "{text}");
    Ok(())
}

/// A model qualified with another provider is a provider change: an explicit
/// resume rejects it, auto-resume starts a new process on that provider. A new
/// process resolves it as a model switch does, failing when it does not exist.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_chaos_tool_resume_model_on_another_provider() {
    skip_if_no_network!();
    if let Err(err) = chaos_tool_resume_model_on_another_provider().await {
        panic!("failure: {err}");
    }
}

async fn mount_model_catalog(server: &MockServer) {
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/v1/models"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
            "object": "list",
            "data": [
                { "id": "mock-model", "object": "model" },
                { "id": "other-model", "object": "model" },
            ],
        })))
        .mount(server)
        .await;
}

async fn chaos_tool_resume_model_on_another_provider() -> anyhow::Result<()> {
    let server = create_mock_responses_server(vec![
        create_final_assistant_message_sse_response("first")?,
        create_final_assistant_message_sse_response("second")?,
    ])
    .await;
    mount_model_catalog(&server).await;
    let home = TempDir::new()?;
    let provider = json!({
        "name": "Mock provider for test",
        "base_url": format!("{}/v1", server.uri()),
        "wire_api": "responses",
        "request_max_retries": 0,
        "stream_max_retries": 0,
    });
    seed_installation_settings(
        home.path(),
        json!({
            "model": "mock-model",
            "approval_policy": "headless",
            "model_provider": "mock_provider",
            "model_providers": { "mock_provider": provider, "other_provider": provider },
        }),
    )
    .await?;
    let mut mcp = McpProcess::new(home.path()).await?;
    timeout(DEFAULT_READ_TIMEOUT, mcp.initialize()).await??;
    let other_model = r#"chaos:model:["other_provider","other-model"]"#;

    let first = call_chaos(&mut mcp, json!({ "prompt": "one" })).await?;
    let first_id = structured_field(&first, "processId")?;

    let rejected = call_chaos(
        &mut mcp,
        json!({ "prompt": "two", "process-id": first_id, "model": other_model }),
    )
    .await?;
    let rendered = rejected.to_string();
    assert!(
        rendered.contains("fixed for an existing process: model (another provider)"),
        "expected the provider change to be rejected, got {rendered}"
    );

    let missing = call_chaos(
        &mut mcp,
        json!({
            "prompt": "two",
            "process-id": "new",
            "model": r#"chaos:model:["other_provider","missing-model"]"#,
        }),
    )
    .await?;
    let rendered = missing.to_string();
    assert!(
        rendered.contains("does not offer `missing-model`"),
        "an unknown model must fail instead of falling back, got {rendered}"
    );

    let second = call_chaos(&mut mcp, json!({ "prompt": "two", "model": other_model })).await?;
    assert_ne!(structured_field(&second, "processId")?, first_id);
    assert_eq!(structured_field(&second, "content")?, "second");
    let bodies = model_request_bodies(&server).await?;
    assert_eq!(bodies.len(), 2);
    assert_eq!(bodies[1]["model"], json!("other-model"));
    Ok(())
}

/// Auto-resume cannot apply a process-level setting, so it starts a new process.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_chaos_tool_auto_resume_with_process_field_starts_new_process() {
    skip_if_no_network!();
    if let Err(err) = chaos_tool_auto_resume_with_process_field_starts_new_process().await {
        panic!("failure: {err}");
    }
}

async fn chaos_tool_auto_resume_with_process_field_starts_new_process() -> anyhow::Result<()> {
    let (mut mcp, server, _home) = resume_fixture(vec![
        create_final_assistant_message_sse_response("first")?,
        create_final_assistant_message_sse_response("second")?,
    ])
    .await?;
    let first = call_chaos(&mut mcp, json!({ "prompt": "one" })).await?;
    let first_id = structured_field(&first, "processId")?;

    let second = call_chaos(
        &mut mcp,
        json!({ "prompt": "two", "base-instructions": "Fresh base instructions." }),
    )
    .await?;
    assert_ne!(structured_field(&second, "processId")?, first_id);

    let bodies = model_request_bodies(&server).await?;
    assert_eq!(bodies.len(), 2);
    let instructions = bodies[1]["instructions"]
        .as_str()
        .context("responses request should include instructions")?;
    assert!(instructions.starts_with("Fresh base instructions."));
    Ok(())
}

/// An explicit process cannot take a process-level setting: the call fails and
/// names the fields instead of running the turn without them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_chaos_tool_explicit_resume_rejects_process_fields() {
    skip_if_no_network!();
    if let Err(err) = chaos_tool_explicit_resume_rejects_process_fields().await {
        panic!("failure: {err}");
    }
}

async fn chaos_tool_explicit_resume_rejects_process_fields() -> anyhow::Result<()> {
    let (mut mcp, server, _home) =
        resume_fixture(vec![create_final_assistant_message_sse_response("first")?]).await?;
    let first = call_chaos(&mut mcp, json!({ "prompt": "one" })).await?;
    let process_id = structured_field(&first, "processId")?;

    let rejected = call_chaos(
        &mut mcp,
        json!({
            "prompt": "two",
            "process-id": process_id,
            "provider": "mock_provider",
            "developer-instructions": "Switch gears.",
        }),
    )
    .await?;
    let rendered = rejected.to_string();
    assert!(
        rendered.contains("provider, developer-instructions")
            && rendered.contains(r#"process-id \"new\""#),
        "expected the fixed fields to be named, got {rendered}"
    );
    assert_eq!(model_request_bodies(&server).await?.len(), 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unloaded_conversation_resumes_with_its_history_and_settings() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));
    let replies = ["first", "second", "a", "b", "c", "d", "e", "last"];
    let (mut mcp, server, _home) = resume_fixture(
        replies
            .iter()
            .map(|reply| create_final_assistant_message_sse_response(reply))
            .collect::<anyhow::Result<_>>()?,
    )
    .await?;
    let first = call_chaos(&mut mcp, json!({"prompt": "remember-me"})).await?;
    let id = structured_field(&first, "processId")?;
    call_chaos(
        &mut mcp,
        json!({
            "prompt": "override",
            "process-id": id,
            "model": "other-model",
            "sandbox": "read-only",
        }),
    )
    .await?;
    for prompt in ["a", "b", "c", "d", "e"] {
        let other = call_chaos(&mut mcp, json!({"prompt": prompt, "process-id": "new"})).await?;
        assert_eq!(structured_field(&other, "content")?, prompt);
    }

    let resumed = call_chaos(&mut mcp, json!({"prompt": "again", "process-id": id})).await?;
    assert_eq!(structured_field(&resumed, "processId")?, id);
    assert_eq!(structured_field(&resumed, "content")?, "last");
    let bodies = model_request_bodies(&server).await?;
    let last = bodies.last().context("resumed request")?;
    assert_eq!(last["model"], json!("other-model"));
    let rendered = last.to_string();
    for expected in ["remember-me", "second"] {
        assert!(
            rendered.contains(expected),
            "missing {expected}: {rendered}"
        );
    }
    let (_, sandbox) = rendered
        .rsplit_once("`sandbox_mode` is ")
        .context("sandbox instructions")?;
    assert!(sandbox.starts_with("`read-only`"), "{sandbox}");
    Ok(())
}

async fn resume_fixture(
    responses: Vec<String>,
) -> anyhow::Result<(McpProcess, MockServer, TempDir)> {
    let server = create_mock_responses_server(responses).await;
    let chaos_home = TempDir::new()?;
    seed_mock_provider(chaos_home.path(), &server.uri()).await?;
    let mut mcp = McpProcess::new(chaos_home.path()).await?;
    timeout(DEFAULT_READ_TIMEOUT, mcp.initialize()).await??;
    Ok((mcp, server, chaos_home))
}

async fn call_chaos(
    mcp: &mut McpProcess,
    arguments: serde_json::Value,
) -> anyhow::Result<serde_json::Value> {
    let request_id = mcp
        .send_custom_request(
            "tools/call",
            Some(json!({ "name": "chaos", "arguments": arguments })),
        )
        .await?;
    let message = timeout(
        DEFAULT_READ_TIMEOUT,
        mcp.read_stream_until_response_or_error_message(request_id),
    )
    .await??;
    Ok(serde_json::to_value(message)?)
}

fn structured_field(message: &serde_json::Value, field: &str) -> anyhow::Result<String> {
    message["result"]["structuredContent"][field]
        .as_str()
        .map(str::to_owned)
        .with_context(|| format!("structuredContent.{field} missing from {message}"))
}

async fn model_request_bodies(server: &MockServer) -> anyhow::Result<Vec<serde_json::Value>> {
    server
        .received_requests()
        .await
        .context("mock model server should record requests")?
        .iter()
        .filter(|r| r.method == wiremock::http::Method::POST)
        .map(|r| Ok(r.body_json::<serde_json::Value>()?))
        .collect()
}
