//! Verifies that the agent retries when the SSE stream terminates before
//! delivering a `response.completed` event.

use chaos_ipc::protocol::EventMsg;
use chaos_ipc::user_input::UserInput;
use chaos_kern::ModelProviderInfo;
use chaos_kern::WireApi;
use chaos_which::find_resource;
use core_test_support::load_sse_fixture;
use core_test_support::responses;
use core_test_support::skip_if_no_network;
use core_test_support::streaming_sse::StreamingSseChunk;
use core_test_support::streaming_sse::start_streaming_sse_server;
use core_test_support::test_chaos::TestChaos;
use core_test_support::test_chaos::test_chaos;
use core_test_support::wait_for_event;
use serde_json::json;
use std::assert_matches;
use wiremock::ResponseTemplate;

fn sse_incomplete() -> String {
    let fixture = find_resource!("fixtures/incomplete_sse.json")
        .unwrap_or_else(|err| panic!("failed to resolve incomplete_sse fixture: {err}"));
    load_sse_fixture(fixture)
}

fn output_limit(total: i64) -> serde_json::Value {
    json!({"type":"response.incomplete","response":{
        "id":"limited","incomplete_details":{"reason":"max_output_tokens"},
        "usage":{"input_tokens":total-10,"output_tokens":10,"total_tokens":total}
    }})
}

fn answer(text: &str) -> String {
    responses::sse(vec![
        responses::ev_assistant_message("message", text),
        responses::ev_completed("complete"),
    ])
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn output_limit_continues_once_from_tools_and_partial_text() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let test = test_chaos().build(&server).await?;
    let input = test.cwd.path().join("input.txt");
    std::fs::write(&input, "preserved-result")?;
    let call = |id: &str| {
        responses::ev_function_call(
            id,
            "read_file",
            &json!({"file_path":input,"limit":1}).to_string(),
        )
    };
    let mut incomplete_call = call("unfinished");
    incomplete_call["item"]["status"] = json!("incomplete");
    let first = responses::sse(vec![
        call("read-once"),
        incomplete_call,
        json!({"type":"response.output_text.delta","delta":"Here is the partial answer"}),
        output_limit(1000),
    ]);
    let mock = responses::mount_sse_sequence(
        &server,
        vec![first, responses::sse(vec![output_limit(2000)])],
    )
    .await;
    test.process
        .submit(
            test.process
                .user_turn(
                    vec![UserInput::Text {
                        text: "read the input".into(),
                        text_elements: Vec::new(),
                    }],
                    None,
                )
                .await,
        )
        .await?;
    let mut usage = 0;
    let mut errors = Vec::new();
    loop {
        match wait_for_event(&test.process, |_| true).await {
            EventMsg::TokenCount(event) => {
                if let Some(info) = event.info {
                    usage = info.total_token_usage.total_tokens;
                }
            }
            EventMsg::Error(err) => errors.push(err.message),
            EventMsg::TurnComplete(_) => break,
            _ => {}
        }
    }
    assert_matches!(
        errors.as_slice(),
        [error] if error.contains("max_output_tokens"),
        "{errors:?}"
    );
    assert_eq!(usage, 3000);
    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].inputs_of_type("function_call").len(), 1);
    assert!(
        requests[1]
            .function_call_output_text("read-once")
            .is_some_and(|output| output.contains("preserved-result"))
    );
    let input = requests[1].body_json()["input"].to_string();
    assert!(input.contains("Here is the partial answer"));
    assert!(input.contains("Continue concisely"));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn context_refusal_compacts_and_trims_before_resampling() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let test = test_chaos()
        .with_config(|config| {
            config.model_provider.name = "compatible".into();
            config.model_provider.stream_max_retries = Some(0);
        })
        .build(&server)
        .await?;
    let mock = responses::mount_response_sequence(
        &server,
        vec![
            responses::sse_response(answer("prior answer")),
            ResponseTemplate::new(400).set_body_json(json!({"error":{
                "type":"BadRequestError","code":400,"param":"input_tokens",
                "message":"This model's maximum context length is 262144 tokens. However, \
                           your prompt contains at least 262145 input tokens, which exceeds \
                           this limit even without any output tokens."
            }})),
            ResponseTemplate::new(400).set_body_json(json!({"error":{"code":"input_too_large"}})),
            responses::sse_response(answer("compact summary")),
            responses::sse_response(answer("finished")),
        ],
    )
    .await;
    test.submit_turn("old question").await?;
    test.submit_turn("current question").await?;
    let requests = mock.requests();
    assert_eq!(requests.len(), 5);
    // Compatible providers fold leading developer items into instructions.
    let sizes = requests
        .iter()
        .map(|r| r.body_json().to_string().len())
        .collect::<Vec<_>>();
    assert!(sizes[3] < sizes[2], "{sizes:?}");
    let resumed = requests[4].body_json()["input"].to_string();
    assert!(resumed.contains("current question"));
    assert!(resumed.contains("compact summary"));
    assert!(!resumed.contains("prior answer"));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_message_triggers_compaction_without_summarizing_the_new_prompt()
-> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let test = test_chaos()
        .with_config(|config| {
            config.model_provider.name = "compatible".into();
            config.model_context_window = Some(262_144);
            config.model_auto_compact_token_limit = Some(200_000);
        })
        .build(&server)
        .await?;
    let mock = responses::mount_sse_sequence(
        &server,
        vec![
            responses::sse(vec![
                responses::ev_assistant_message("prev", "previous answer"),
                responses::ev_completed_with_tokens("prev", 199_000),
            ]),
            answer("summary before new input"),
            answer("finished"),
        ],
    )
    .await;
    test.submit_turn("first question").await?;
    // Past the 249k step ceiling, so the unread compaction notice cannot hold
    // this compaction off.
    let incoming = "new question ".repeat(16_000);
    test.submit_turn(&incoming).await?;
    let requests = mock.requests();
    assert_eq!(requests.len(), 3);
    assert!(
        !requests[1].body_json()["input"]
            .to_string()
            .contains("new question")
    );
    let resumed = requests[2].body_json()["input"].to_string();
    assert!(resumed.contains("summary before new input"));
    assert!(resumed.contains(&incoming));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retries_on_early_close() {
    skip_if_no_network!();

    let incomplete_sse = sse_incomplete();
    let completed_sse = responses::sse_completed("resp_ok");

    let (server, _) = start_streaming_sse_server(vec![
        vec![StreamingSseChunk {
            gate: None,
            body: incomplete_sse,
        }],
        vec![StreamingSseChunk {
            gate: None,
            body: completed_sse,
        }],
    ])
    .await;

    // Configure retry behavior explicitly to avoid mutating process-wide
    // environment variables.

    let model_provider = ModelProviderInfo {
        name: "openai".into(),
        model_family: Default::default(),
        model_family_overrides: Default::default(),
        base_url: Some(format!("{}/v1", server.uri())),
        // Environment variable that should exist in the test environment.
        // ModelClient will return an error if the environment variable for the
        // provider is not set.
        env_key: Some("PATH".into()),
        env_key_instructions: None,
        experimental_bearer_token: None,
        wire_api: WireApi::Responses,
        query_params: None,
        http_headers: None,
        env_http_headers: None,
        // exercise retry path: first attempt yields incomplete stream, so allow 1 retry
        request_max_retries: Some(0),
        stream_max_retries: Some(1),
        stream_idle_timeout_ms: Some(2000),
        auth: Default::default(),
        supports_websockets: false,
        native_server_side_tools: vec![],
        egress: None,
    };

    let TestChaos {
        process: chaos,
        home: _home,
        cwd: _cwd,
        ..
    } = test_chaos()
        .with_config(move |config| {
            config.model_provider = model_provider;
        })
        .build_with_streaming_server(&server)
        .await
        .unwrap();

    chaos
        .submit(
            chaos
                .user_turn(
                    vec![UserInput::Text {
                        text: "hello".into(),
                        text_elements: Vec::new(),
                    }],
                    None,
                )
                .await,
        )
        .await
        .unwrap();

    // Wait until TurnComplete (should succeed after retry).
    wait_for_event(&chaos, |event| matches!(event, EventMsg::TurnComplete(_))).await;

    let requests = server.requests().await;
    assert_eq!(
        requests.len(),
        2,
        "expected retry after incomplete SSE stream"
    );

    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn early_close_after_tool_dispatch_preserves_results_without_replaying() -> anyhow::Result<()>
{
    skip_if_no_network!(Ok(()));

    let server = responses::start_mock_server().await;
    let test = test_chaos()
        .with_config(|config| {
            config.model_provider.request_max_retries = Some(0);
            config.model_provider.stream_max_retries = Some(1);
        })
        .build(&server)
        .await?;
    let input = test.cwd.path().join("sample-input.txt");
    std::fs::write(&input, "settled-tool-result")?;
    let call_id = "read-before-disconnect";
    let first = responses::sse(vec![
        responses::ev_response_created("incomplete-tool-response"),
        responses::ev_function_call(
            call_id,
            "read_file",
            &json!({"file_path": input, "limit": 1}).to_string(),
        ),
        // Intentionally omit response.completed after dispatching the tool.
    ]);
    let next = responses::sse(vec![
        responses::ev_assistant_message("next-message", "resumed"),
        responses::ev_completed("next-response"),
    ]);
    let mock = responses::mount_sse_sequence(&server, vec![first, next]).await;

    test.process
        .submit(
            test.process
                .user_turn(
                    vec![UserInput::Text {
                        text: "read the input".into(),
                        text_elements: Vec::new(),
                    }],
                    None,
                )
                .await,
        )
        .await?;
    let error = wait_for_event(&test.process, |event| matches!(event, EventMsg::Error(_))).await;
    assert_matches!(
        error,
        EventMsg::Error(error) if error.message.contains("automatic retry refused")
    );
    wait_for_event(&test.process, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    assert_eq!(mock.requests().len(), 1, "failed sample must not replay");

    test.submit_turn("continue using the recorded result")
        .await?;
    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    assert!(
        requests[1]
            .function_call_output_text(call_id)
            .is_some_and(|output| output.contains("settled-tool-result")),
        "tool output must settle into history even when the stream fails"
    );
    Ok(())
}
