use chaos_ipc::protocol::EventMsg;
use chaos_ipc::user_input::UserInput;
use chaos_test_fixtures::TEST_MODEL;
use core_test_support::responses;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_message_item_added;
use core_test_support::responses::ev_output_text_delta;
use core_test_support::responses::ev_response_created;
use core_test_support::streaming_sse::StreamingSseChunk;
use core_test_support::streaming_sse::start_streaming_sse_server;
use core_test_support::test_chaos::TestChaos;
use core_test_support::test_chaos::test_chaos;
use core_test_support::wait_for_event;
use pretty_assertions::assert_eq;
use serde_json::Value;
use tokio::sync::oneshot;

fn ev_message_item_done(id: &str, text: &str) -> Value {
    serde_json::json!({
        "type": "response.output_item.done",
        "item": {
            "type": "message",
            "role": "assistant",
            "id": id,
            "content": [{"type": "output_text", "text": text}]
        }
    })
}

fn sse_event(event: Value) -> String {
    responses::sse(vec![event])
}

fn message_input_texts(body: &Value, role: &str) -> Vec<String> {
    body.get("input")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|item| item.get("type").and_then(Value::as_str) == Some("message"))
        .filter(|item| item.get("role").and_then(Value::as_str) == Some(role))
        .filter_map(|item| item.get("content").and_then(Value::as_array))
        .flatten()
        .filter(|span| span.get("type").and_then(Value::as_str) == Some("input_text"))
        .filter_map(|span| span.get("text").and_then(Value::as_str).map(str::to_owned))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "TODO(aibrahim): flaky"]
async fn injected_user_input_triggers_follow_up_request_with_deltas() {
    let (gate_completed_tx, gate_completed_rx) = oneshot::channel();

    let first_chunks = vec![
        StreamingSseChunk {
            gate: None,
            body: sse_event(ev_response_created("resp-1")),
        },
        StreamingSseChunk {
            gate: None,
            body: sse_event(ev_message_item_added("msg-1", "")),
        },
        StreamingSseChunk {
            gate: None,
            body: sse_event(ev_output_text_delta("first ")),
        },
        StreamingSseChunk {
            gate: None,
            body: sse_event(ev_output_text_delta("turn")),
        },
        StreamingSseChunk {
            gate: None,
            body: sse_event(ev_message_item_done("msg-1", "first turn")),
        },
        StreamingSseChunk {
            gate: Some(gate_completed_rx),
            body: sse_event(ev_completed("resp-1")),
        },
    ];

    let second_chunks = vec![
        StreamingSseChunk {
            gate: None,
            body: sse_event(ev_response_created("resp-2")),
        },
        StreamingSseChunk {
            gate: None,
            body: sse_event(ev_completed("resp-2")),
        },
    ];

    let (server, _completions) =
        start_streaming_sse_server(vec![first_chunks, second_chunks]).await;

    let chaos = test_chaos()
        .with_model(TEST_MODEL)
        .build_with_streaming_server(&server)
        .await
        .unwrap()
        .process;

    chaos
        .submit(
            chaos
                .user_turn(
                    vec![UserInput::Text {
                        text: "first prompt".into(),
                        text_elements: Vec::new(),
                    }],
                    None,
                )
                .await,
        )
        .await
        .unwrap();

    wait_for_event(&chaos, |event| {
        matches!(event, EventMsg::AgentMessageContentDelta(_))
    })
    .await;

    chaos
        .submit(
            chaos
                .user_turn(
                    vec![UserInput::Text {
                        text: "second prompt".into(),
                        text_elements: Vec::new(),
                    }],
                    None,
                )
                .await,
        )
        .await
        .unwrap();

    let _ = gate_completed_tx.send(());

    wait_for_event(&chaos, |event| matches!(event, EventMsg::TurnComplete(_))).await;

    let requests = server.requests().await;
    assert_eq!(requests.len(), 2);

    let first_body: Value = serde_json::from_slice(&requests[0]).expect("parse first request");
    let second_body: Value = serde_json::from_slice(&requests[1]).expect("parse second request");

    let first_texts = message_input_texts(&first_body, "user");
    assert!(first_texts.iter().any(|text| text == "first prompt"));
    assert!(!first_texts.iter().any(|text| text == "second prompt"));

    let second_texts = message_input_texts(&second_body, "user");
    assert!(second_texts.iter().any(|text| text == "first prompt"));
    assert!(second_texts.iter().any(|text| text == "second prompt"));

    server.shutdown().await;
}

/// Installs a global Stop hook that keeps a turn in its post-sampling
/// `Finishing` phase until the returned file exists.
async fn hold_finishing_with_stop_hook(test: &TestChaos) -> std::path::PathBuf {
    let release_path = test.cwd_path().join("release-stop-hook");
    let command = "while [ ! -f release-stop-hook ]; do sleep 0.02; done";
    let definition: chaos_ipc::hooks::HookDefinition = serde_json::from_value(serde_json::json!({
        "event": "stop",
        "command": command,
        "timeout_sec": 15,
    }))
    .expect("valid stop hook definition");
    let installation =
        chaos_kern::user_settings::installation_id(test.chaos_home_path()).expect("install id");
    chaos_kern::user_settings::open(test.chaos_home_path())
        .await
        .expect("open user settings")
        .commit_hook("hold-finishing", 0, Some(&definition), true, &installation)
        .await
        .expect("commit stop hook");
    release_path
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn user_input_submitted_during_post_sampling_finishing_is_answered_exactly_once() {
    let first_chunks = vec![
        StreamingSseChunk {
            gate: None,
            body: sse_event(ev_response_created("resp-1")),
        },
        StreamingSseChunk {
            gate: None,
            body: sse_event(ev_message_item_added("msg-1", "")),
        },
        StreamingSseChunk {
            gate: None,
            body: sse_event(ev_output_text_delta("first reply")),
        },
        StreamingSseChunk {
            gate: None,
            body: sse_event(ev_message_item_done("msg-1", "first reply")),
        },
        StreamingSseChunk {
            gate: None,
            body: sse_event(ev_completed("resp-1")),
        },
    ];

    let second_chunks = vec![
        StreamingSseChunk {
            gate: None,
            body: sse_event(ev_response_created("resp-2")),
        },
        StreamingSseChunk {
            gate: None,
            body: sse_event(ev_message_item_added("msg-2", "")),
        },
        StreamingSseChunk {
            gate: None,
            body: sse_event(ev_output_text_delta("second reply")),
        },
        StreamingSseChunk {
            gate: None,
            body: sse_event(ev_message_item_done("msg-2", "second reply")),
        },
        StreamingSseChunk {
            gate: None,
            body: sse_event(ev_completed("resp-2")),
        },
    ];

    let (server, _completions) =
        start_streaming_sse_server(vec![first_chunks, second_chunks]).await;

    let test = test_chaos()
        .with_model(TEST_MODEL)
        .build_with_streaming_server(&server)
        .await
        .unwrap();

    // Hold Turn 1 inside its post-sampling `Finishing` phase with a read-only
    // global Stop hook until the test has steered the second user message.
    let release_path = hold_finishing_with_stop_hook(&test).await;

    let first_op = test
        .process
        .user_turn(
            vec![UserInput::Text {
                text: "first prompt".into(),
                text_elements: Vec::new(),
            }],
            None,
        )
        .await;
    let first_turn = test
        .process
        .submit_or_steer(first_op)
        .await
        .expect("submit first turn");

    // Wait until ResponseEvent::Completed has already decided `!needs_follow_up`
    // and Turn 1 has entered `Finishing` (Stop hook started).
    wait_for_event(&test.process, |event| {
        matches!(event, EventMsg::HookStarted(_))
    })
    .await;

    let second_op = test
        .process
        .user_turn(
            vec![UserInput::Text {
                text: "second prompt".into(),
                text_elements: Vec::new(),
            }],
            None,
        )
        .await;
    let second_turn = test
        .process
        .submit_or_steer(second_op)
        .await
        .expect("steer second prompt during finishing");
    assert_eq!(second_turn.id, first_turn.id);

    // Release the Stop hook now that the second prompt is queued in the finishing turn.
    std::fs::write(&release_path, b"go").expect("release stop hook");

    let mut second_user_items = 0usize;
    let mut second_reply_items = 0usize;
    let mut final_message = None;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let evt = tokio::time::timeout(remaining, test.process.next_event())
            .await
            .expect("timeout waiting for TurnComplete")
            .expect("event");
        match evt.msg {
            EventMsg::TurnAborted(aborted) => {
                panic!("finishing turn must not abort when steered: {aborted:?}");
            }
            EventMsg::ItemCompleted(completed) => match completed.item {
                chaos_ipc::items::TurnItem::UserMessage(msg)
                    if msg.message() == "second prompt" =>
                {
                    second_user_items += 1;
                }
                chaos_ipc::items::TurnItem::AgentMessage(msg)
                    if msg.content.iter().any(|c| match c {
                        chaos_ipc::items::AgentMessageContent::Text { text } => {
                            text.contains("second reply")
                        }
                    }) =>
                {
                    second_reply_items += 1;
                }
                _ => {}
            },
            EventMsg::TurnComplete(done) => {
                final_message = done.last_agent_message;
                break;
            }
            _ => {}
        }
    }

    assert_eq!(second_user_items, 1, "second prompt should appear once");
    assert_eq!(
        second_reply_items, 1,
        "second prompt should be answered once"
    );
    assert_eq!(final_message.as_deref(), Some("second reply"));

    let requests = server.requests().await;
    assert_eq!(
        requests.len(),
        2,
        "expected exactly two provider requests (one per user prompt)"
    );

    let first_body: Value = serde_json::from_slice(&requests[0]).expect("parse first request");
    let second_body: Value = serde_json::from_slice(&requests[1]).expect("parse second request");

    let first_texts = message_input_texts(&first_body, "user");
    assert!(first_texts.iter().any(|text| text == "first prompt"));
    assert!(!first_texts.iter().any(|text| text == "second prompt"));

    let second_texts = message_input_texts(&second_body, "user");
    assert!(second_texts.iter().any(|text| text == "first prompt"));
    assert!(second_texts.iter().any(|text| text == "second prompt"));

    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn user_input_submitted_during_finishing_over_the_limit_is_answered_after_compaction() {
    let server = responses::start_mock_server().await;
    let test = test_chaos()
        .with_config(|config| {
            config.model_provider.name = "compatible".into();
            config.model_context_window = Some(262_144);
            config.model_auto_compact_token_limit = Some(200_000);
        })
        .build(&server)
        .await
        .expect("build");
    let reply = |id: &str, text: &str, tokens: i64| {
        responses::sse(vec![
            responses::ev_assistant_message(id, text),
            responses::ev_completed_with_tokens(id, tokens),
        ])
    };
    // The first reply is past the compaction limit and past the deferral
    // ceiling, so nothing but the steered message asks for another sample.
    let mock = responses::mount_sse_sequence(
        &server,
        vec![
            reply("resp-1", "first reply", 250_000),
            reply("resp-2", "compact summary", 10),
            reply("resp-3", "second reply", 10),
        ],
    )
    .await;
    let release_path = hold_finishing_with_stop_hook(&test).await;

    let input = |text: &str| {
        vec![UserInput::Text {
            text: text.into(),
            text_elements: Vec::new(),
        }]
    };
    let first_op = test.process.user_turn(input("first prompt"), None).await;
    let first_turn = test
        .process
        .submit_or_steer(first_op)
        .await
        .expect("submit first turn");
    wait_for_event(&test.process, |event| {
        matches!(event, EventMsg::HookStarted(_))
    })
    .await;
    let second_op = test.process.user_turn(input("second prompt"), None).await;
    let second_turn = test
        .process
        .submit_or_steer(second_op)
        .await
        .expect("steer second prompt during finishing");
    assert_eq!(second_turn.id, first_turn.id);
    std::fs::write(&release_path, b"go").expect("release stop hook");
    wait_for_event(&test.process, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    let requests = mock.requests();
    assert_eq!(requests.len(), 3, "reply, compaction, reply");
    let answered = requests[2].body_json()["input"].to_string();
    assert!(answered.contains("compact summary"), "{answered}");
    assert!(answered.contains("second prompt"), "{answered}");
    assert!(!answered.contains("first reply"), "{answered}");
}
