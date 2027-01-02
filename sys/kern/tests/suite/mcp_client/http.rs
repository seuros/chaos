use super::*;
use chaos_kern::test_support::text_input;
use core_test_support::user_turn;
use core_test_support::wait_for_completion;

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn streamable_http_tool_call_round_trip() -> anyhow::Result<()> {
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
                mcp_server_config(
                    McpServerTransportConfig::StreamableHttp {
                        url: server_url,
                        bearer_token: None,
                        bearer_token_env_var: None,
                        http_headers: None,
                        env_http_headers: None,
                    },
                    Duration::from_secs(10),
                ),
            );
        })
        .build(&server)
        .await?;
    let session_model = fixture.session_configured.model.clone();

    fixture
        .process
        .submit(user_turn(
            text_input("call the mcp_test streamable http echo tool"),
            fixture.cwd.path(),
            &SandboxPolicy::new_read_only_policy(),
            session_model,
        ))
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
    assert_eq!(
        result.structured_content,
        Some(json!({"echo": "ECHOING: ping"}))
    );

    wait_for_completion(&fixture.process).await;

    server.verify().await;
    Ok(())
}
