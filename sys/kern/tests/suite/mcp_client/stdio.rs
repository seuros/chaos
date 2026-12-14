use super::*;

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
        "new MCP schema missing from the follow-up request; tools: {follow_up_tools:?}"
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
