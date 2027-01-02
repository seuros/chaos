use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
#[serial(process_env)]
async fn stdio_server_round_trip() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let expected_env_value = "propagated-env";

    stdio_echo_round_trip(
        "mcp_test",
        "call-123",
        Some(HashMap::from([(
            "MCP_TEST_VALUE".to_string(),
            expected_env_value.to_string(),
        )])),
        Vec::new(),
        expected_env_value,
    )
    .await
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
            insert_mcp_server(
                config,
                server_name,
                stdio_mcp_server_config(mcp_test_test_server_bin, None, Vec::new()),
            );
        })
        .build(&server)
        .await?;

    let tools_ready_deadline = Instant::now() + Duration::from_secs(30);
    loop {
        fixture.process.submit(Op::ListMcpTools).await?;
        let tool_list = wait_for_mcp_tool_list(&fixture.process).await;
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

    start_read_only_turn(&fixture, "select the project").await?;

    wait_for_completion(&fixture.process).await;

    let first_body = first_mock.single_request().body_json();
    let first_tools = response_tool_names(&first_body);
    assert!(first_tools.contains(&select_tool_name.as_str()));
    assert!(!first_tools.contains(&project_tool_name.as_str()));

    let follow_up_body = follow_up_mock.single_request().body_json();
    let follow_up_tools = response_tool_names(&follow_up_body);
    assert!(
        follow_up_tools.contains(&project_tool_name.as_str()),
        "new MCP schema missing from the follow-up request; tools: {follow_up_tools:?}"
    );

    start_read_only_turn(&fixture, "use the selected project").await?;

    wait_for_completion(&fixture.process).await;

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
async fn stdio_server_propagates_whitelisted_env_vars() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let expected_env_value = "propagated-env-from-whitelist";
    let _guard = EnvVarGuard::set("MCP_TEST_VALUE", OsStr::new(expected_env_value));

    stdio_echo_round_trip(
        "mcp_test_whitelist",
        "call-1234",
        None,
        vec!["MCP_TEST_VALUE".to_string()],
        expected_env_value,
    )
    .await
}
