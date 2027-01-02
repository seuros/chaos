#![allow(clippy::unwrap_used, clippy::expect_used)]

use anyhow::Context;
use anyhow::Result;
use chaos_ipc::protocol::SandboxPolicy;
use chaos_test_fixtures::TEST_MODEL;
use core_test_support::assert_regex_match;
use core_test_support::insert_mcp_server;
use core_test_support::mount_function_call_then_done;
use core_test_support::responses;
use core_test_support::responses::mount_sse_once;
use core_test_support::responses::start_mock_server;
use core_test_support::skip_if_no_network;
use core_test_support::sse_final_message;
use core_test_support::sse_with_event;
use core_test_support::stdio_mcp_server_config;
use core_test_support::stdio_server_bin;
use core_test_support::test_chaos::TestChaos;
use core_test_support::test_chaos::test_chaos;
use serde_json::Value;
use serde_json::json;
use wiremock::MockServer;

async fn build_with_output_limit(server: &MockServer, limit: usize) -> Result<TestChaos> {
    test_chaos()
        .with_model(TEST_MODEL)
        .with_config(move |config| {
            config.tool_output_token_limit = Some(limit);
        })
        .build(server)
        .await
}

// Verifies that a standard tool call (shell_command) exceeding the model formatting
// limits is truncated before being sent back to the model.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tool_call_output_configured_limit_chars_type() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;

    // Use a model that exposes the shell_command tool.
    let fixture = build_with_output_limit(&server, 100_000).await?;

    let call_id = "shell-too-large";
    let command = "seq 1 100000";
    let args = serde_json::json!({
        "command": command,
        "timeout_ms": 5_000,
    });

    // First response: model tells us to run the tool; second: complete the turn.
    let mock2 = mount_function_call_then_done(&server, call_id, "shell_command", &args).await?;

    fixture
        .submit_turn_with_policy("trigger big shell output", SandboxPolicy::RootAccess)
        .await?;

    // Inspect what we sent back to the model; it should contain a truncated
    // function_call_output for the shell call.
    let output = mock2
        .single_request()
        .function_call_output_text(call_id)
        .context("function_call_output present for shell call")?;
    let output = output.replace("\r\n", "\n");

    // Expect plain text (not JSON) containing the entire shell output.
    assert!(
        serde_json::from_str::<Value>(&output).is_err(),
        "expected truncated shell output to be plain text"
    );

    assert!(
        (400000..=401000).contains(&output.len()),
        "we should be almost 100k tokens"
    );

    assert!(
        !output.contains("tokens truncated"),
        "shell output should not contain tokens truncated marker: {output}"
    );

    Ok(())
}

// Verifies that a standard tool call (shell_command) exceeding the model formatting
// limits is truncated before being sent back to the model.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tool_call_output_exceeds_limit_truncated_chars_limit() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;

    // Use a model that exposes the shell_command tool.
    let mut builder = test_chaos().with_model(TEST_MODEL);

    let fixture = builder.build(&server).await?;

    let call_id = "shell-too-large";
    let command = "seq 1 100000";
    let args = serde_json::json!({
        "command": command,
        "timeout_ms": 5_000,
    });

    // First response: model tells us to run the tool; second: complete the turn.
    let mock2 = mount_function_call_then_done(&server, call_id, "shell_command", &args).await?;

    fixture
        .submit_turn_with_policy("trigger big shell output", SandboxPolicy::RootAccess)
        .await?;

    // Inspect what we sent back to the model; it should contain a truncated
    // function_call_output for the shell call.
    let output = mock2
        .single_request()
        .function_call_output_text(call_id)
        .context("function_call_output present for shell call")?;
    let output = output.replace("\r\n", "\n");

    // Expect plain text (not JSON) containing the entire shell output.
    assert!(
        serde_json::from_str::<Value>(&output).is_err(),
        "expected truncated shell output to be plain text"
    );

    let truncated_pattern = r#"(?s)^Exit code: 0\nWall time: [0-9]+(?:\.[0-9]+)? seconds\nTotal output lines: 100000\nOutput:\n.*?…\d+ chars truncated….*$"#;

    assert_regex_match(truncated_pattern, &output);

    let len = output.len();
    assert!(
        (9_900..=10_100).contains(&len),
        "expected ~10k chars after truncation, got {len}"
    );

    Ok(())
}

// Byte-based policy should report bytes removed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn byte_policy_marker_reports_bytes() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let fixture = build_with_output_limit(&server, 50).await?; // ~200 byte cap

    let call_id = "shell-byte-marker";
    let args = json!({
        "command": "seq 1 150",
        "timeout_ms": 5_000,
    });

    let done_mock = mount_function_call_then_done(&server, call_id, "shell_command", &args).await?;

    fixture
        .submit_turn_with_policy("run the shell tool", SandboxPolicy::RootAccess)
        .await?;

    let output = done_mock
        .single_request()
        .function_call_output_text(call_id)
        .context("shell output present")?;

    let pattern = r"(?s)^Exit code: 0\nWall time: [0-9]+(?:\.[0-9]+)? seconds\nTotal output lines: 150\nOutput:\n1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n13\n14\n15\n16\n17\n18\n19.*chars truncated.*129\n130\n131\n132\n133\n134\n135\n136\n137\n138\n139\n140\n141\n142\n143\n144\n145\n146\n147\n148\n149\n150\n$";

    assert_regex_match(pattern, &output);

    Ok(())
}

// shell_command output should remain intact when the config opts into a large token budget.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shell_command_output_not_truncated_with_custom_limit() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let fixture = build_with_output_limit(&server, 50_000).await?; // ample budget

    let call_id = "shell-no-trunc";
    let args = json!({
        "command": "seq 1 1000",
        "timeout_ms": 5_000,
    });
    let expected_body: String = (1..=1000).map(|i| format!("{i}\n")).collect();

    let done_mock = mount_function_call_then_done(&server, call_id, "shell_command", &args).await?;

    fixture
        .submit_turn_with_policy(
            "run big output without truncation",
            SandboxPolicy::RootAccess,
        )
        .await?;

    let output = done_mock
        .single_request()
        .function_call_output_text(call_id)
        .context("shell output present")?;

    assert!(
        output.ends_with(&expected_body),
        "expected entire shell output when budget increased: {output}"
    );
    assert!(
        !output.contains("truncated"),
        "output should remain untruncated with ample budget"
    );

    Ok(())
}

// MCP server output should also remain intact when the config increases the token limit.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn mcp_tool_call_output_not_truncated_with_custom_limit() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;

    let call_id = "mcp_test-untruncated";
    let server_name = "mcp_test";
    let tool_name = format!("mcp__{server_name}__echo");
    let large_msg = "a".repeat(80_000);
    let args_json = serde_json::json!({ "message": large_msg });

    mount_sse_once(
        &server,
        sse_with_event(
            "resp-1",
            responses::ev_function_call(call_id, &tool_name, &args_json.to_string()),
        ),
    )
    .await;
    let mock2 = mount_sse_once(
        &server,
        sse_final_message("msg-1", "mcp_test echo tool completed.", "resp-2"),
    )
    .await;

    let mcp_test_test_server_bin = stdio_server_bin()?;

    let mut builder = test_chaos().with_config(move |config| {
        config.tool_output_token_limit = Some(50_000);
        insert_mcp_server(
            config,
            server_name,
            stdio_mcp_server_config(mcp_test_test_server_bin, None, Vec::new()),
        );
    });
    let fixture = builder.build(&server).await?;

    fixture
        .submit_turn_with_policy(
            "call the mcp_test echo tool with a very large message",
            SandboxPolicy::new_read_only_policy(),
        )
        .await?;

    let output = mock2
        .single_request()
        .function_call_output_text(call_id)
        .context("function_call_output present for mcp_test call")?;

    let expected_echo = format!("ECHOING: {large_msg}");
    let expected_output = serde_json::to_string(&json!({ "echo": expected_echo }))?;
    assert_eq!(
        output, expected_output,
        "MCP output should retain its serialized structured payload"
    );

    let parsed: Value = serde_json::from_str(&output)?;
    let echo_str = parsed["echo"]
        .as_str()
        .context("echo field should be a string in mcp_test echo output")?;
    assert_eq!(
        echo_str.len(),
        expected_echo.len(),
        "echo length should match"
    );
    assert_eq!(echo_str, expected_echo);
    assert!(
        !output.contains("truncated"),
        "output should not include truncation markers when limit is raised: {output}"
    );

    Ok(())
}
