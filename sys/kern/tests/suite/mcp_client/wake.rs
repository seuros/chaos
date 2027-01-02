use super::*;
use chaos_kern::test_support::text_input;
use core_test_support::user_turn;

/// The whole path a long-lived agent relies on: the model asks to be woken through the tool,
/// the session goes idle, the server reports the resource updated, and a turn opens by itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial(process_env)]
async fn a_wake_subscription_opens_a_turn_when_the_server_reports_an_update() -> anyhow::Result<()>
{
    skip_if_no_network!(Ok(()));

    let server = responses::start_mock_server().await;
    let server_name = "mcp_test";
    let uri = "test://state";
    let subscribe = json!({
        "server": server_name, "uri": uri, "subscribed": true, "wake": true,
    })
    .to_string();

    mount_sse_once(
        &server,
        responses::sse(vec![
            responses::ev_response_created("resp-1"),
            responses::ev_function_call("sub-1", "set_mcp_resource_subscription", &subscribe),
            responses::ev_completed("resp-1"),
        ]),
    )
    .await;
    mount_sse_once(
        &server,
        responses::sse(vec![
            responses::ev_assistant_message("msg-1", "subscribed; waiting for the next change"),
            responses::ev_completed("resp-2"),
        ]),
    )
    .await;
    let wake_mock = mount_sse_once(
        &server,
        responses::sse(vec![
            responses::ev_assistant_message("msg-2", "woken"),
            responses::ev_completed("resp-3"),
        ]),
    )
    .await;
    let second_wake_mock = mount_sse_once(
        &server,
        responses::sse(vec![
            responses::ev_assistant_message("msg-3", "woken again"),
            responses::ev_completed("resp-4"),
        ]),
    )
    .await;

    let trigger_dir = tempdir()?;
    let trigger = trigger_dir.path().join("notify");
    let trigger_env = trigger.to_string_lossy().to_string();
    let stdio_bin = stdio_server_bin()?;
    let fixture = test_chaos()
        .with_config(move |config| {
            insert_mcp_server(
                config,
                server_name,
                mcp_server_config(
                    McpServerTransportConfig::Stdio {
                        command: stdio_bin,
                        args: Vec::new(),
                        env: Some(HashMap::from([(
                            "MCP_TEST_NOTIFY_FILE".to_string(),
                            trigger_env,
                        )])),
                        env_vars: Vec::new(),
                        cwd: None,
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
            text_input("subscribe to the state and wait"),
            fixture.cwd.path(),
            &SandboxPolicy::new_read_only_policy(),
            session_model,
        ))
        .await?;
    wait_for_event_with_timeout(
        &fixture.process,
        |ev| matches!(ev, EventMsg::TurnComplete(_)),
        Duration::from_secs(15),
    )
    .await;

    // Idle now. The server reports the resource changed; nobody types anything.
    fs::write(&trigger, "changed")?;

    wait_for_event_with_timeout(
        &fixture.process,
        |ev| matches!(ev, EventMsg::TurnComplete(_)),
        Duration::from_secs(15),
    )
    .await;
    let woken = wake_mock.single_request();
    let wake_frame = woken
        .message_input_texts("developer")
        .into_iter()
        .find(|text| text.starts_with("<mcp_wake>"))
        .expect("the wake turn opens with the wake frame");
    assert!(wake_frame.contains(uri), "{wake_frame}");

    // A burst is one wake, and the next update, a sol later, wakes the session again.
    assert_eq!(wake_mock.requests().len(), 1);
    fs::write(&trigger, "changed again")?;
    wait_for_event_with_timeout(
        &fixture.process,
        |ev| matches!(ev, EventMsg::TurnComplete(_)),
        Duration::from_secs(15),
    )
    .await;
    assert_eq!(second_wake_mock.requests().len(), 1);

    Ok(())
}
