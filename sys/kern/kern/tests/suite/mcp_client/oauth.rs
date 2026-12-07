use super::*;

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

#[expect(clippy::expect_used, reason = "test body run on a large-stack thread")]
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
        .respond_with(EchoMcpResponder)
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

#[expect(clippy::expect_used, reason = "test body run on a large-stack thread")]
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
