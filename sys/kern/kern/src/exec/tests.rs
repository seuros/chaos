use super::head_tail_buffer::HeadTailBuffer;
use super::*;
use crate::chaos::Session;
use crate::chaos::TurnContext;
use crate::chaos::make_session_and_context;
use crate::exec::ExecCommandRequest;
use crate::exec::WriteStdinRequest;
use crate::protocol::ApprovalPolicy;
use crate::protocol::SandboxPolicy;
use crate::tools::context::ExecCommandToolOutput;
use std::sync::Arc;
use tokio::time::Duration;

async fn test_session_and_turn() -> (Arc<Session>, Arc<TurnContext>) {
    let (session, mut turn) = make_session_and_context().await;
    turn.approval_policy
        .set(ApprovalPolicy::Headless)
        .expect("test setup should allow updating approval policy");
    let sandbox_policy = SandboxPolicy::RootAccess;
    turn.vfs_policy = chaos_ipc::permissions::VfsPolicy::from(&sandbox_policy);
    turn.socket_policy = chaos_ipc::permissions::SocketPolicy::from(&sandbox_policy);
    session
        .permission_actor
        .register_turn(&turn)
        .await
        .expect("register root-access test turn permissions");
    (Arc::new(session), Arc::new(turn))
}

async fn exec_command(
    session: &Arc<Session>,
    turn: &Arc<TurnContext>,
    cmd: &str,
    yield_time_ms: u64,
) -> Result<ExecCommandToolOutput, ExecError> {
    let context = ExecContext::new(Arc::clone(session), Arc::clone(turn), "call".to_string());
    let process_id = session.services.exec_manager.allocate_process_id().await;

    session
        .services
        .exec_manager
        .exec_command(
            ExecCommandRequest {
                command: vec!["bash".to_string(), "-lc".to_string(), cmd.to_string()],
                process_id,
                yield_time_ms,
                max_output_tokens: None,
                workdir: None,
                network: None,
                tty: true,
                sandbox_permissions: SandboxPermissions::UseDefault,
                additional_permissions: None,
                additional_permissions_preapproved: false,
                justification: None,
                prefix_rule: None,
            },
            &context,
        )
        .await
}

#[cfg(target_os = "freebsd")]
#[tokio::test]
async fn freebsd_sandbox_without_gulag_asks_before_using_procctl_only() -> anyhow::Result<()> {
    use chaos_ipc::protocol::{EventMsg, ReviewDecision, SocketPolicy, VfsPolicy};

    if chaos_sysinfo::SandboxKind::for_platform() == chaos_sysinfo::SandboxKind::Gulag {
        return Ok(());
    }
    assert_eq!(crate::get_platform_sandbox(), SandboxType::FreeBSDCapsicum);
    let workspace = tempfile::tempdir()?;
    let marker = workspace.path().join("outcome");
    let (session, mut turn, events) = crate::chaos::make_session_and_context_with_rx().await;
    let context = Arc::get_mut(&mut turn).expect("unique test turn");
    context.approval_policy.set(ApprovalPolicy::Headless)?;
    context.cwd = workspace.path().to_path_buf();
    context.vfs_policy = VfsPolicy::default();
    context.socket_policy = SocketPolicy::Restricted;
    session.permission_actor.register_turn(&turn).await?;
    *session.active_turn.lock().await = Some(crate::state::ActiveTurn::default());

    let command = "printf ran >> outcome";
    let blocked = exec_command(&session, &turn, command, 1000).await;
    assert!(blocked.is_err());
    assert!(!marker.exists());
    Arc::get_mut(&mut turn)
        .expect("unique test turn")
        .approval_policy
        .set(ApprovalPolicy::Interactive)?;
    session.permission_actor.register_turn(&turn).await?;
    for decision in [ReviewDecision::Denied, ReviewDecision::Approved] {
        let respond = async {
            loop {
                if let EventMsg::ExecApprovalRequest(event) =
                    events.recv().await.expect("event").msg
                {
                    assert!(!marker.exists());
                    assert_eq!(event.call_id, "call");
                    assert!(event.proposed_execpolicy_amendment.is_none());
                    assert!(event.reason.as_deref().is_some_and(|reason| {
                        reason.contains("without filesystem or network restrictions")
                    }));
                    session
                        .notify_exec_approval(&event.call_id, decision.clone())
                        .await;
                    break;
                }
            }
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(exec_command(&session, &turn, command, 1000), respond)
        })
        .await?;
        if decision == ReviewDecision::Denied {
            assert!(result.is_err());
            assert!(!marker.exists());
        } else {
            let output = result?;
            assert_eq!(output.exit_code, Some(0), "{output:?}");
            assert_eq!(std::fs::read_to_string(&marker)?, "ran");
        }
    }
    let snapshot = session.permission_snapshot(&turn).await;
    assert_eq!(snapshot.vfs_policy, VfsPolicy::default());
    assert_eq!(snapshot.socket_policy, SocketPolicy::Restricted);
    Ok(())
}

async fn write_stdin(
    session: &Arc<Session>,
    process_id: i32,
    input: &str,
    yield_time_ms: u64,
) -> Result<ExecCommandToolOutput, ExecError> {
    session
        .services
        .exec_manager
        .write_stdin(WriteStdinRequest {
            process_id,
            input,
            yield_time_ms,
            max_output_tokens: None,
        })
        .await
}

#[test]
fn push_chunk_preserves_prefix_and_suffix() {
    let mut buffer = HeadTailBuffer::default();
    buffer.push_chunk(vec![b'a'; EXEC_OUTPUT_MAX_BYTES]);
    buffer.push_chunk(vec![b'b']);
    buffer.push_chunk(vec![b'c']);

    assert_eq!(buffer.retained_bytes(), EXEC_OUTPUT_MAX_BYTES);
    let snapshot = buffer.snapshot_chunks();

    let first = snapshot.first().expect("expected at least one chunk");
    assert_eq!(first.first(), Some(&b'a'));
    assert!(snapshot.iter().any(|chunk| chunk.as_slice() == b"b"));
    assert_eq!(
        snapshot
            .last()
            .expect("expected at least one chunk")
            .as_slice(),
        b"c"
    );
}

#[test]
fn head_tail_buffer_default_preserves_prefix_and_suffix() {
    let mut buffer = HeadTailBuffer::default();
    buffer.push_chunk(vec![b'a'; EXEC_OUTPUT_MAX_BYTES]);
    buffer.push_chunk(b"bc".to_vec());

    let rendered = buffer.to_bytes();
    assert_eq!(rendered.first(), Some(&b'a'));
    assert!(rendered.ends_with(b"bc"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multi_exec_sessions() -> anyhow::Result<()> {
    skip_if_sandbox!(Ok(()));

    let (session, turn) = test_session_and_turn().await;

    let shell_a = exec_command(&session, &turn, "bash -i", MIN_YIELD_TIME_MS).await?;
    let session_a = shell_a.process_id.expect("expected process id");

    write_stdin(
        &session,
        session_a,
        "export CHAOS_INTERACTIVE_SHELL_VAR=session-a-only\n",
        MIN_YIELD_TIME_MS,
    )
    .await?;

    let out_2 = exec_command(&session, &turn, "echo $CHAOS_INTERACTIVE_SHELL_VAR", 2_500).await?;
    assert!(
        out_2.process_id.is_none(),
        "short command should not report a process id if it exits quickly"
    );
    assert!(
        !out_2.truncated_output().contains("session-a-only"),
        "short command should run in a fresh shell"
    );

    let out_3 = write_stdin(
        &session,
        session_a,
        "echo $CHAOS_INTERACTIVE_SHELL_VAR; exit\n",
        2_500,
    )
    .await?;
    let output = out_3.truncated_output();
    assert!(output.lines().any(|s| s == "session-a-only"), "{output:?}");

    Ok(())
}

#[tokio::test]
async fn exec_yield_timeouts_preserve_the_process() -> anyhow::Result<()> {
    skip_if_sandbox!(Ok(()));

    let (session, turn) = test_session_and_turn().await;
    let gate = tempfile::NamedTempFile::new()?;
    // Read the gate path as data, not shell source. Only releasing the gate can
    // produce the marker; an echoed PTY input line cannot satisfy the assertion.
    let open_shell = exec_command(
        &session,
        &turn,
        r#"IFS= read -r -t 30 gate || exit 1
           while [[ -e "$gate" ]]; do
               (( SECONDS < 30 )) || exit 1
               sleep 0.02
           done
           echo exec-resumed"#,
        MIN_YIELD_TIME_MS,
    )
    .await?;
    let process_id = open_shell.process_id.expect("expected process id");

    let pending = write_stdin(
        &session,
        process_id,
        &format!("{}\n", gate.path().display()),
        MIN_YIELD_TIME_MS,
    )
    .await?;
    assert_eq!(pending.process_id, Some(process_id));
    let output = pending.truncated_output();
    assert!(!output.lines().any(|s| s == "exec-resumed"), "{output:?}");

    gate.close()?;
    let resumed = write_stdin(&session, process_id, "", MIN_EMPTY_YIELD_TIME_MS).await?;
    let output = resumed.truncated_output();
    assert!(output.lines().any(|s| s == "exec-resumed"), "{output:?}");

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exec_pause_blocks_yield_timeout() -> anyhow::Result<()> {
    let buffer = Arc::new(tokio::sync::Mutex::new(HeadTailBuffer::default()));
    let output = Arc::new(tokio::sync::Notify::new());
    let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let closed_notify = Arc::new(tokio::sync::Notify::new());
    let exited = tokio_util::sync::CancellationToken::new();
    exited.cancel();
    let (pause, receiver) = tokio::sync::watch::channel(true);
    let producer = {
        let buffer = Arc::clone(&buffer);
        let output = Arc::clone(&output);
        let closed = Arc::clone(&closed);
        let closed_notify = Arc::clone(&closed_notify);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            buffer
                .lock()
                .await
                .push_chunk("tail: 前🙂\n".as_bytes().to_vec());
            output.notify_waiters();
            closed.store(true, std::sync::atomic::Ordering::Release);
            closed_notify.notify_waiters();
            drop(pause);
        })
    };
    let tail = ExecProcessManager::collect_output_until_deadline(
        &buffer,
        &output,
        &closed,
        &closed_notify,
        &exited,
        Some(receiver),
        tokio::time::Instant::now() + Duration::from_millis(250),
    )
    .await;
    producer.await?;
    assert_eq!(tail, "tail: 前🙂\n".as_bytes());

    closed.store(false, std::sync::atomic::Ordering::Release);
    let tail = tokio::time::timeout(
        Duration::from_secs(1),
        ExecProcessManager::collect_output_until_deadline(
            &buffer,
            &output,
            &closed,
            &closed_notify,
            &exited,
            None,
            tokio::time::Instant::now() + Duration::from_secs(5),
        ),
    )
    .await?;
    assert!(tail.is_empty());

    skip_if_sandbox!(Ok(()));

    let (session, turn) = test_session_and_turn().await;
    session.set_out_of_band_elicitation_pause_state(true);

    let paused_session = Arc::clone(&session);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(2)).await;
        paused_session.set_out_of_band_elicitation_pause_state(false);
    });

    let started = tokio::time::Instant::now();
    let response = exec_command(&session, &turn, "sleep 1 && echo exec-done", 250).await?;

    assert!(
        started.elapsed() >= Duration::from_secs(2),
        "pause should block the exec yield timeout"
    );
    assert!(
        response.truncated_output().contains("exec-done"),
        "exec_command should wait for output after the pause lifts"
    );
    assert!(
        response.process_id.is_none(),
        "completed command should not leave a background process"
    );

    Ok(())
}

#[tokio::test]
#[ignore] // Ignored while we have a better way to test this.
async fn requests_with_large_timeout_are_capped() -> anyhow::Result<()> {
    let (session, turn) = test_session_and_turn().await;

    let result = exec_command(&session, &turn, "echo chaos", 120_000).await?;

    assert!(result.process_id.is_some());
    assert!(result.truncated_output().contains("chaos"));

    Ok(())
}

#[tokio::test]
#[ignore] // Ignored while we have a better way to test this.
async fn completed_commands_do_not_persist_sessions() -> anyhow::Result<()> {
    let (session, turn) = test_session_and_turn().await;
    let result = exec_command(&session, &turn, "echo chaos", 2_500).await?;

    assert!(
        result.process_id.is_some(),
        "completed command should report a process id"
    );
    assert!(result.truncated_output().contains("chaos"));

    assert!(
        session
            .services
            .exec_manager
            .process_store
            .lock()
            .await
            .processes
            .is_empty()
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reusing_completed_process_returns_unknown_process() -> anyhow::Result<()> {
    skip_if_sandbox!(Ok(()));

    let (session, turn) = test_session_and_turn().await;

    let open_shell = exec_command(&session, &turn, "bash -i", 2_500).await?;
    let process_id = open_shell.process_id.expect("expected process id");
    let exec_manager = &session.services.exec_manager;
    assert!(exec_manager.has_live_processes().await);

    write_stdin(&session, process_id, "exit\n", 2_500).await?;

    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!exec_manager.has_live_processes().await);

    let err = write_stdin(&session, process_id, "", 100)
        .await
        .expect_err("expected unknown process error");

    match err {
        ExecError::UnknownProcessId { process_id: err_id } => {
            assert_eq!(err_id, process_id, "process id should match request");
        }
        other => panic!("expected UnknownProcessId, got {other:?}"),
    }

    assert!(
        session
            .services
            .exec_manager
            .process_store
            .lock()
            .await
            .processes
            .is_empty()
    );

    Ok(())
}
