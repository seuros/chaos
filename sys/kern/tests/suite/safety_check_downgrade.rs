use anyhow::Result;
use chaos_ipc::models::ContentItem;
use chaos_ipc::models::ResponseItem;
use chaos_ipc::protocol::ApprovalPolicy;
use chaos_ipc::protocol::EventMsg;
use chaos_ipc::protocol::ModelRerouteReason;
use chaos_ipc::protocol::Op;
use chaos_ipc::user_input::UserInput;
use core_test_support::responses::mount_response_once;
use core_test_support::responses::sse;
use core_test_support::responses::sse_completed;
use core_test_support::responses::sse_response;
use core_test_support::responses::start_mock_server;
use core_test_support::skip_if_no_network;
use core_test_support::test_chaos::test_chaos;
use core_test_support::wait_for_event;
use pretty_assertions::assert_eq;

const SERVER_MODEL: &str = "gpt-5.4";
const REQUESTED_MODEL: &str = "gpt-5.3-codex";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn openai_model_header_mismatch_emits_warning_event_and_warning_item() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let response =
        sse_response(sse_completed("resp-1")).insert_header("OpenAI-Model", SERVER_MODEL);
    let _mock = mount_response_once(&server, response).await;

    let mut builder = test_chaos().with_model(REQUESTED_MODEL);
    let test = builder.build(&server).await?;

    test.process
        .submit(Op::UserTurn {
            items: vec![UserInput::Text {
                text: "trigger safety check".to_string(),
                text_elements: Vec::new(),
            }],
            final_output_json_schema: None,
            cwd: test.cwd_path().to_path_buf(),
            approval_policy: ApprovalPolicy::Headless,
            vfs_policy: chaos_ipc::permissions::VfsPolicy::unrestricted(),
            socket_policy: chaos_ipc::permissions::SocketPolicy::Enabled,
            model: REQUESTED_MODEL.to_string(),
            effort: test.config.model_reasoning_effort,
            summary: None,
            service_tier: None,
            collaboration_mode: None,
            personality: None,
        })
        .await?;

    let reroute = wait_for_event(&test.process, |event| {
        matches!(event, EventMsg::ModelReroute(_))
    })
    .await;
    let EventMsg::ModelReroute(reroute) = reroute else {
        panic!("expected model reroute event");
    };
    assert_eq!(reroute.from_model, REQUESTED_MODEL);
    assert_eq!(reroute.to_model, SERVER_MODEL);
    assert_eq!(reroute.reason, ModelRerouteReason::VendorDeclinedSelection);

    let warning =
        wait_for_event(&test.process, |event| matches!(event, EventMsg::Warning(_))).await;
    let EventMsg::Warning(warning) = warning else {
        panic!("expected warning event");
    };
    assert!(warning.message.contains(REQUESTED_MODEL));
    assert!(warning.message.contains(SERVER_MODEL));

    let warning_item = wait_for_event(&test.process, |event| {
        matches!(
            event,
            EventMsg::RawResponseItem(raw)
                if matches!(
                    &raw.item,
                    ResponseItem::Message { content, .. }
                        if content.iter().any(|item| matches!(
                            item,
                            ContentItem::InputText { text } if text.starts_with("Warning: ")
                        ))
                )
        )
    })
    .await;
    let EventMsg::RawResponseItem(raw) = warning_item else {
        panic!("expected raw response item event");
    };
    let ResponseItem::Message { role, content, .. } = raw.item else {
        panic!("expected warning to be recorded as a message item");
    };
    assert_eq!(role, "system");
    let warning_text = content.iter().find_map(|item| match item {
        ContentItem::InputText { text } => Some(text.as_str()),
        _ => None,
    });
    let warning_text = warning_text.expect("warning message should include input_text content");
    assert!(warning_text.contains(REQUESTED_MODEL));
    // The provider chose that name, so it must not reach the model as system text.
    assert!(!warning_text.contains(SERVER_MODEL));

    let _ = wait_for_event(&test.process, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn response_model_field_mismatch_emits_warning_when_header_matches_requested() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let response = sse_response(sse(vec![
        serde_json::json!({
            "type": "response.created",
            "response": {
                "id": "resp-1",
                "headers": {
                    "OpenAI-Model": SERVER_MODEL
                }
            }
        }),
        core_test_support::responses::ev_completed("resp-1"),
    ]))
    .insert_header("OpenAI-Model", REQUESTED_MODEL);
    let _mock = mount_response_once(&server, response).await;

    let mut builder = test_chaos().with_model(REQUESTED_MODEL);
    let test = builder.build(&server).await?;

    test.process
        .submit(Op::UserTurn {
            items: vec![UserInput::Text {
                text: "trigger response model check".to_string(),
                text_elements: Vec::new(),
            }],
            final_output_json_schema: None,
            cwd: test.cwd_path().to_path_buf(),
            approval_policy: ApprovalPolicy::Headless,
            vfs_policy: chaos_ipc::permissions::VfsPolicy::unrestricted(),
            socket_policy: chaos_ipc::permissions::SocketPolicy::Enabled,
            model: REQUESTED_MODEL.to_string(),
            effort: test.config.model_reasoning_effort,
            summary: None,
            service_tier: None,
            collaboration_mode: None,
            personality: None,
        })
        .await?;

    let reroute = wait_for_event(&test.process, |event| {
        matches!(event, EventMsg::ModelReroute(_))
    })
    .await;
    let EventMsg::ModelReroute(reroute) = reroute else {
        panic!("expected model reroute event");
    };
    assert_eq!(reroute.from_model, REQUESTED_MODEL);
    assert_eq!(reroute.to_model, SERVER_MODEL);
    assert_eq!(reroute.reason, ModelRerouteReason::VendorDeclinedSelection);

    let warning = wait_for_event(&test.process, |event| {
        matches!(
            event,
            EventMsg::Warning(warning)
                if warning
                    .message
                    .contains("did not honor your model selection")
        )
    })
    .await;
    let EventMsg::Warning(warning) = warning else {
        panic!("expected warning event");
    };
    assert!(warning.message.contains(REQUESTED_MODEL));
    assert!(warning.message.contains(SERVER_MODEL));

    let _ = wait_for_event(&test.process, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn openai_model_header_casing_only_mismatch_does_not_warn() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let requested_header = REQUESTED_MODEL.to_ascii_uppercase();
    let response = sse_response(sse_completed("resp-1"))
        .insert_header("OpenAI-Model", requested_header.as_str());
    let _mock = mount_response_once(&server, response).await;

    let mut builder = test_chaos().with_model(REQUESTED_MODEL);
    let test = builder.build(&server).await?;

    test.process
        .submit(Op::UserTurn {
            items: vec![UserInput::Text {
                text: "trigger casing check".to_string(),
                text_elements: Vec::new(),
            }],
            final_output_json_schema: None,
            cwd: test.cwd_path().to_path_buf(),
            approval_policy: ApprovalPolicy::Headless,
            vfs_policy: chaos_ipc::permissions::VfsPolicy::unrestricted(),
            socket_policy: chaos_ipc::permissions::SocketPolicy::Enabled,
            model: REQUESTED_MODEL.to_string(),
            effort: test.config.model_reasoning_effort,
            summary: None,
            service_tier: None,
            collaboration_mode: None,
            personality: None,
        })
        .await?;

    let mut reroute_count = 0;
    let mut warning_count = 0;
    loop {
        let event = wait_for_event(&test.process, |_| true).await;
        match event {
            EventMsg::ModelReroute(_) => reroute_count += 1,
            EventMsg::Warning(warning)
                if warning
                    .message
                    .contains("flagged for potentially high-risk cyber activity") =>
            {
                warning_count += 1;
            }
            EventMsg::TurnComplete(_) => break,
            _ => {}
        }
    }

    assert_eq!(reroute_count, 0);
    assert_eq!(warning_count, 0);

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn openai_model_header_mismatch_rollback_drops_user_turn_not_warning() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let first_body = sse(vec![
        core_test_support::responses::ev_response_created("resp-1"),
        core_test_support::responses::ev_assistant_message("msg-1", "reply from rerouted model"),
        core_test_support::responses::ev_completed("resp-1"),
    ]);
    let first_response = sse_response(first_body).insert_header("OpenAI-Model", SERVER_MODEL);
    let _first_mock = mount_response_once(&server, first_response).await;
    let second_mock = mount_response_once(&server, sse_response(sse_completed("resp-2"))).await;

    let mut builder = test_chaos().with_model(REQUESTED_MODEL);
    let test = builder.build(&server).await?;

    test.process
        .submit(Op::UserTurn {
            items: vec![UserInput::Text {
                text: "trigger reroute then rollback".to_string(),
                text_elements: Vec::new(),
            }],
            final_output_json_schema: None,
            cwd: test.cwd_path().to_path_buf(),
            approval_policy: ApprovalPolicy::Headless,
            vfs_policy: chaos_ipc::permissions::VfsPolicy::unrestricted(),
            socket_policy: chaos_ipc::permissions::SocketPolicy::Enabled,
            model: REQUESTED_MODEL.to_string(),
            effort: test.config.model_reasoning_effort,
            summary: None,
            service_tier: None,
            collaboration_mode: None,
            personality: None,
        })
        .await?;
    let _ = wait_for_event(&test.process, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    test.process
        .submit(Op::ProcessRollback { num_turns: 1 })
        .await?;
    let _ = wait_for_event(&test.process, |event| {
        matches!(event, EventMsg::ProcessRolledBack(_))
    })
    .await;

    test.process
        .submit(Op::UserTurn {
            items: vec![UserInput::Text {
                text: "after rollback".to_string(),
                text_elements: Vec::new(),
            }],
            final_output_json_schema: None,
            cwd: test.cwd_path().to_path_buf(),
            approval_policy: ApprovalPolicy::Headless,
            vfs_policy: chaos_ipc::permissions::VfsPolicy::unrestricted(),
            socket_policy: chaos_ipc::permissions::SocketPolicy::Enabled,
            model: REQUESTED_MODEL.to_string(),
            effort: test.config.model_reasoning_effort,
            summary: None,
            service_tier: None,
            collaboration_mode: None,
            personality: None,
        })
        .await?;
    let _ = wait_for_event(&test.process, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    let second_request = second_mock.single_request();
    let user_texts = second_request.message_input_texts("user");
    assert!(
        !user_texts
            .iter()
            .any(|text| text == "trigger reroute then rollback"),
        "rollback should remove the rolled-back user turn instead of stopping at the model warning: {user_texts:?}"
    );
    assert!(
        user_texts.iter().any(|text| text == "after rollback"),
        "expected post-rollback user prompt in second request: {user_texts:?}"
    );
    assert!(
        !second_request.body_contains_text("Upstream rerouted"),
        "rollback should remove the reroute warning with the rolled-back turn"
    );
    assert!(
        !second_request.body_contains_text("reply from rerouted model"),
        "rollback should remove the rolled-back assistant reply"
    );

    Ok(())
}
