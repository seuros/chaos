use super::*;

/// This test stores OAuth tokens in the CHAOS_HOME vault.
/// Ideally, we wouldn't need to serialize the test but it's much more cumbersome to wire CHAOS_HOME through the code.
#[test]
#[serial(process_env)]
fn streamable_http_with_oauth_round_trip() -> anyhow::Result<()> {
    run_on_large_stack(
        "streamable_http_with_oauth_round_trip",
        1,
        "streamable_http_with_oauth_round_trip thread panicked",
        streamable_http_with_oauth_round_trip_impl,
    )
}

#[expect(clippy::expect_used, reason = "test body run on a large-stack thread")]
async fn streamable_http_with_oauth_round_trip_impl() -> anyhow::Result<()> {
    use wiremock::matchers::method;

    let server = responses::start_mock_server().await;
    let server_name = "mcp_test_http_oauth";
    let tool_name = format!("mcp__{server_name}__echo");
    let access_token = "stored-access-token";

    let mcp = wiremock::MockServer::start().await;
    mount_authorized_echo(&mcp, format!("Bearer {access_token}").as_str()).await;
    wiremock::Mock::given(method("POST"))
        .respond_with(
            wiremock::ResponseTemplate::new(401)
                .insert_header("www-authenticate", r#"Bearer error="invalid_token""#),
        )
        .with_priority(10)
        .mount(&mcp)
        .await;
    let server_url = format!("{}/mcp", mcp.uri());

    let (temp_home, _chaos_home_guard) = isolated_chaos_home()?;
    write_oauth_tokens(
        temp_home.path(),
        server_name,
        &server_url,
        "test-client-id",
        access_token,
        "stored-refresh-token",
    )?;

    let fixture = streamable_http_builder(server_name, server_url, Duration::from_secs(10))
        .with_home(temp_home.clone())
        .build(&server)
        .await?;

    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        fixture.process.submit(Op::ListMcpTools).await?;
        let tool_list = wait_for_mcp_tool_list(&fixture.process).await;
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

    let authorized = bearer_request_count(&mcp, access_token).await;
    assert!(authorized >= 2, "initialize and tools/list carry the token");
    Ok(())
}

/// After an operator login completes, a session already running picks up
/// the server's tools without restarting.
#[test]
#[serial(process_env)]
fn operator_login_reaches_a_running_session() -> anyhow::Result<()> {
    run_on_large_stack(
        "operator_login_reaches_a_running_session",
        2,
        "operator_login_reaches_a_running_session panicked",
        operator_login_reaches_a_running_session_impl,
    )
}

async fn tool_listed(fixture: &core_test_support::test_chaos::TestChaos, tool: &str) -> bool {
    let Ok(()) = fixture.process.submit(Op::ListMcpTools).await.map(|_| ()) else {
        return false;
    };
    let list = wait_for_mcp_tool_list(&fixture.process).await;
    list.tools.contains_key(tool)
}

#[expect(clippy::expect_used, reason = "test body run on a large-stack thread")]
async fn operator_login_reaches_a_running_session_impl() -> anyhow::Result<()> {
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
    mount_bearer_echo(&mcp, "Bearer access-1").await;

    let (home, _chaos_home_guard) = isolated_chaos_home()?;
    chaos_kern::test_support::bootstrap_sqlite(home.path())?;
    let config = streamable_http_server_config(server_url.clone(), Duration::from_secs(5));
    chaos_kern::config::upsert_global_mcp_server(home.path(), server_name, &config).await?;
    let fixture = test_chaos()
        .with_home(home.clone())
        .with_config(move |session| insert_mcp_server(session, server_name, config))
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
