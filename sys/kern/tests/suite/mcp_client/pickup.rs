use super::*;
use core_test_support::sse_final_message;

/// A login made outside the session, like `chaos mcp login` in another
/// terminal, reaches it on the next turn; rejected credentials are tried once.
#[test]
#[serial(process_env)]
fn a_login_from_elsewhere_is_picked_up_on_the_next_turn() -> anyhow::Result<()> {
    run_on_large_stack(
        "a_login_from_elsewhere_is_picked_up_on_the_next_turn",
        2,
        "a_login_from_elsewhere_is_picked_up panicked",
        a_login_from_elsewhere_is_picked_up_on_the_next_turn_impl,
    )
}

#[expect(clippy::expect_used, reason = "test body run on a large-stack thread")]
async fn a_login_from_elsewhere_is_picked_up_on_the_next_turn_impl() -> anyhow::Result<()> {
    let server = responses::start_mock_server().await;
    let server_name = "play";
    let tool_name = format!("mcp__{server_name}__echo");

    let mcp = wiremock::MockServer::start().await;
    mount_bearer_echo(&mcp, "Bearer access-good").await;
    let server_url = format!("{}/mcp", mcp.uri());
    let presented = async |token: &str| bearer_request_count(&mcp, token).await;

    let (home, _chaos_home_guard) = isolated_chaos_home()?;
    let url = server_url.clone();
    let fixture = streamable_http_builder(server_name, url, Duration::from_secs(5))
        .with_home(home.clone())
        .build(&server)
        .await?;

    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        fixture.process.submit(Op::ListMcpTools).await?;
        let list = wait_for_mcp_tool_list(&fixture.process).await;
        if matches!(
            list.server_statuses.get(server_name),
            Some(chaos_ipc::protocol::McpStartupStatus::Failed { .. })
        ) {
            break;
        }
        assert!(Instant::now() < deadline, "{server_name} never failed");
        sleep(Duration::from_millis(100)).await;
    }

    let turn = async |text: &str| -> anyhow::Result<Vec<String>> {
        let mock = mount_sse_once(&server, sse_final_message("msg", "done", "resp")).await;
        fixture.submit_turn(text).await?;
        let body = mock.single_request().body_json();
        Ok(response_tool_names(&body)
            .into_iter()
            .map(str::to_owned)
            .collect())
    };

    write_oauth_tokens(
        home.path(),
        server_name,
        &server_url,
        "client-1",
        "access-dead",
        "refresh-dead",
    )?;
    assert!(!turn("one").await?.contains(&tool_name));
    let tried = presented("access-dead").await;
    assert!(tried > 0, "the stored login is tried");
    assert!(!turn("two").await?.contains(&tool_name));
    assert_eq!(presented("access-dead").await, tried, "and not again");

    write_oauth_tokens(
        home.path(),
        server_name,
        &server_url,
        "client-1",
        "access-good",
        "refresh-good",
    )?;
    assert!(turn("three").await?.contains(&tool_name));
    Ok(())
}
