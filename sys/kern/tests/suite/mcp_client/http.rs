use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn streamable_http_tool_call_round_trip() -> anyhow::Result<()> {
    let server = responses::start_mock_server().await;

    let call_id = "call-456";
    let server_name = "mcp_test_http";
    let tool_name = format!("mcp__{server_name}__echo");

    mount_tool_call_turn(
        &server,
        call_id,
        &tool_name,
        "{\"message\":\"ping\"}",
        "mcp_test streamable http echo tool completed successfully.",
    )
    .await;

    let mcp = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path("/mcp"))
        .respond_with(EchoMcpResponder)
        .mount(&mcp)
        .await;
    let server_url = format!("{}/mcp", mcp.uri());

    let fixture = test_chaos()
        .with_config(move |config| {
            insert_mcp_server(
                config,
                server_name,
                streamable_http_server_config(server_url, Duration::from_secs(10)),
            );
        })
        .build(&server)
        .await?;

    start_read_only_turn(&fixture, "call the mcp_test streamable http echo tool").await?;

    let end = wait_for_echo_tool_call(&fixture.process, server_name).await;

    let result = end
        .result
        .as_ref()
        .expect("mcp_test echo tool should return success");
    assert_mcp_success(result.is_error);
    assert_eq!(
        result.structured_content,
        Some(json!({"echo": "ECHOING: ping"}))
    );

    wait_for_completion(&fixture.process).await;

    server.verify().await;
    Ok(())
}
