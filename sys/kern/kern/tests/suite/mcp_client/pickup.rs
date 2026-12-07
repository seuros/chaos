use super::*;

/// A login made outside the session, like `chaos mcp login` in another
/// terminal, reaches it on the next turn; rejected credentials are tried once.
#[test]
#[serial(process_env)]
fn a_login_from_elsewhere_is_picked_up_on_the_next_turn() -> anyhow::Result<()> {
    std::thread::Builder::new()
        .name("a_login_from_elsewhere_is_picked_up_on_the_next_turn".to_string())
        .stack_size(8 * 1024 * 1024)
        .spawn(|| -> anyhow::Result<()> {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()?
                .block_on(a_login_from_elsewhere_is_picked_up_on_the_next_turn_impl())
        })?
        .join()
        .map_err(|_| anyhow::anyhow!("a_login_from_elsewhere_is_picked_up panicked"))?
}

#[expect(clippy::expect_used, reason = "test body run on a large-stack thread")]
async fn a_login_from_elsewhere_is_picked_up_on_the_next_turn_impl() -> anyhow::Result<()> {
    use wiremock::matchers::header;
    use wiremock::matchers::method;
    use wiremock::matchers::path;

    let server = responses::start_mock_server().await;
    let server_name = "play";
    let tool_name = format!("mcp__{server_name}__echo");

    let mcp = wiremock::MockServer::start().await;
    wiremock::Mock::given(method("POST"))
        .and(path("/mcp"))
        .and(header("authorization", "Bearer access-good"))
        .respond_with(EchoMcpResponder)
        .with_priority(1)
        .mount(&mcp)
        .await;
    wiremock::Mock::given(method("POST"))
        .and(path("/mcp"))
        .respond_with(wiremock::ResponseTemplate::new(401))
        .with_priority(10)
        .mount(&mcp)
        .await;
    let server_url = format!("{}/mcp", mcp.uri());
    let presented = async |token: &str| {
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
    };

    let home = Arc::new(tempdir()?);
    let _chaos_home_guard = EnvVarGuard::set("CHAOS_HOME", home.path().as_os_str());
    chaos_vault::testing::isolate();
    let url = server_url.clone();
    let fixture = test_chaos()
        .with_home(home.clone())
        .with_config(move |config| {
            let mut servers = config.mcp_servers.get().clone();
            servers.insert(
                server_name.to_string(),
                McpServerConfig {
                    transport: McpServerTransportConfig::StreamableHttp {
                        url,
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
        let EventMsg::McpListToolsResponse(list) = wait_for_event_with_timeout(
            &fixture.process,
            |ev| matches!(ev, EventMsg::McpListToolsResponse(_)),
            Duration::from_secs(10),
        )
        .await
        else {
            unreachable!("event guard guarantees McpListToolsResponse");
        };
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
        let mock = mount_sse_once(
            &server,
            responses::sse(vec![
                responses::ev_assistant_message("msg", "done"),
                responses::ev_completed("resp"),
            ]),
        )
        .await;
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
