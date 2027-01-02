use super::*;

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
            insert_mcp_server(
                config,
                server_name,
                stdio_mcp_server_config(
                    mcp_test_server_bin,
                    Some(HashMap::from([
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
                    Vec::new(),
                ),
            );
        })
        .build(&server)
        .await?;
    let mut pids = wait_for_recorded_stdio_pids(&pid_file, 1).await?;

    start_read_only_turn(&fixture, "read the stdio MCP client identity").await?;

    let first_end = wait_for_mcp_tool_call_end(&fixture.process).await;
    let first_result = first_end
        .result
        .as_ref()
        .expect("identity tool call before refresh should succeed");
    assert_mcp_success(first_result.is_error);
    let first_identity = structured_client_identity(first_result).to_string();
    assert!(first_identity.starts_with("chaos:"));
    assert_ne!(first_identity, "configured-spoof");

    wait_for_completion(&fixture.process).await;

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

    start_read_only_turn(&fixture, "read the stdio MCP client identity again").await?;

    let second_end = wait_for_mcp_tool_call_end(&fixture.process).await;
    let second_result = second_end
        .result
        .as_ref()
        .expect("identity tool call after refresh should succeed");
    assert_mcp_success(second_result.is_error);
    assert_eq!(structured_client_identity(second_result), first_identity);

    wait_for_completion(&fixture.process).await;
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
