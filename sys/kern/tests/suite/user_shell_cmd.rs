use anyhow::Context;
use chaos_ipc::permissions::SocketPolicy;
use chaos_ipc::protocol::ApprovalPolicy;
use chaos_ipc::protocol::EventMsg;
use chaos_ipc::protocol::ExecCommandEndEvent;
use chaos_ipc::protocol::ExecCommandSource;
use chaos_ipc::protocol::ExecOutputStream;
use chaos_ipc::protocol::Op;
use chaos_ipc::protocol::SandboxPolicy;
use chaos_ipc::protocol::TurnAbortReason;
use chaos_ipc::user_input::UserInput;

use core_test_support::assert_regex_match;
use core_test_support::process::wait_for_pid_file;
use core_test_support::process::wait_for_process_exit;
use core_test_support::responses;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_function_call;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::mount_sse_once;
use core_test_support::responses::sse;
use core_test_support::responses::start_mock_server;
use core_test_support::skip_if_no_network;
use core_test_support::test_chaos::test_chaos;
use core_test_support::wait_for_event;
use core_test_support::wait_for_event_match;
use core_test_support::wait_for_event_with_timeout;
use pretty_assertions::assert_eq;
use regex_lite::escape;
use std::path::PathBuf;
use tempfile::TempDir;
use tokio::time::Duration;
use tokio::time::timeout;

#[tokio::test]
async fn user_shell_cmd_ls_and_cat_in_temp_dir() {
    // Create a temporary working directory with a known file.
    let cwd = TempDir::new().unwrap();
    let file_name = "hello.txt";
    let file_path: PathBuf = cwd.path().join(file_name);
    let contents = "hello from bang test\n";
    tokio::fs::write(&file_path, contents)
        .await
        .expect("write temp file");

    // Pin cwd to the temp dir so ls/cat operate there.
    let server = start_mock_server().await;
    let cwd_path = cwd.path().to_path_buf();
    let mut builder = test_chaos().with_config(move |config| {
        config.cwd = cwd_path;
    });
    let chaos = builder
        .build(&server)
        .await
        .expect("create new conversation")
        .process;

    // 1) shell command should list the file
    let list_cmd = "ls".to_string();
    chaos
        .submit(Op::RunUserShellCommand { command: list_cmd })
        .await
        .unwrap();
    let msg = wait_for_event(&chaos, |ev| matches!(ev, EventMsg::ExecCommandEnd(_))).await;
    let EventMsg::ExecCommandEnd(ExecCommandEndEvent {
        stdout, exit_code, ..
    }) = msg
    else {
        unreachable!()
    };
    assert_eq!(exit_code, 0);
    assert!(
        stdout.contains(file_name),
        "ls output should include {file_name}, got: {stdout:?}"
    );

    // 2) shell command should print the file contents verbatim
    let cat_cmd = format!("cat {file_name}");
    chaos
        .submit(Op::RunUserShellCommand { command: cat_cmd })
        .await
        .unwrap();
    let msg = wait_for_event(&chaos, |ev| matches!(ev, EventMsg::ExecCommandEnd(_))).await;
    let EventMsg::ExecCommandEnd(ExecCommandEndEvent {
        stdout, exit_code, ..
    }) = msg
    else {
        unreachable!()
    };
    assert_eq!(exit_code, 0);
    assert_eq!(stdout, contents);
}

#[tokio::test]
async fn user_shell_cmd_interrupt_terminates_child_process() {
    // Set up isolated config and conversation.
    let server = start_mock_server().await;
    let mut builder = test_chaos();
    let fixture = builder
        .build(&server)
        .await
        .expect("create new conversation");
    let chaos = &fixture.process;

    let cwd = TempDir::new().unwrap();
    let pid_file = cwd.path().join("child.pid");
    let sleep_cmd = format!("sleep 30 & echo $! > {}; wait", pid_file.display());
    chaos
        .submit(Op::RunUserShellCommand { command: sleep_cmd })
        .await
        .unwrap();

    let pid = wait_for_pid_file(&pid_file)
        .await
        .expect("child process should start");
    chaos.submit(Op::Interrupt).await.unwrap();

    wait_for_process_exit(&pid)
        .await
        .expect("cancellation should terminate the child process");
    let msg = wait_for_event_with_timeout(
        chaos,
        |ev| {
            matches!(
                ev,
                EventMsg::ExecCommandEnd(event)
                    if event.source == ExecCommandSource::UserShell
            )
        },
        Duration::from_secs(10),
    )
    .await;
    let EventMsg::ExecCommandEnd(event) = msg else {
        unreachable!()
    };
    assert_eq!(event.exit_code, -1);
    assert_eq!(event.stderr, "command aborted by user");

    let msg = wait_for_event_with_timeout(
        chaos,
        |ev| matches!(ev, EventMsg::TurnAborted(_)),
        Duration::from_secs(10),
    )
    .await;
    let EventMsg::TurnAborted(ev) = msg else {
        unreachable!()
    };
    assert_eq!(ev.reason, TurnAbortReason::Interrupted);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn user_shell_command_does_not_replace_active_turn() -> anyhow::Result<()> {
    let server = start_mock_server().await;
    let mut builder = test_chaos().with_model(chaos_test_fixtures::TEST_MODEL);
    let fixture = builder.build(&server).await?;

    let call_id = "active-turn-shell-call";
    let release_file = "release-model-shell";
    let args = serde_json::json!({
        "command": format!(
            "sh -c 'echo model-shell; while [ ! -f {release_file} ]; do sleep 0.02; done'"
        ),
        "timeout_ms": 10_000,
    });
    let first = sse(vec![
        ev_response_created("resp-1"),
        ev_function_call(call_id, "shell_command", &serde_json::to_string(&args)?),
        ev_completed("resp-1"),
    ]);
    let second = sse(vec![
        ev_assistant_message("msg-1", "done"),
        ev_completed("resp-2"),
    ]);
    let mock = responses::mount_sse_sequence(&server, vec![first, second]).await;

    fixture
        .process
        .submit(Op::UserTurn {
            items: vec![UserInput::Text {
                text: "run model shell command".to_string(),
                text_elements: Vec::new(),
            }],
            final_output_json_schema: None,
            cwd: fixture.cwd.path().to_path_buf(),
            approval_policy: ApprovalPolicy::Headless,
            vfs_policy: chaos_ipc::permissions::VfsPolicy::unrestricted(),
            socket_policy: chaos_ipc::permissions::SocketPolicy::Enabled,
            model: fixture.session_configured.model.clone(),
            effort: None,
            summary: None,
            service_tier: None,
            collaboration_mode: None,
            personality: None,
        })
        .await?;

    // Stdout signals that the model command is running, not merely scheduled.
    wait_for_event(&fixture.process, |ev| {
        matches!(ev, EventMsg::ExecCommandOutputDelta(event)
            if event.call_id == call_id && event.stream == ExecOutputStream::Stdout)
    })
    .await;

    let user_shell_command = "printf user-shell".to_string();
    fixture
        .process
        .submit(Op::RunUserShellCommand {
            command: user_shell_command,
        })
        .await?;

    let mut saw_replaced_abort = false;
    let mut saw_user_shell_end = false;
    let mut saw_model_shell_end = false;
    let mut saw_turn_complete = false;
    for _ in 0..200 {
        let event = timeout(Duration::from_secs(20), fixture.process.next_event())
            .await
            .context("timed out waiting for event")?
            .context("event stream ended unexpectedly")?;
        match event.msg {
            EventMsg::TurnAborted(ev) if ev.reason == TurnAbortReason::Replaced => {
                saw_replaced_abort = true;
            }
            EventMsg::ExecCommandEnd(ev) if ev.source == ExecCommandSource::UserShell => {
                assert_eq!(ev.exit_code, 0, "user shell failed: {}", ev.stderr);
                assert_eq!(ev.stdout, "user-shell");
                saw_user_shell_end = true;
                tokio::fs::write(fixture.cwd.path().join(release_file), b"").await?;
            }
            EventMsg::ExecCommandEnd(ev) if ev.call_id == call_id => {
                assert_eq!(ev.source, ExecCommandSource::Agent);
                assert!(saw_user_shell_end, "model shell ended before user shell");
                assert_eq!(ev.exit_code, 0, "model shell failed: {}", ev.stderr);
                assert_eq!(ev.stdout.trim_end(), "model-shell");
                saw_model_shell_end = true;
            }
            EventMsg::TurnComplete(_) => {
                saw_turn_complete = true;
                break;
            }
            _ => {}
        }
    }

    assert!(saw_turn_complete, "expected turn to complete");
    assert!(saw_model_shell_end, "expected model shell to finish");
    assert!(
        saw_user_shell_end,
        "expected user shell command to finish while turn was active"
    );
    assert!(
        !saw_replaced_abort,
        "user shell command should not replace the active turn"
    );

    assert_eq!(
        mock.requests().len(),
        2,
        "active turn should continue and issue the follow-up model request"
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn user_shell_command_history_is_persisted_and_shared_with_model() -> anyhow::Result<()> {
    let server = responses::start_mock_server().await;
    let mut builder = core_test_support::test_chaos::test_chaos();
    let test = builder.build(&server).await?;

    let command = r#"sh -c "printf '%s' \"${CHAOS_SANDBOX:-not-set}\"""#.to_string();

    test.process
        .submit(Op::RunUserShellCommand {
            command: command.clone(),
        })
        .await?;

    let begin_event = wait_for_event_match(&test.process, |ev| match ev {
        EventMsg::ExecCommandBegin(event) => Some(event.clone()),
        _ => None,
    })
    .await;
    assert_eq!(begin_event.source, ExecCommandSource::UserShell);
    let matches_last_arg = begin_event.command.last() == Some(&command);
    let matches_split = shlex::split(&command).is_some_and(|split| split == begin_event.command);
    assert!(
        matches_last_arg || matches_split,
        "user command begin event should include the original command; got: {:?}",
        begin_event.command
    );

    let delta_event = wait_for_event_match(&test.process, |ev| match ev {
        EventMsg::ExecCommandOutputDelta(event) => Some(event.clone()),
        _ => None,
    })
    .await;
    assert_eq!(delta_event.stream, ExecOutputStream::Stdout);
    let chunk_text =
        String::from_utf8(delta_event.chunk.clone()).expect("user command chunk is valid utf-8");
    assert_eq!(chunk_text.trim(), "not-set");

    let end_event = wait_for_event_match(&test.process, |ev| match ev {
        EventMsg::ExecCommandEnd(event) => Some(event.clone()),
        _ => None,
    })
    .await;
    assert_eq!(end_event.exit_code, 0);
    assert_eq!(end_event.stdout.trim(), "not-set");

    let _ = wait_for_event(&test.process, |ev| matches!(ev, EventMsg::TurnComplete(_))).await;

    let responses = vec![responses::sse(vec![
        responses::ev_response_created("resp-1"),
        responses::ev_assistant_message("msg-1", "done"),
        responses::ev_completed("resp-1"),
    ])];
    let mock = responses::mount_sse_sequence(&server, responses).await;

    test.submit_turn("follow-up after shell command").await?;

    let request = mock.single_request();

    let command_message = request
        .message_input_texts("user")
        .into_iter()
        .find(|text| text.contains("<user_shell_command>"))
        .expect("command message recorded in request");
    let command_message = command_message.replace("\r\n", "\n");
    let escaped_command = escape(&command);
    let expected_pattern = format!(
        r"(?m)\A<user_shell_command>\n<command>\n{escaped_command}\n</command>\n<result>\nExit code: 0\nDuration: [0-9]+(?:\.[0-9]+)? seconds\nOutput:\nnot-set\n</result>\n</user_shell_command>\z"
    );
    assert_regex_match(&expected_pattern, &command_message);

    Ok(())
}

#[tokio::test]
#[serial_test::serial(process_env)]
async fn user_shell_command_does_not_set_network_sandbox_env_var() -> anyhow::Result<()> {
    let server = responses::start_mock_server().await;
    let mut builder = core_test_support::test_chaos::test_chaos().with_config(|config| {
        config.permissions.socket_policy = SocketPolicy::Restricted;
    });
    let test = builder.build(&server).await?;

    let command =
        r#"sh -c "printf '%s' \"${CHAOS_SANDBOX_NETWORK_DISABLED:-not-set}\"""#.to_string();

    test.process
        .submit(Op::RunUserShellCommand { command })
        .await?;

    let end_event = wait_for_event_match(&test.process, |ev| match ev {
        EventMsg::ExecCommandEnd(event) if event.source == ExecCommandSource::UserShell => {
            Some(event.clone())
        }
        _ => None,
    })
    .await;
    assert_eq!(end_event.exit_code, 0);
    assert_eq!(end_event.stdout.trim(), "not-set");

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn user_shell_command_is_truncated_only_once() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;

    let mut builder = test_chaos()
        .with_model(chaos_test_fixtures::TEST_MODEL)
        .with_config(|config| {
            config.tool_output_token_limit = Some(100);
        });
    let fixture = builder.build(&server).await?;

    let call_id = "user-shell-double-truncation";
    let args = serde_json::json!({
        "command": "seq 1 2000",
        "timeout_ms": 5_000,
    });

    mount_sse_once(
        &server,
        sse(vec![
            ev_response_created("resp-1"),
            ev_function_call(call_id, "shell_command", &serde_json::to_string(&args)?),
            ev_completed("resp-1"),
        ]),
    )
    .await;
    let mock2 = mount_sse_once(
        &server,
        sse(vec![
            ev_assistant_message("msg-1", "done"),
            ev_completed("resp-2"),
        ]),
    )
    .await;

    fixture
        .submit_turn_with_policy(
            "trigger big shell_command output",
            SandboxPolicy::RootAccess,
        )
        .await?;

    let output = mock2
        .single_request()
        .function_call_output_text(call_id)
        .context("function_call_output present for shell_command call")?;

    let truncation_headers = output.matches("Total output lines:").count();

    assert_eq!(
        truncation_headers, 1,
        "shell_command output should carry only one truncation header: {output}"
    );

    Ok(())
}
