use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::net::TcpListener;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use chaos_kern::ChaosAuth;
use chaos_kern::config::types::McpServerConfig;
use chaos_kern::config::types::McpServerTransportConfig;
use chaos_kern::models_manager::manager::RefreshStrategy;

use chaos_client::ChaosHttpClient;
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
use chaos_which::cargo_bin;
use core_test_support::responses;
use core_test_support::responses::mount_models_once;
use core_test_support::responses::mount_sse_once;
use core_test_support::skip_if_no_network;
use core_test_support::stdio_server_bin;
use core_test_support::test_chaos::test_chaos;
use core_test_support::wait_for_event;
use core_test_support::wait_for_event_with_timeout;
use rama::http::StatusCode;
use serde_json::Value;
use serde_json::json;
use serial_test::serial;
use tempfile::tempdir;
use tokio::process::Child;
use tokio::process::Command;
use tokio::time::Instant;
use tokio::time::sleep;

static OPENAI_PNG: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAD0AAAA9CAYAAAAeYmHpAAAE6klEQVR4Aeyau44UVxCGx1fZsmRLlm3Zoe0XcGQ5cUiCCIgJeS9CHgAhMkISQnIuGQgJEkBcxLW+nqnZ6uqqc+nuWRC7q/P3qetf9e+MtOwyX25O4Nep6JPyop++0qev9HrfgZ+F6r2DuB/vHOrt/UIkqdDHYvujOW6fO7h/CNEI+a5jc+pBR8uy0jVFsziYu5HtfSUk+Io34q921hLNctFSX0gwww+S8wce8K1LfCU+cYW4888aov8NxqvQILUPPReLOrm6zyLxa4i+6VZuFbJo8d1MOHZm+7VUtB/aIvhPWc/3SWg49JcwFLlHxuXKjtyloo+YNhuW3VS+WPBuUEMvCFKjEDVgFBQHXrnazpqiSxNZCkQ1kYiozsbm9Oz7l4i2Il7vGccGNWAc3XosDrZe/9P3ZnMmzHNEQw4smf8RQ87XEAMsC7Az0Au+dgXerfH4+sHvEc0SYGic8WBBUGqFH2gN7yDrazy7m2pbRTeRmU3+MjZmr1h6LJgPbGy23SI6GlYT0brQ71IY8Us4PNQCm+zepSbaD2BY9xCaAsD9IIj/IzFmKMSdHHonwdZATbTnYREf6/VZGER98N9yCWIvXQwXDoDdhZJoT8jwLnJXDB9w4Sb3e6nK5ndzlkTLnP3JBu4LKkbrYrU69gCVceV0JvpyuW1xlsUVngzhwMetn/XamtTORF9IO5YnWNiyeF9zCAfqR3fUW+vZZKLtgP+ts8BmQRBREAdRDhH3o8QuRh/YucNFz2BEjxbRN6LGzphfKmvP6v6QhqIQyZ8XNJ0W0X83MR1PEcJBNO2KC2Z1TW/v244scp9FwRViZxIOBF0Lctk7ZVSavdLvRlV1hz/ysUi9sr8CIcB3nvWBwA93ykTz18eAYxQ6N/K2DkPA1lv3iXCwmDUT7YkjIby9siXueIJj9H+pzSqJ9oIuJWTUgSSt4WO7o/9GGg0viR4VinNRUDoIj34xoCd6pxD3aK3zfdbnx5v1J3ZNNEJsE0sBG7N27ReDrJc4sFxz7dI/ZAbOmmiKvHBitQXpAdR6+F7v+/ol/tOouUV01EeMZQF2BoQDn6dP4XNr+j9GZEtEK1/L8pFw7bd3a53tsTa7WD+054jOFmPg1XBKPQgnqFfmFcy32ZRvjmiIIQTYFvyDxQ8nH8WIwwGwlyDjDznnilYyFr6njrlZwsKkBpO59A7OwgdzPEWRm+G+oeb7IfyNuzjEEVLrOVxJsxvxwF8kmCM6I2QYmJunz4u4TrADpfl7mlbRTWQ7VmrBzh3+C9f6Grc3YoGN9dg/SXFthpRsT6vobfXRs2VBlgBHXVMLHjDNbIZv1sZ9+X3hB09cXdH1JKViyG0+W9bWZDa/r2f9zAFR71sTzGpMSWz2iI4YssWjWo3REy1MDGjdwe5e0dFSiAC1JakBvu4/CUS8Eh6dqHdU0Or0ioY3W5ClSqDXAy7/6SRfgw8vt4I+tbvvNtFT2kVDhY5+IGb1rCqYaXNF08vSALsXCPmt0kQNqJT1p5eI1mkIV/BxCY1z85lOzeFbPBQHURkkPTlwTYK9gTVE25l84IbFFN+YJDHjdpn0gq6mrHht0dkcjbM4UL9283O5p77GN+SPW/QwVB4IUYg7Or+Kp7naR6qktP98LNF2UxWo9yObPIT9KYg+hK4i56no4rfnM0qeyFf6AwAAAP//trwR3wAAAAZJREFUAwBZ0sR75itw5gAAAABJRU5ErkJggg==";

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

async fn wait_for_recorded_stdio_pids(path: &Path, expected: usize) -> anyhow::Result<Vec<u32>> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let pids = fs::read_to_string(path)
            .ok()
            .into_iter()
            .flat_map(|contents| contents.lines().map(str::to_owned).collect::<Vec<String>>())
            .map(|line| line.parse::<u32>())
            .collect::<Result<Vec<_>, _>>()?;
        if pids.len() >= expected {
            return Ok(pids);
        }
        if Instant::now() >= deadline {
            anyhow::bail!(
                "timed out waiting for {expected} stdio server PIDs in {} (found {})",
                path.display(),
                pids.len()
            );
        }
        sleep(Duration::from_millis(50)).await;
    }
}

async fn wait_for_process_exit(pid: u32) -> anyhow::Result<()> {
    let pid = i32::try_from(pid)?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let result = unsafe { libc::kill(pid, 0) };
        if result == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            anyhow::bail!("stdio MCP server process {pid} survived its retirement deadline");
        }
        sleep(Duration::from_millis(50)).await;
    }
}

fn streamable_http_server_bin() -> anyhow::Result<Option<PathBuf>> {
    if std::env::var_os("CARGO_BIN_EXE_test_streamable_http_server").is_none() {
        eprintln!(
            "test_streamable_http_server binary not available in this cargo test run, skipping test"
        );
        return Ok(None);
    }

    match cargo_bin("test_streamable_http_server") {
        Ok(path) => Ok(Some(path)),
        Err(err) => {
            eprintln!("test_streamable_http_server binary not available, skipping test: {err}");
            Ok(None)
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
#[serial(process_env)]
async fn stdio_server_round_trip() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let server = responses::start_mock_server().await;

    let call_id = "call-123";
    let server_name = "mcp_test";
    let tool_name = format!("mcp__{server_name}__echo");

    mount_sse_once(
        &server,
        responses::sse(vec![
            responses::ev_response_created("resp-1"),
            responses::ev_function_call(call_id, &tool_name, "{\"message\":\"ping\"}"),
            responses::ev_completed("resp-1"),
        ]),
    )
    .await;
    mount_sse_once(
        &server,
        responses::sse(vec![
            responses::ev_assistant_message("msg-1", "mcp_test echo tool completed successfully."),
            responses::ev_completed("resp-2"),
        ]),
    )
    .await;

    let expected_env_value = "propagated-env";
    let mcp_test_test_server_bin = stdio_server_bin()?;

    let fixture = test_chaos()
        .with_config(move |config| {
            let mut servers = config.mcp_servers.get().clone();
            servers.insert(
                server_name.to_string(),
                McpServerConfig {
                    transport: McpServerTransportConfig::Stdio {
                        command: mcp_test_test_server_bin,
                        args: Vec::new(),
                        env: Some(HashMap::from([(
                            "MCP_TEST_VALUE".to_string(),
                            expected_env_value.to_string(),
                        )])),
                        env_vars: Vec::new(),
                        cwd: None,
                    },
                    enabled: true,
                    required: false,
                    disabled_reason: None,
                    startup_timeout_sec: Some(Duration::from_secs(10)),
                    tool_timeout_sec: None,
                    enabled_tools: None,
                    disabled_tools: None,
                    scopes: None,
                    oauth_resource: None,
                    r#type: None,
                    oauth: None,
                },
            );
            config
                .mcp_servers
                .set(servers)
                .expect("test mcp servers should accept any configuration");
        })
        .build(&server)
        .await?;
    let session_model = fixture.session_configured.model.clone();

    fixture
        .process
        .submit(Op::UserTurn {
            items: vec![UserInput::Text {
                text: "call the mcp_test echo tool".into(),
                text_elements: Vec::new(),
            }],
            final_output_json_schema: None,
            cwd: fixture.cwd.path().to_path_buf(),
            approval_policy: ApprovalPolicy::Headless,
            vfs_policy: (&SandboxPolicy::new_read_only_policy()).into(),
            socket_policy: (&SandboxPolicy::new_read_only_policy()).into(),
            model: session_model,
            effort: None,
            summary: None,
            service_tier: None,
            collaboration_mode: None,
            personality: None,
        })
        .await?;

    let begin_event = wait_for_event(&fixture.process, |ev| {
        matches!(ev, EventMsg::McpToolCallBegin(_))
    })
    .await;

    let EventMsg::McpToolCallBegin(begin) = begin_event else {
        unreachable!("event guard guarantees McpToolCallBegin");
    };
    assert_eq!(begin.invocation.server.as_deref(), Some(server_name));
    assert_eq!(begin.invocation.tool, "echo");

    let end_event = wait_for_event(&fixture.process, |ev| {
        matches!(ev, EventMsg::McpToolCallEnd(_))
    })
    .await;
    let EventMsg::McpToolCallEnd(end) = end_event else {
        unreachable!("event guard guarantees McpToolCallEnd");
    };

    let result = end
        .result
        .as_ref()
        .expect("mcp_test echo tool should return success");
    assert_mcp_success(result.is_error);
    assert_structured_echo_content(result, "ping", expected_env_value);

    wait_for_event(&fixture.process, |ev| {
        matches!(ev, EventMsg::TurnComplete(_))
    })
    .await;

    server.verify().await;

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
#[serial(process_env)]
async fn stdio_dynamic_tools_reach_immediate_follow_up_request() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let server = responses::start_mock_server().await;
    let server_name = "mcp_test";
    let select_tool_name = format!("mcp__{server_name}__select_project");
    let project_tool_name = format!("mcp__{server_name}__project_task");
    let call_id = "select-project-1";

    let first_mock = mount_sse_once(
        &server,
        responses::sse(vec![
            responses::ev_response_created("resp-1"),
            responses::ev_function_call(call_id, &select_tool_name, "{}"),
            responses::ev_completed("resp-1"),
        ]),
    )
    .await;
    let follow_up_mock = mount_sse_once(
        &server,
        responses::sse(vec![
            responses::ev_assistant_message("msg-1", "project selected"),
            responses::ev_completed("resp-2"),
        ]),
    )
    .await;
    let next_turn_mock = mount_sse_once(
        &server,
        responses::sse(vec![
            responses::ev_assistant_message("msg-2", "project tools available"),
            responses::ev_completed("resp-3"),
        ]),
    )
    .await;

    let mcp_test_test_server_bin = stdio_server_bin()?;
    let fixture = test_chaos()
        .with_config(move |config| {
            let mut servers = config.mcp_servers.get().clone();
            servers.insert(
                server_name.to_string(),
                McpServerConfig {
                    transport: McpServerTransportConfig::Stdio {
                        command: mcp_test_test_server_bin,
                        args: Vec::new(),
                        env: None,
                        env_vars: Vec::new(),
                        cwd: None,
                    },
                    enabled: true,
                    required: false,
                    disabled_reason: None,
                    startup_timeout_sec: Some(Duration::from_secs(10)),
                    tool_timeout_sec: None,
                    enabled_tools: None,
                    disabled_tools: None,
                    scopes: None,
                    oauth_resource: None,
                    r#type: None,
                    oauth: None,
                },
            );
            config
                .mcp_servers
                .set(servers)
                .expect("test mcp servers should accept any configuration");
        })
        .build(&server)
        .await?;
    let session_model = fixture.session_configured.model.clone();

    let tools_ready_deadline = Instant::now() + Duration::from_secs(30);
    loop {
        fixture.process.submit(Op::ListMcpTools).await?;
        let list_event = wait_for_event_with_timeout(
            &fixture.process,
            |ev| matches!(ev, EventMsg::McpListToolsResponse(_)),
            Duration::from_secs(10),
        )
        .await;
        let EventMsg::McpListToolsResponse(tool_list) = list_event else {
            unreachable!("event guard guarantees McpListToolsResponse");
        };
        if tool_list.tools.contains_key(&select_tool_name) {
            assert!(
                !tool_list.tools.contains_key(&project_tool_name),
                "project_task must start disabled"
            );
            break;
        }
        if Instant::now() >= tools_ready_deadline {
            panic!("timed out waiting for dynamic MCP test tools");
        }
        sleep(Duration::from_millis(200)).await;
    }

    fixture
        .process
        .submit(Op::UserTurn {
            items: vec![UserInput::Text {
                text: "select the project".into(),
                text_elements: Vec::new(),
            }],
            final_output_json_schema: None,
            cwd: fixture.cwd.path().to_path_buf(),
            approval_policy: ApprovalPolicy::Headless,
            vfs_policy: (&SandboxPolicy::new_read_only_policy()).into(),
            socket_policy: (&SandboxPolicy::new_read_only_policy()).into(),
            model: session_model.clone(),
            effort: None,
            summary: None,
            service_tier: None,
            collaboration_mode: None,
            personality: None,
        })
        .await?;

    wait_for_event(&fixture.process, |ev| {
        matches!(ev, EventMsg::TurnComplete(_))
    })
    .await;

    let first_body = first_mock.single_request().body_json();
    let first_tools = response_tool_names(&first_body);
    assert!(first_tools.contains(&select_tool_name.as_str()));
    assert!(!first_tools.contains(&project_tool_name.as_str()));

    let follow_up_body = follow_up_mock.single_request().body_json();
    let follow_up_tools = response_tool_names(&follow_up_body);
    assert!(
        follow_up_tools.contains(&project_tool_name.as_str()),
        "new MCP schema was not injected into the immediate follow-up request; tools: {follow_up_tools:?}"
    );

    fixture
        .process
        .submit(Op::UserTurn {
            items: vec![UserInput::Text {
                text: "use the selected project".into(),
                text_elements: Vec::new(),
            }],
            final_output_json_schema: None,
            cwd: fixture.cwd.path().to_path_buf(),
            approval_policy: ApprovalPolicy::Headless,
            vfs_policy: (&SandboxPolicy::new_read_only_policy()).into(),
            socket_policy: (&SandboxPolicy::new_read_only_policy()).into(),
            model: session_model,
            effort: None,
            summary: None,
            service_tier: None,
            collaboration_mode: None,
            personality: None,
        })
        .await?;

    wait_for_event(&fixture.process, |ev| {
        matches!(ev, EventMsg::TurnComplete(_))
    })
    .await;

    let next_turn_body = next_turn_mock.single_request().body_json();
    let next_turn_tools = response_tool_names(&next_turn_body);
    assert!(
        next_turn_tools.contains(&project_tool_name.as_str()),
        "new MCP schema was not preserved for the next user turn; tools: {next_turn_tools:?}"
    );

    server.verify().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
#[serial(process_env)]
async fn stdio_image_responses_round_trip() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let server = responses::start_mock_server().await;

    let call_id = "img-1";
    let server_name = "mcp_test";
    let tool_name = format!("mcp__{server_name}__image");

    // First stream: model decides to call the image tool.
    mount_sse_once(
        &server,
        responses::sse(vec![
            responses::ev_response_created("resp-1"),
            responses::ev_function_call(call_id, &tool_name, "{}"),
            responses::ev_completed("resp-1"),
        ]),
    )
    .await;
    // Second stream: after tool execution, assistant emits a message and completes.
    let final_mock = mount_sse_once(
        &server,
        responses::sse(vec![
            responses::ev_assistant_message("msg-1", "mcp_test image tool completed successfully."),
            responses::ev_completed("resp-2"),
        ]),
    )
    .await;

    // Build the stdio mcp_test server and pass the image as data URL so it can construct ImageContent.
    let mcp_test_test_server_bin = stdio_server_bin()?;

    let fixture = test_chaos()
        .with_config(move |config| {
            let mut servers = config.mcp_servers.get().clone();
            servers.insert(
                server_name.to_string(),
                McpServerConfig {
                    transport: McpServerTransportConfig::Stdio {
                        command: mcp_test_test_server_bin,
                        args: Vec::new(),
                        env: Some(HashMap::from([(
                            "MCP_TEST_IMAGE_DATA_URL".to_string(),
                            OPENAI_PNG.to_string(),
                        )])),
                        env_vars: Vec::new(),
                        cwd: None,
                    },
                    enabled: true,
                    required: false,
                    disabled_reason: None,
                    startup_timeout_sec: Some(Duration::from_secs(10)),
                    tool_timeout_sec: None,
                    enabled_tools: None,
                    disabled_tools: None,
                    scopes: None,
                    oauth_resource: None,
                    r#type: None,
                    oauth: None,
                },
            );
            config
                .mcp_servers
                .set(servers)
                .expect("test mcp servers should accept any configuration");
        })
        .build(&server)
        .await?;
    let session_model = fixture.session_configured.model.clone();

    let tools_ready_deadline = Instant::now() + Duration::from_secs(30);
    loop {
        fixture.process.submit(Op::ListMcpTools).await?;
        let list_event = wait_for_event_with_timeout(
            &fixture.process,
            |ev| matches!(ev, EventMsg::McpListToolsResponse(_)),
            Duration::from_secs(10),
        )
        .await;
        let EventMsg::McpListToolsResponse(tool_list) = list_event else {
            unreachable!("event guard guarantees McpListToolsResponse");
        };
        if tool_list.tools.contains_key(&tool_name) {
            break;
        }

        let available_tools: Vec<&str> = tool_list.tools.keys().map(String::as_str).collect();
        if Instant::now() >= tools_ready_deadline {
            panic!(
                "timed out waiting for MCP tool {tool_name} to become available; discovered tools: {available_tools:?}"
            );
        }
        sleep(Duration::from_millis(200)).await;
    }

    fixture
        .process
        .submit(Op::UserTurn {
            items: vec![UserInput::Text {
                text: "call the mcp_test image tool".into(),
                text_elements: Vec::new(),
            }],
            final_output_json_schema: None,
            cwd: fixture.cwd.path().to_path_buf(),
            approval_policy: ApprovalPolicy::Headless,
            vfs_policy: (&SandboxPolicy::new_read_only_policy()).into(),
            socket_policy: (&SandboxPolicy::new_read_only_policy()).into(),
            model: session_model,
            effort: None,
            summary: None,
            service_tier: None,
            collaboration_mode: None,
            personality: None,
        })
        .await?;

    // Wait for tool begin/end and final completion.
    let begin_event = wait_for_event(&fixture.process, |ev| {
        matches!(ev, EventMsg::McpToolCallBegin(_))
    })
    .await;
    let EventMsg::McpToolCallBegin(begin) = begin_event else {
        unreachable!("begin");
    };
    assert_eq!(
        begin,
        McpToolCallBeginEvent {
            call_id: call_id.to_string(),
            invocation: McpInvocation {
                server: Some(server_name.to_string()),
                tool: "image".to_string(),
                arguments: Some(json!({})),
            },
        },
    );

    let end_event = wait_for_event(&fixture.process, |ev| {
        matches!(ev, EventMsg::McpToolCallEnd(_))
    })
    .await;
    let EventMsg::McpToolCallEnd(end) = end_event else {
        unreachable!("end");
    };
    assert_eq!(end.call_id, call_id);
    assert_eq!(
        end.invocation,
        McpInvocation {
            server: Some(server_name.to_string()),
            tool: "image".to_string(),
            arguments: Some(json!({})),
        }
    );
    let result = end
        .result
        .expect("mcp_test image tool should return success");
    assert_mcp_success(result.is_error);
    assert_eq!(result.content.len(), 1);
    let base64_only = OPENAI_PNG
        .strip_prefix("data:image/png;base64,")
        .expect("data url prefix");
    let entry = result.content[0].as_object().expect("content object");
    assert_eq!(entry.get("type"), Some(&json!("image")));
    assert_eq!(entry.get("mimeType"), Some(&json!("image/png")));
    assert_eq!(entry.get("data"), Some(&json!(base64_only)));

    wait_for_event(&fixture.process, |ev| {
        matches!(ev, EventMsg::TurnComplete(_))
    })
    .await;

    let output_item = final_mock.single_request().function_call_output(call_id);
    assert_eq!(
        output_item,
        json!({
            "type": "function_call_output",
            "call_id": call_id,
            "output": [{
                "type": "input_image",
                "image_url": OPENAI_PNG
            }]
        })
    );
    server.verify().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
#[serial(process_env)]
async fn stdio_image_responses_are_sanitized_for_text_only_model() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let server = responses::start_mock_server().await;

    let call_id = "img-text-only-1";
    let server_name = "mcp_test";
    let tool_name = format!("mcp__{server_name}__image");
    let text_only_model_slug = "mcp_test-text-only-model";

    let models_mock = mount_models_once(
        &server,
        ModelsResponse {
            models: vec![ModelInfo {
                slug: text_only_model_slug.to_string(),
                model_family: Default::default(),
                display_name: "MCP Test Text Only".to_string(),
                description: Some("Test model without image input support".to_string()),
                default_reasoning_level: None,
                supported_reasoning_levels: vec![ReasoningEffortPreset {
                    effort: chaos_ipc::openai_models::ReasoningEffort::Medium,
                    description: "Medium".to_string(),
                }],
                shell_type: ConfigShellToolType::Default,
                visibility: ModelVisibility::List,
                supported_in_api: true,
                priority: 1,
                base_instructions: "base instructions".to_string(),
                model_messages: None,
                supports_reasoning_summaries: false,
                default_reasoning_summary: ReasoningSummary::Auto,
                support_verbosity: false,
                default_verbosity: None,
                availability_nux: None,
                apply_patch_tool_type: None,
                web_search_tool_type: Default::default(),
                truncation_policy: TruncationPolicyConfig::bytes(10_000),
                supports_parallel_tool_calls: false,
                supports_image_detail_original: false,
                context_window: Some(272_000),
                auto_compact_token_limit: None,
                effective_context_window_percent: 95,
                experimental_supported_tools: Vec::new(),
                native_server_side_tools: vec![],
                input_modalities: vec![InputModality::Text],
                used_fallback_model_metadata: false,
            }],
        },
    )
    .await;

    // First stream: model decides to call the image tool.
    mount_sse_once(
        &server,
        responses::sse(vec![
            responses::ev_response_created("resp-1"),
            responses::ev_function_call(call_id, &tool_name, "{}"),
            responses::ev_completed("resp-1"),
        ]),
    )
    .await;
    // Second stream: after tool execution, assistant emits a message and completes.
    let final_mock = mount_sse_once(
        &server,
        responses::sse(vec![
            responses::ev_assistant_message("msg-1", "mcp_test image tool completed successfully."),
            responses::ev_completed("resp-2"),
        ]),
    )
    .await;

    let mcp_test_test_server_bin = stdio_server_bin()?;

    let fixture = test_chaos()
        .with_auth(ChaosAuth::create_dummy_chatgpt_auth_for_testing())
        .with_config(move |config| {
            let mut servers = config.mcp_servers.get().clone();
            servers.insert(
                server_name.to_string(),
                McpServerConfig {
                    transport: McpServerTransportConfig::Stdio {
                        command: mcp_test_test_server_bin,
                        args: Vec::new(),
                        env: Some(HashMap::from([(
                            "MCP_TEST_IMAGE_DATA_URL".to_string(),
                            OPENAI_PNG.to_string(),
                        )])),
                        env_vars: Vec::new(),
                        cwd: None,
                    },
                    enabled: true,
                    required: false,
                    disabled_reason: None,
                    startup_timeout_sec: Some(Duration::from_secs(10)),
                    tool_timeout_sec: None,
                    enabled_tools: None,
                    disabled_tools: None,
                    scopes: None,
                    oauth_resource: None,
                    r#type: None,
                    oauth: None,
                },
            );
            config
                .mcp_servers
                .set(servers)
                .expect("test mcp servers should accept any configuration");
        })
        .build(&server)
        .await?;

    fixture
        .process_table
        .get_models_manager()
        .list_models(RefreshStrategy::Online)
        .await;
    assert_eq!(models_mock.requests().len(), 1);

    fixture
        .process
        .submit(Op::UserTurn {
            items: vec![UserInput::Text {
                text: "call the mcp_test image tool".into(),
                text_elements: Vec::new(),
            }],
            final_output_json_schema: None,
            cwd: fixture.cwd.path().to_path_buf(),
            approval_policy: ApprovalPolicy::Headless,
            vfs_policy: (&SandboxPolicy::new_read_only_policy()).into(),
            socket_policy: (&SandboxPolicy::new_read_only_policy()).into(),
            model: text_only_model_slug.to_string(),
            effort: None,
            summary: None,
            service_tier: None,
            collaboration_mode: None,
            personality: None,
        })
        .await?;

    wait_for_event(&fixture.process, |ev| {
        matches!(ev, EventMsg::McpToolCallBegin(_))
    })
    .await;
    wait_for_event(&fixture.process, |ev| {
        matches!(ev, EventMsg::McpToolCallEnd(_))
    })
    .await;
    wait_for_event(&fixture.process, |ev| {
        matches!(ev, EventMsg::TurnComplete(_))
    })
    .await;

    let output_item = final_mock.single_request().function_call_output(call_id);
    let output_text = output_item
        .get("output")
        .and_then(Value::as_str)
        .expect("function_call_output output should be a JSON string");
    let output_json: Value = serde_json::from_str(output_text)
        .expect("function_call_output output should be valid JSON");
    assert_eq!(
        output_json,
        json!([{
            "type": "text",
            "text": "<image content omitted because you do not support image input>"
        }])
    );
    server.verify().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
#[serial(process_env)]
async fn stdio_server_propagates_whitelisted_env_vars() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let server = responses::start_mock_server().await;

    let call_id = "call-1234";
    let server_name = "mcp_test_whitelist";
    let tool_name = format!("mcp__{server_name}__echo");

    mount_sse_once(
        &server,
        responses::sse(vec![
            responses::ev_response_created("resp-1"),
            responses::ev_function_call(call_id, &tool_name, "{\"message\":\"ping\"}"),
            responses::ev_completed("resp-1"),
        ]),
    )
    .await;
    mount_sse_once(
        &server,
        responses::sse(vec![
            responses::ev_assistant_message("msg-1", "mcp_test echo tool completed successfully."),
            responses::ev_completed("resp-2"),
        ]),
    )
    .await;

    let expected_env_value = "propagated-env-from-whitelist";
    let _guard = EnvVarGuard::set("MCP_TEST_VALUE", OsStr::new(expected_env_value));
    let mcp_test_test_server_bin = stdio_server_bin()?;

    let fixture = test_chaos()
        .with_config(move |config| {
            let mut servers = config.mcp_servers.get().clone();
            servers.insert(
                server_name.to_string(),
                McpServerConfig {
                    transport: McpServerTransportConfig::Stdio {
                        command: mcp_test_test_server_bin,
                        args: Vec::new(),
                        env: None,
                        env_vars: vec!["MCP_TEST_VALUE".to_string()],
                        cwd: None,
                    },
                    enabled: true,
                    required: false,
                    disabled_reason: None,
                    startup_timeout_sec: Some(Duration::from_secs(10)),
                    tool_timeout_sec: None,
                    enabled_tools: None,
                    disabled_tools: None,
                    scopes: None,
                    oauth_resource: None,
                    r#type: None,
                    oauth: None,
                },
            );
            config
                .mcp_servers
                .set(servers)
                .expect("test mcp servers should accept any configuration");
        })
        .build(&server)
        .await?;
    let session_model = fixture.session_configured.model.clone();

    fixture
        .process
        .submit(Op::UserTurn {
            items: vec![UserInput::Text {
                text: "call the mcp_test echo tool".into(),
                text_elements: Vec::new(),
            }],
            final_output_json_schema: None,
            cwd: fixture.cwd.path().to_path_buf(),
            approval_policy: ApprovalPolicy::Headless,
            vfs_policy: (&SandboxPolicy::new_read_only_policy()).into(),
            socket_policy: (&SandboxPolicy::new_read_only_policy()).into(),
            model: session_model,
            effort: None,
            summary: None,
            service_tier: None,
            collaboration_mode: None,
            personality: None,
        })
        .await?;

    let begin_event = wait_for_event(&fixture.process, |ev| {
        matches!(ev, EventMsg::McpToolCallBegin(_))
    })
    .await;

    let EventMsg::McpToolCallBegin(begin) = begin_event else {
        unreachable!("event guard guarantees McpToolCallBegin");
    };
    assert_eq!(begin.invocation.server.as_deref(), Some(server_name));
    assert_eq!(begin.invocation.tool, "echo");

    let end_event = wait_for_event(&fixture.process, |ev| {
        matches!(ev, EventMsg::McpToolCallEnd(_))
    })
    .await;
    let EventMsg::McpToolCallEnd(end) = end_event else {
        unreachable!("event guard guarantees McpToolCallEnd");
    };

    let result = end
        .result
        .as_ref()
        .expect("mcp_test echo tool should return success");
    assert_mcp_success(result.is_error);
    assert_structured_echo_content(result, "ping", expected_env_value);

    wait_for_event(&fixture.process, |ev| {
        matches!(ev, EventMsg::TurnComplete(_))
    })
    .await;

    server.verify().await;

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
#[serial(process_env)]
async fn stdio_client_identity_survives_server_refresh() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let server = responses::start_mock_server().await;
    let server_name = "mcp_test_identity";
    let tool_name = format!("mcp__{server_name}__echo");

    mount_sse_once(
        &server,
        responses::sse(vec![
            responses::ev_response_created("resp-before-refresh"),
            responses::ev_function_call(
                "call-before-refresh",
                &tool_name,
                "{\"message\":\"before refresh\"}",
            ),
            responses::ev_completed("resp-before-refresh"),
        ]),
    )
    .await;
    mount_sse_once(
        &server,
        responses::sse(vec![
            responses::ev_assistant_message("msg-before-refresh", "first identity observed"),
            responses::ev_completed("resp-before-refresh-final"),
        ]),
    )
    .await;
    mount_sse_once(
        &server,
        responses::sse(vec![
            responses::ev_response_created("resp-after-refresh"),
            responses::ev_function_call(
                "call-after-refresh",
                &tool_name,
                "{\"message\":\"after refresh\"}",
            ),
            responses::ev_completed("resp-after-refresh"),
        ]),
    )
    .await;
    mount_sse_once(
        &server,
        responses::sse(vec![
            responses::ev_assistant_message("msg-after-refresh", "second identity observed"),
            responses::ev_completed("resp-after-refresh-final"),
        ]),
    )
    .await;

    let mcp_test_server_bin = stdio_server_bin()?;
    let pid_dir = tempdir()?;
    let pid_file = pid_dir.path().join("stdio-server-pids");
    let configured_pid_file = pid_file.clone();
    let fixture = test_chaos()
        .with_config(move |config| {
            let mut servers = config.mcp_servers.get().clone();
            servers.insert(
                server_name.to_string(),
                McpServerConfig {
                    transport: McpServerTransportConfig::Stdio {
                        command: mcp_test_server_bin,
                        args: Vec::new(),
                        env: Some(HashMap::from([
                            ("MCP_TEST_INCLUDE_CLIENT_ID".to_string(), "1".to_string()),
                            (
                                "CHAOS_MCP_CLIENT_ID".to_string(),
                                "configured-spoof".to_string(),
                            ),
                            (
                                "MCP_TEST_PID_FILE".to_string(),
                                configured_pid_file.display().to_string(),
                            ),
                        ])),
                        env_vars: Vec::new(),
                        cwd: None,
                    },
                    enabled: true,
                    required: false,
                    disabled_reason: None,
                    startup_timeout_sec: Some(Duration::from_secs(10)),
                    tool_timeout_sec: None,
                    enabled_tools: None,
                    disabled_tools: None,
                    scopes: None,
                    oauth_resource: None,
                    r#type: None,
                    oauth: None,
                },
            );
            config
                .mcp_servers
                .set(servers)
                .expect("test mcp servers should accept any configuration");
        })
        .build(&server)
        .await?;
    let session_model = fixture.session_configured.model.clone();
    let mut pids = wait_for_recorded_stdio_pids(&pid_file, 1).await?;

    fixture
        .process
        .submit(Op::UserTurn {
            items: vec![UserInput::Text {
                text: "read the stdio MCP client identity".into(),
                text_elements: Vec::new(),
            }],
            final_output_json_schema: None,
            cwd: fixture.cwd.path().to_path_buf(),
            approval_policy: ApprovalPolicy::Headless,
            vfs_policy: (&SandboxPolicy::new_read_only_policy()).into(),
            socket_policy: (&SandboxPolicy::new_read_only_policy()).into(),
            model: session_model.clone(),
            effort: None,
            summary: None,
            service_tier: None,
            collaboration_mode: None,
            personality: None,
        })
        .await?;

    let first_end = wait_for_event(&fixture.process, |event| {
        matches!(event, EventMsg::McpToolCallEnd(_))
    })
    .await;
    let EventMsg::McpToolCallEnd(first_end) = first_end else {
        unreachable!("event guard guarantees McpToolCallEnd");
    };
    let first_result = first_end
        .result
        .as_ref()
        .expect("identity tool call before refresh should succeed");
    assert_mcp_success(first_result.is_error);
    let first_identity = structured_client_identity(first_result).to_string();
    assert!(first_identity.starts_with("chaos:"));
    assert_ne!(first_identity, "configured-spoof");

    wait_for_event(&fixture.process, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    for generation in 1..=3 {
        let retired_pid = *pids
            .last()
            .expect("initial stdio server PID should have been recorded");
        fixture
            .process
            .submit(Op::RefreshMcpServers {
                config: McpServerRefreshConfig {
                    mcp_servers: serde_json::to_value(fixture.config.mcp_servers.get())?,
                },
            })
            .await?;

        let refreshed = wait_for_event(&fixture.process, |event| {
            matches!(event, EventMsg::McpServersRefreshed(_))
        })
        .await;
        let EventMsg::McpServersRefreshed(refreshed) = refreshed else {
            unreachable!("event guard guarantees McpServersRefreshed");
        };
        assert!(
            refreshed.applied,
            "MCP refresh generation {generation} should be applied: {refreshed:?}"
        );

        pids = wait_for_recorded_stdio_pids(&pid_file, generation + 1).await?;
        let current_pid = *pids
            .last()
            .expect("refreshed stdio server PID should have been recorded");
        assert_ne!(
            current_pid, retired_pid,
            "refresh generation {generation} should start a new stdio server"
        );
        wait_for_process_exit(retired_pid).await?;
    }

    fixture
        .process
        .submit(Op::UserTurn {
            items: vec![UserInput::Text {
                text: "read the stdio MCP client identity again".into(),
                text_elements: Vec::new(),
            }],
            final_output_json_schema: None,
            cwd: fixture.cwd.path().to_path_buf(),
            approval_policy: ApprovalPolicy::Headless,
            vfs_policy: (&SandboxPolicy::new_read_only_policy()).into(),
            socket_policy: (&SandboxPolicy::new_read_only_policy()).into(),
            model: session_model,
            effort: None,
            summary: None,
            service_tier: None,
            collaboration_mode: None,
            personality: None,
        })
        .await?;

    let second_end = wait_for_event(&fixture.process, |event| {
        matches!(event, EventMsg::McpToolCallEnd(_))
    })
    .await;
    let EventMsg::McpToolCallEnd(second_end) = second_end else {
        unreachable!("event guard guarantees McpToolCallEnd");
    };
    let second_result = second_end
        .result
        .as_ref()
        .expect("identity tool call after refresh should succeed");
    assert_mcp_success(second_result.is_error);
    assert_eq!(structured_client_identity(second_result), first_identity);

    wait_for_event(&fixture.process, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    server.verify().await;

    let final_pid = *pids
        .last()
        .expect("final stdio server PID should have been recorded");
    fixture.process.submit(Op::Shutdown).await?;
    wait_for_event(&fixture.process, |event| {
        matches!(event, EventMsg::ShutdownComplete)
    })
    .await;
    wait_for_process_exit(final_pid).await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn streamable_http_tool_call_round_trip() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let server = responses::start_mock_server().await;

    let call_id = "call-456";
    let server_name = "mcp_test_http";
    let tool_name = format!("mcp__{server_name}__echo");

    mount_sse_once(
        &server,
        responses::sse(vec![
            responses::ev_response_created("resp-1"),
            responses::ev_function_call(call_id, &tool_name, "{\"message\":\"ping\"}"),
            responses::ev_completed("resp-1"),
        ]),
    )
    .await;
    mount_sse_once(
        &server,
        responses::sse(vec![
            responses::ev_assistant_message(
                "msg-1",
                "mcp_test streamable http echo tool completed successfully.",
            ),
            responses::ev_completed("resp-2"),
        ]),
    )
    .await;

    let expected_env_value = "propagated-env-http";
    let Some(mcp_test_http_server_bin) = streamable_http_server_bin()? else {
        return Ok(());
    };

    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    drop(listener);
    let bind_addr = format!("127.0.0.1:{port}");
    let server_url = format!("http://{bind_addr}/mcp");

    let mut http_server_child = Command::new(&mcp_test_http_server_bin)
        .kill_on_drop(true)
        .env("MCP_STREAMABLE_HTTP_BIND_ADDR", &bind_addr)
        .env("MCP_TEST_VALUE", expected_env_value)
        .spawn()?;

    wait_for_streamable_http_server(&mut http_server_child, &bind_addr, Duration::from_secs(5))
        .await?;

    let fixture = test_chaos()
        .with_config(move |config| {
            let mut servers = config.mcp_servers.get().clone();
            servers.insert(
                server_name.to_string(),
                McpServerConfig {
                    transport: McpServerTransportConfig::StreamableHttp {
                        url: server_url,
                        bearer_token: None,
                        bearer_token_env_var: None,
                        http_headers: None,
                        env_http_headers: None,
                    },
                    enabled: true,
                    required: false,
                    disabled_reason: None,
                    startup_timeout_sec: Some(Duration::from_secs(10)),
                    tool_timeout_sec: None,
                    enabled_tools: None,
                    disabled_tools: None,
                    scopes: None,
                    oauth_resource: None,
                    r#type: None,
                    oauth: None,
                },
            );
            config
                .mcp_servers
                .set(servers)
                .expect("test mcp servers should accept any configuration");
        })
        .build(&server)
        .await?;
    let session_model = fixture.session_configured.model.clone();

    fixture
        .process
        .submit(Op::UserTurn {
            items: vec![UserInput::Text {
                text: "call the mcp_test streamable http echo tool".into(),
                text_elements: Vec::new(),
            }],
            final_output_json_schema: None,
            cwd: fixture.cwd.path().to_path_buf(),
            approval_policy: ApprovalPolicy::Headless,
            vfs_policy: (&SandboxPolicy::new_read_only_policy()).into(),
            socket_policy: (&SandboxPolicy::new_read_only_policy()).into(),
            model: session_model,
            effort: None,
            summary: None,
            service_tier: None,
            collaboration_mode: None,
            personality: None,
        })
        .await?;

    let begin_event = wait_for_event(&fixture.process, |ev| {
        matches!(ev, EventMsg::McpToolCallBegin(_))
    })
    .await;

    let EventMsg::McpToolCallBegin(begin) = begin_event else {
        unreachable!("event guard guarantees McpToolCallBegin");
    };
    assert_eq!(begin.invocation.server.as_deref(), Some(server_name));
    assert_eq!(begin.invocation.tool, "echo");

    let end_event = wait_for_event(&fixture.process, |ev| {
        matches!(ev, EventMsg::McpToolCallEnd(_))
    })
    .await;
    let EventMsg::McpToolCallEnd(end) = end_event else {
        unreachable!("event guard guarantees McpToolCallEnd");
    };

    let result = end
        .result
        .as_ref()
        .expect("mcp_test echo tool should return success");
    assert_mcp_success(result.is_error);
    assert_structured_echo_content(result, "ping", expected_env_value);

    wait_for_event(&fixture.process, |ev| {
        matches!(ev, EventMsg::TurnComplete(_))
    })
    .await;

    server.verify().await;

    match http_server_child.try_wait() {
        Ok(Some(_)) => {}
        Ok(None) => {
            let _ = http_server_child.kill().await;
        }
        Err(error) => {
            eprintln!("failed to check streamable http server status: {error}");
            let _ = http_server_child.kill().await;
        }
    }
    if let Err(error) = http_server_child.wait().await {
        eprintln!("failed to await streamable http server shutdown: {error}");
    }

    Ok(())
}

/// This test stores OAuth tokens in the CHAOS_HOME vault.
/// Ideally, we wouldn't need to serialize the test but it's much more cumbersome to wire CHAOS_HOME through the code.
#[test]
#[serial(process_env)]
fn streamable_http_with_oauth_round_trip() -> anyhow::Result<()> {
    const TEST_STACK_SIZE_BYTES: usize = 8 * 1024 * 1024;

    let handle = std::thread::Builder::new()
        .name("streamable_http_with_oauth_round_trip".to_string())
        .stack_size(TEST_STACK_SIZE_BYTES)
        .spawn(|| -> anyhow::Result<()> {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()?;
            runtime.block_on(streamable_http_with_oauth_round_trip_impl())
        })?;

    match handle.join() {
        Ok(result) => result,
        Err(_) => Err(anyhow::anyhow!(
            "streamable_http_with_oauth_round_trip thread panicked"
        )),
    }
}

/// A streamable HTTP MCP server that answers only the stored bearer token.
struct BearerMcpResponder;

impl wiremock::Respond for BearerMcpResponder {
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
            _ => json!({}),
        };
        wiremock::ResponseTemplate::new(200)
            .set_body_json(json!({"jsonrpc": "2.0", "id": id, "result": result}))
    }
}

async fn streamable_http_with_oauth_round_trip_impl() -> anyhow::Result<()> {
    use wiremock::matchers::header;
    use wiremock::matchers::method;
    use wiremock::matchers::path;

    let server = responses::start_mock_server().await;
    let server_name = "mcp_test_http_oauth";
    let tool_name = format!("mcp__{server_name}__echo");
    let access_token = "stored-access-token";

    let mcp = wiremock::MockServer::start().await;
    wiremock::Mock::given(method("POST"))
        .and(path("/mcp"))
        .and(header(
            "authorization",
            format!("Bearer {access_token}").as_str(),
        ))
        .respond_with(BearerMcpResponder)
        .with_priority(1)
        .mount(&mcp)
        .await;
    wiremock::Mock::given(method("POST"))
        .respond_with(
            wiremock::ResponseTemplate::new(401)
                .insert_header("www-authenticate", r#"Bearer error="invalid_token""#),
        )
        .with_priority(10)
        .mount(&mcp)
        .await;
    let server_url = format!("{}/mcp", mcp.uri());

    let temp_home = Arc::new(tempdir()?);
    let _chaos_home_guard = EnvVarGuard::set("CHAOS_HOME", temp_home.path().as_os_str());
    chaos_vault::testing::isolate();
    write_oauth_tokens(
        temp_home.path(),
        server_name,
        &server_url,
        "test-client-id",
        access_token,
        "stored-refresh-token",
    )?;

    let fixture = test_chaos()
        .with_home(temp_home.clone())
        .with_config(move |config| {
            let mut servers = config.mcp_servers.get().clone();
            servers.insert(
                server_name.to_string(),
                McpServerConfig {
                    transport: McpServerTransportConfig::StreamableHttp {
                        url: server_url,
                        bearer_token: None,
                        bearer_token_env_var: None,
                        http_headers: None,
                        env_http_headers: None,
                    },
                    enabled: true,
                    required: false,
                    disabled_reason: None,
                    startup_timeout_sec: Some(Duration::from_secs(10)),
                    tool_timeout_sec: None,
                    enabled_tools: None,
                    disabled_tools: None,
                    scopes: None,
                    oauth_resource: None,
                    r#type: None,
                    oauth: None,
                },
            );
            config
                .mcp_servers
                .set(servers)
                .expect("test mcp servers should accept any configuration");
        })
        .build(&server)
        .await?;

    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        fixture.process.submit(Op::ListMcpTools).await?;
        let EventMsg::McpListToolsResponse(tool_list) = wait_for_event_with_timeout(
            &fixture.process,
            |ev| matches!(ev, EventMsg::McpListToolsResponse(_)),
            Duration::from_secs(10),
        )
        .await
        else {
            unreachable!("event guard guarantees McpListToolsResponse");
        };
        if tool_list.tools.contains_key(&tool_name) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the stored OAuth token never authorized {server_name}; tools: {:?}",
            tool_list.tools.keys().collect::<Vec<_>>()
        );
        sleep(Duration::from_millis(200)).await;
    }

    let authorized = mcp
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|request| {
            request
                .headers
                .get("authorization")
                .is_some_and(|value| value == format!("Bearer {access_token}").as_str())
        })
        .count();
    assert!(authorized >= 2, "initialize and tools/list carry the token");
    Ok(())
}

async fn wait_for_streamable_http_server(
    server_child: &mut Child,
    address: &str,
    timeout: Duration,
) -> anyhow::Result<()> {
    let deadline = Instant::now() + timeout;
    let metadata_url = format!("http://{address}/.well-known/oauth-authorization-server/mcp");
    let client = ChaosHttpClient::default_client();
    loop {
        if let Some(status) = server_child.try_wait()? {
            return Err(anyhow::anyhow!(
                "streamable HTTP server exited early with status {status}"
            ));
        }

        let remaining = deadline.saturating_duration_since(Instant::now());

        if remaining.is_zero() {
            return Err(anyhow::anyhow!(
                "timed out waiting for streamable HTTP server metadata at {metadata_url}: deadline reached"
            ));
        }

        match tokio::time::timeout(remaining, client.get(&metadata_url).send()).await {
            Ok(Ok(response)) if response.status() == StatusCode::OK => return Ok(()),
            Ok(Ok(response)) => {
                if Instant::now() >= deadline {
                    return Err(anyhow::anyhow!(
                        "timed out waiting for streamable HTTP server metadata at {metadata_url}: HTTP {}",
                        response.status()
                    ));
                }
            }
            Ok(Err(error)) => {
                if Instant::now() >= deadline {
                    return Err(anyhow::anyhow!(
                        "timed out waiting for streamable HTTP server metadata at {metadata_url}: {error}"
                    ));
                }
            }
            Err(_) => {
                return Err(anyhow::anyhow!(
                    "timed out waiting for streamable HTTP server metadata at {metadata_url}: request timed out"
                ));
            }
        }

        sleep(Duration::from_millis(50)).await;
    }
}

/// After an operator login completes, a session already running picks up
/// the server's tools without restarting.
#[test]
#[serial(process_env)]
fn operator_login_reaches_a_running_session() -> anyhow::Result<()> {
    std::thread::Builder::new()
        .name("operator_login_reaches_a_running_session".to_string())
        .stack_size(8 * 1024 * 1024)
        .spawn(|| -> anyhow::Result<()> {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()?
                .block_on(operator_login_reaches_a_running_session_impl())
        })?
        .join()
        .map_err(|_| anyhow::anyhow!("operator_login_reaches_a_running_session panicked"))?
}

async fn tool_listed(fixture: &core_test_support::test_chaos::TestChaos, tool: &str) -> bool {
    let Ok(()) = fixture.process.submit(Op::ListMcpTools).await.map(|_| ()) else {
        return false;
    };
    let EventMsg::McpListToolsResponse(list) = wait_for_event_with_timeout(
        &fixture.process,
        |ev| matches!(ev, EventMsg::McpListToolsResponse(_)),
        Duration::from_secs(10),
    )
    .await
    else {
        unreachable!("event guard guarantees McpListToolsResponse");
    };
    list.tools.contains_key(tool)
}

async fn operator_login_reaches_a_running_session_impl() -> anyhow::Result<()> {
    use wiremock::matchers::header;
    use wiremock::matchers::method;
    use wiremock::matchers::path;

    let server = responses::start_mock_server().await;
    let server_name = "play";
    let tool_name = format!("mcp__{server_name}__echo");

    let mcp = wiremock::MockServer::start().await;
    let origin = mcp.uri();
    let server_url = format!("{origin}/mcp");
    let json_route = |route: &str, body: Value| {
        wiremock::Mock::given(method(if route.starts_with("/.well-known") {
            "GET"
        } else {
            "POST"
        }))
        .and(path(route))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(body))
    };
    json_route(
        "/.well-known/oauth-protected-resource/mcp",
        json!({"resource": server_url, "authorization_servers": [origin]}),
    )
    .mount(&mcp)
    .await;
    json_route(
        "/.well-known/oauth-authorization-server",
        json!({
            "issuer": origin,
            "authorization_endpoint": format!("{origin}/authorize"),
            "token_endpoint": format!("{origin}/token"),
            "registration_endpoint": format!("{origin}/register"),
            "code_challenge_methods_supported": ["S256"],
        }),
    )
    .mount(&mcp)
    .await;
    json_route("/register", json!({"client_id": "client-1"}))
        .mount(&mcp)
        .await;
    json_route(
        "/token",
        json!({"access_token": "access-1", "expires_in": 3600}),
    )
    .mount(&mcp)
    .await;
    wiremock::Mock::given(method("POST"))
        .and(path("/mcp"))
        .and(header("authorization", "Bearer access-1"))
        .respond_with(BearerMcpResponder)
        .with_priority(1)
        .mount(&mcp)
        .await;
    wiremock::Mock::given(method("POST"))
        .and(path("/mcp"))
        .respond_with(wiremock::ResponseTemplate::new(401))
        .with_priority(10)
        .mount(&mcp)
        .await;

    let home = Arc::new(tempdir()?);
    let _chaos_home_guard = EnvVarGuard::set("CHAOS_HOME", home.path().as_os_str());
    chaos_vault::testing::isolate();
    chaos_kern::test_support::bootstrap_sqlite(home.path())?;
    let config = McpServerConfig {
        transport: McpServerTransportConfig::StreamableHttp {
            url: server_url.clone(),
            bearer_token: None,
            bearer_token_env_var: None,
            http_headers: None,
            env_http_headers: None,
        },
        enabled: true,
        required: false,
        disabled_reason: None,
        startup_timeout_sec: Some(Duration::from_secs(5)),
        tool_timeout_sec: None,
        enabled_tools: None,
        disabled_tools: None,
        scopes: None,
        oauth_resource: None,
        r#type: None,
        oauth: None,
    };
    chaos_kern::config::upsert_global_mcp_server(home.path(), server_name, &config).await?;
    let fixture = test_chaos()
        .with_home(home.clone())
        .with_config(move |session| {
            let mut servers = session.mcp_servers.get().clone();
            servers.insert(server_name.to_string(), config);
            session
                .mcp_servers
                .set(servers)
                .expect("test mcp servers should accept any configuration");
        })
        .build(&server)
        .await?;
    assert!(
        !tool_listed(&fixture, &tool_name).await,
        "nobody is logged in yet"
    );

    let logins = chaos_kern::mcp_admin::Logins::new(home.path().to_path_buf(), None, None);
    let login = logins.start(server_name, None, "op:test").await?;
    let params: HashMap<String, String> = url::Url::parse(&login.authorization_url)?
        .query_pairs()
        .into_owned()
        .collect();
    let status = logins
        .complete(
            &login.login_id,
            &format!(
                "{}?code=c&state={}",
                params["redirect_uri"], params["state"]
            ),
        )
        .await?;
    assert_eq!(status.state, chaos_kern::mcp_admin::LoginState::Succeeded);

    let deadline = Instant::now() + Duration::from_secs(15);
    while !tool_listed(&fixture, &tool_name).await {
        assert!(
            Instant::now() < deadline,
            "the running session never reconnected {server_name}"
        );
        sleep(Duration::from_millis(200)).await;
    }
    Ok(())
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

use chaos_kern::test_support::EnvVarGuard;
