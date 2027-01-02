use super::*;

async fn process_with_submission_loop(
    sess: &Arc<Session>,
    tc: &TurnContext,
    rx_event: async_channel::Receiver<Event>,
    capacity: usize,
) -> crate::Process {
    let (tx_sub, rx_sub) = async_channel::bounded(capacity);
    let handle = tokio::spawn(crate::chaos::submission_loop::submission_loop(
        sess.clone(),
        sess.get_config().await,
        rx_sub,
    ));
    crate::Process::new(
        Chaos {
            tracks_submissions: true,
            tx_sub,
            rx_event,
            agent_status: sess.agent_status.subscribe(),
            session: sess.clone(),
            session_loop_termination: session_loop_termination_from_handle(handle),
        },
        sess.services.file_watcher.register_config(&tc.config),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[test_log::test]
async fn abort_regular_task_emits_turn_aborted_only() {
    let (sess, tc, rx) = make_session_and_context_with_rx().await;
    spawn_never_ending_task(&sess, &tc, text_input("hello"), false).await;

    sess.abort_all_tasks(TurnAbortReason::Interrupted).await;

    // Interrupts persist a model-visible `<turn_aborted>` marker into history, but there is no
    // separate client-visible event for that marker (only `EventMsg::TurnAborted`).
    let evt = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
        .await
        .expect("timeout waiting for event")
        .expect("event");
    match evt.msg {
        EventMsg::TurnAborted(e) => assert_eq!(TurnAbortReason::Interrupted, e.reason),
        other => panic!("unexpected event: {other:?}"),
    }
    // No extra events should be emitted after an abort.
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn abort_gracefully_emits_turn_aborted_only() {
    let (sess, tc, rx) = make_session_and_context_with_rx().await;
    spawn_never_ending_task(&sess, &tc, text_input("hello"), true).await;

    sess.abort_all_tasks(TurnAbortReason::Interrupted).await;

    // Even if tasks handle cancellation gracefully, interrupts still result in `TurnAborted`
    // being the only client-visible signal.
    let evt = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
        .await
        .expect("timeout waiting for event")
        .expect("event");
    match evt.msg {
        EventMsg::TurnAborted(e) => assert_eq!(TurnAbortReason::Interrupted, e.reason),
        other => panic!("unexpected event: {other:?}"),
    }
    // No extra events should be emitted after an abort.
    assert!(rx.try_recv().is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn task_finish_emits_turn_item_lifecycle_for_leftover_pending_user_input() {
    let (sess, tc, rx) = make_session_and_context_with_rx().await;
    spawn_never_ending_task(&sess, &tc, text_input("hello"), false).await;

    while rx.try_recv().is_ok() {}

    sess.inject_response_items(vec![ResponseInputItem::Message {
        role: "user".to_string(),
        content: vec![ContentItem::InputText {
            text: "late pending input".to_string(),
        }],
    }])
    .await
    .expect("inject pending input into active turn");

    sess.on_task_finished(Arc::clone(&tc), None).await;

    let history = sess.clone_history().await;
    let expected = user_msg("late pending input");
    assert!(
        history.raw_items().iter().any(|item| item == &expected),
        "expected pending input to be persisted into history on turn completion"
    );

    let first = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
        .await
        .expect("expected raw response item event")
        .expect("channel open");
    std::assert_matches!(first.msg, EventMsg::RawResponseItem(_));

    let second = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
        .await
        .expect("expected item started event")
        .expect("channel open");
    std::assert_matches!(
        second.msg,
        EventMsg::ItemStarted(ItemStartedEvent {
            item: TurnItem::UserMessage(UserMessageItem { content, .. }),
            ..
        }) if content == text_input("late pending input")
    );

    let third = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
        .await
        .expect("expected item completed event")
        .expect("channel open");
    std::assert_matches!(
        third.msg,
        EventMsg::ItemCompleted(ItemCompletedEvent {
            item: TurnItem::UserMessage(UserMessageItem { content, .. }),
            ..
        }) if content == text_input("late pending input")
    );

    let fourth = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
        .await
        .expect("expected turn complete event")
        .expect("channel open");
    std::assert_matches!(
        fourth.msg,
        EventMsg::TurnComplete(TurnCompleteEvent {
            turn_id,
            last_agent_message: None,
        }) if turn_id == tc.sub_id
    );
}

#[tokio::test]
async fn steer_input_requires_active_turn() {
    let (sess, _tc, _rx) = make_session_and_context_with_rx().await;
    let input = text_input("steer");

    let err = sess
        .steer_input(input, None)
        .await
        .expect_err("steering without active turn should fail");

    std::assert_matches!(err, SteerInputError::NoActiveTurn(_));
}

#[tokio::test]
async fn steer_input_enforces_expected_turn_id() {
    let (sess, tc, _rx) = make_session_and_context_with_rx().await;
    spawn_never_ending_task(&sess, &tc, text_input("hello"), false).await;

    let steer_input = text_input("steer");
    let err = sess
        .steer_input(steer_input, Some("different-turn-id"))
        .await
        .expect_err("mismatched expected turn id should fail");

    match err {
        SteerInputError::ExpectedTurnMismatch { expected, actual } => {
            assert_eq!(
                (expected, actual),
                ("different-turn-id".to_string(), tc.sub_id.clone())
            );
        }
        other => panic!("unexpected error: {other:?}"),
    }
}

#[tokio::test]
async fn steer_input_rejects_local_audio_without_queueing_error_text() {
    let (sess, tc, _rx) = make_session_and_context_with_rx().await;
    spawn_never_ending_task(&sess, &tc, text_input("hello"), false).await;

    let steer_input = vec![
        UserInput::Text {
            text: "listen to this".to_string(),
            text_elements: Vec::new(),
        },
        UserInput::LocalAudio {
            path: std::path::PathBuf::from("/nonexistent/clip.wav"),
        },
    ];
    let err = sess
        .steer_input(steer_input, None)
        .await
        .expect_err("steering with local audio should be rejected");
    std::assert_matches!(err, SteerInputError::UnsupportedInput(_));
    assert!(
        sess.get_pending_input().await.is_empty(),
        "rejected audio steer must not inject anything into pending input"
    );
}

#[tokio::test]
async fn steer_input_returns_active_turn_id() {
    let (sess, tc, _rx) = make_session_and_context_with_rx().await;
    spawn_never_ending_task(&sess, &tc, text_input("hello"), false).await;

    let steer_input = text_input("steer");
    let turn_id = sess
        .steer_input(steer_input, Some(&tc.sub_id))
        .await
        .expect("steering with matching expected turn id should succeed");

    assert_eq!(turn_id, tc.sub_id);
    assert!(sess.has_deliverable_input().await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn abort_review_task_emits_exited_then_aborted_and_records_history() {
    let (sess, tc, rx) = make_session_and_context_with_rx().await;
    let input = text_input("start review");
    sess.spawn_task(Arc::clone(&tc), input, ReviewTask::new())
        .await;

    sess.abort_all_tasks(TurnAbortReason::Interrupted).await;

    // Aborting a review task should exit review mode before surfacing the abort to the client.
    // We scan for these events (rather than relying on fixed ordering) since unrelated events
    // may interleave.
    let mut exited_review_mode_idx = None;
    let mut turn_aborted_idx = None;
    let mut idx = 0usize;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let evt = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("timeout waiting for event")
            .expect("event");
        let event_idx = idx;
        idx = idx.saturating_add(1);
        match evt.msg {
            EventMsg::ExitedReviewMode(ev) => {
                assert!(ev.review_output.is_none());
                exited_review_mode_idx = Some(event_idx);
            }
            EventMsg::TurnAborted(ev) => {
                assert_eq!(TurnAbortReason::Interrupted, ev.reason);
                turn_aborted_idx = Some(event_idx);
                break;
            }
            _ => {}
        }
    }
    assert!(
        exited_review_mode_idx.is_some(),
        "expected ExitedReviewMode after abort"
    );
    assert!(
        turn_aborted_idx.is_some(),
        "expected TurnAborted after abort"
    );
    assert!(
        exited_review_mode_idx.unwrap() < turn_aborted_idx.unwrap(),
        "expected ExitedReviewMode before TurnAborted"
    );

    let history = sess.clone_history().await;
    // The `<turn_aborted>` marker is silent in the event stream, so verify it is still
    // recorded in history for the model.
    assert!(
        history.raw_items().iter().any(|item| {
            let ResponseItem::Message { role, content, .. } = item else {
                return false;
            };
            if role != "user" {
                return false;
            }
            content.iter().any(|content_item| {
                let ContentItem::InputText { text } = content_item else {
                    return false;
                };
                text.contains(crate::contextual_user_message::TURN_ABORTED_OPEN_TAG)
            })
        }),
        "expected a model-visible turn aborted marker in history after interrupt"
    );
}

#[tokio::test]
async fn fatal_tool_error_stops_turn_and_reports_error() {
    let (session, turn_context, _rx) = make_session_and_context_with_rx().await;
    let tools = {
        session
            .services
            .mcp_registry
            .current_manager()
            .list_all_tools()
            .await
    };
    let app_tools = Some(tools.clone());
    let router = ToolRouter::from_config(
        &turn_context.tools_config,
        crate::tools::router::ToolRouterParams {
            mcp_tools: Some(
                tools
                    .into_iter()
                    .map(|(name, tool)| (name, tool.tool))
                    .collect(),
            ),
            app_tools,
            dynamic_tools: turn_context.dynamic_tools.as_slice(),
            catalog_tools: vec![],
            halluacinate: None,
            plan_mode: false,
            tool_groups: None,
        },
    );
    let item = ResponseItem::CustomToolCall {
        id: None,
        status: None,
        call_id: "call-1".to_string(),
        name: "shell".to_string(),
        input: "{}".to_string(),
    };

    let call = ToolRouter::build_tool_call(session.as_ref(), item.clone())
        .await
        .expect("build tool call")
        .expect("tool call present");
    let tracker = Arc::new(tokio::sync::Mutex::new(TurnDiffTracker::new()));
    let err = router
        .dispatch_tool_call(
            Arc::clone(&session),
            Arc::clone(&turn_context),
            tracker,
            call,
            ToolCallSource::Direct,
        )
        .await
        .expect_err("expected fatal error");

    match err {
        FunctionCallError::Fatal(message) => {
            assert_eq!(message, "tool shell invoked with incompatible payload");
        }
        other => panic!("expected FunctionCallError::Fatal, got {other:?}"),
    }
}

#[tokio::test]
async fn cancellation_after_admission_before_poll_interrupts_only_accepted_turns() {
    let (session, tc, rx_event) = make_session_and_context_with_rx().await;
    let (tx_sub, rx) = async_channel::bounded(1);
    let registration = session.services.file_watcher.register_config(&tc.config);
    let process = crate::Process::new(
        Chaos {
            tracks_submissions: false,
            tx_sub,
            rx_event,
            agent_status: session.agent_status.subscribe(),
            session,
            session_loop_termination: crate::chaos::completed_session_loop_termination(),
        },
        registration,
    );
    for accepted in [false, true] {
        let op = process.user_turn(Vec::new(), None).await;
        let mut request = Box::pin(process.submit_new_turn(op, None));
        assert!(futures::poll!(&mut request).is_pending());
        let submitted = rx.recv().await.expect("queued");
        let reply = submitted.admission.expect("admission").reply;
        let result = if accepted {
            Ok(crate::TurnSubmission::new(submitted.sub.id).0)
        } else {
            Err(crate::error::ChaosErr::InvalidRequest("busy".into()))
        };
        reply.send(result).expect("waiting");
        drop(request);
        if accepted {
            assert_eq!(rx.try_recv().expect("cancellation").sub.op, Op::Interrupt);
        } else {
            assert!(rx.is_empty());
        }
    }
}

#[tokio::test]
async fn submit_new_turn_rejects_overlap_without_erroring_the_running_agent() {
    let (sess, tc, rx) = make_session_and_context_with_rx().await;
    let process = process_with_submission_loop(&sess, &tc, rx, 1).await;
    spawn_never_ending_task(&sess, &tc, Vec::new(), true).await;
    sess.agent_status.send_replace(AgentStatus::Running);
    let mut op = process.user_turn(text_input("fresh"), None).await;
    let Op::UserTurn { cwd, .. } = &mut op else {
        unreachable!("session configuration builds a user turn");
    };
    let cwd_before = cwd.clone();
    cwd.push("elsewhere");

    std::assert_matches!(
        process.submit_new_turn(op, None).await,
        Err(crate::error::ChaosErr::InvalidRequest(message)) if message.contains("already running")
    );
    assert_eq!(process.agent_status().await, AgentStatus::Running);
    assert!(process.chaos.rx_event.is_empty());
    assert!(sess.get_pending_input().await.is_empty());
    assert_eq!(process.config_snapshot().await.cwd, cwd_before);
    let steer = process.user_turn(text_input("steer"), None).await;
    assert_eq!(
        process.submit_or_steer(steer).await.expect("steer").id,
        tc.sub_id
    );
    assert!(sess.has_deliverable_input().await);
    process.shutdown_and_wait().await.expect("shutdown");
}

#[tokio::test]
async fn steer_input_and_has_steerable_turn_reject_closed_turn() {
    let (sess, tc, _rx) = make_session_and_context_with_rx().await;
    spawn_never_ending_task(&sess, &tc, text_input("hello"), true).await;

    assert!(sess.has_steerable_turn().await);
    assert!(sess.try_close_turn_steering(&tc.sub_id).await);
    assert!(!sess.has_steerable_turn().await);

    let steer = text_input("late steer");
    std::assert_matches!(
        sess.steer_input(steer.clone(), None).await,
        Err(SteerInputError::NoActiveTurn(_))
    );
    std::assert_matches!(
        sess.steer_input(steer, Some(&tc.sub_id)).await,
        Err(SteerInputError::NoActiveTurn(_))
    );
    assert!(sess.get_pending_input().await.is_empty());
}

#[tokio::test]
async fn try_close_turn_steering_stays_open_when_steered_input_is_pending() {
    let (sess, tc, _rx) = make_session_and_context_with_rx().await;
    spawn_never_ending_task(&sess, &tc, Vec::new(), true).await;

    let steer = text_input("queued before close");
    assert_eq!(
        sess.steer_input(steer, None)
            .await
            .expect("steer before close"),
        tc.sub_id
    );
    assert!(
        !sess.try_close_turn_steering(&tc.sub_id).await,
        "closing must fail when steered input is still waiting"
    );
    assert!(sess.has_steerable_turn().await);
    assert_eq!(sess.get_pending_input().await.len(), 1);
    assert!(sess.try_close_turn_steering(&tc.sub_id).await);
    assert!(!sess.has_steerable_turn().await);
}

/// Closes steering at once, then waits for `release` before it returns.
struct GatedClosingTask {
    closed: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

impl GatedClosingTask {
    fn new() -> (Self, Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>) {
        let closed = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let task = Self {
            closed: Arc::clone(&closed),
            release: Arc::clone(&release),
        };
        (task, closed, release)
    }
}

impl SessionTask for GatedClosingTask {
    fn kind(&self) -> TaskKind {
        TaskKind::Regular
    }

    fn span_name(&self) -> &'static str {
        "session_task.gated_closing"
    }

    fn run(
        self: Arc<Self>,
        session: Arc<SessionTaskContext>,
        ctx: Arc<TurnContext>,
        _input: Vec<UserInput>,
        cancellation_token: CancellationToken,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<String>> + Send>> {
        Box::pin(async move {
            assert!(
                session
                    .clone_session()
                    .try_close_turn_steering(&ctx.sub_id)
                    .await
            );
            self.closed.notify_one();
            tokio::select! {
                () = self.release.notified() => Some("first reply".to_string()),
                () = cancellation_token.cancelled() => None,
            }
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn submission_during_closing_window_completes_first_turn_then_starts_second() {
    let (sess, tc, rx) = make_session_and_context_with_rx().await;
    let process = Arc::new(process_with_submission_loop(&sess, &tc, rx, 4).await);

    let (task, closed, release) = GatedClosingTask::new();
    let closed_wait = closed.notified();
    tokio::pin!(closed_wait);
    closed_wait.as_mut().enable();

    sess.spawn_task(Arc::clone(&tc), Vec::new(), task).await;
    tokio::time::timeout(std::time::Duration::from_secs(2), closed_wait)
        .await
        .expect("task should close steering");

    let second_op = process
        .user_turn(text_input("second turn after close"), None)
        .await;
    let submit_fut = tokio::spawn({
        let process_clone = Arc::clone(&process);
        async move { process_clone.submit_or_steer(second_op).await }
    });

    // Let the submission reach the loop while Turn 1 is still parked after closing steering,
    // then release Turn 1 so it finishes cleanly.
    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    release.notify_one();
    let second_turn = submit_fut
        .await
        .expect("submit join")
        .expect("second turn submitted");
    assert_ne!(
        second_turn.id, tc.sub_id,
        "submission after steering closed must start a new turn \
         rather than steering into the closing one"
    );

    let mut saw_first_complete = false;
    let mut saw_second_started = false;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline && !(saw_first_complete && saw_second_started) {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let evt = tokio::time::timeout(remaining, process.next_event())
            .await
            .expect("timeout waiting for turn lifecycle")
            .expect("event");
        match evt.msg {
            EventMsg::TurnAborted(aborted) => {
                panic!("closing first turn must not be aborted as replaced: {aborted:?}");
            }
            EventMsg::TurnComplete(done) if done.turn_id == tc.sub_id => {
                assert_eq!(done.last_agent_message.as_deref(), Some("first reply"));
                assert!(
                    !saw_second_started,
                    "first turn must complete before second turn starts"
                );
                saw_first_complete = true;
            }
            EventMsg::TurnStarted(started) if started.turn_id != tc.sub_id => {
                assert!(
                    saw_first_complete,
                    "second turn must start only after first turn completed"
                );
                saw_second_started = true;
            }
            _ => {}
        }
    }
    assert!(saw_first_complete, "expected first TurnComplete");
    assert!(saw_second_started, "expected second TurnStarted");

    process.shutdown_and_wait().await.expect("shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_that_closes_while_the_next_is_prepared_still_completes() {
    let (sess, tc, rx) = make_session_and_context_with_rx().await;
    let (task, closed, release) = GatedClosingTask::new();
    sess.spawn_task(Arc::clone(&tc), Vec::new(), task).await;
    closed.notified().await;

    // Calling the handler skips the submission loop's own finalization, which
    // is what happens when the turn closes just after that ran.
    let op = Op::UserTurn {
        items: text_input("second turn"),
        cwd: tc.cwd.clone(),
        approval_policy: tc.approval_policy.value(),
        vfs_policy: tc.vfs_policy.clone(),
        socket_policy: tc.socket_policy,
        model: tc.model_info.slug.clone(),
        effort: None,
        summary: None,
        service_tier: None,
        final_output_json_schema: None,
        collaboration_mode: None,
        personality: None,
    };
    let handler = tokio::spawn({
        let sess = Arc::clone(&sess);
        async move {
            handlers::user_turn(
                &sess,
                "second".to_string(),
                op,
                crate::TurnScope::never(),
                None,
            )
            .await
        }
    });
    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    release.notify_one();
    assert_eq!(handler.await.expect("join").expect("user turn"), None);

    loop {
        let event = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("timeout waiting for the first turn to end")
            .expect("event");
        match event.msg {
            EventMsg::TurnAborted(aborted) => panic!("first turn was replaced: {aborted:?}"),
            EventMsg::TurnComplete(done) => {
                assert_eq!(done.turn_id, tc.sub_id);
                assert_eq!(done.last_agent_message.as_deref(), Some("first reply"));
                break;
            }
            _ => {}
        }
    }
    sess.abort_all_tasks(TurnAbortReason::Interrupted).await;
}

#[tokio::test]
async fn steer_input_rejects_cancelled_and_finished_tasks() {
    for cancel in [true, false] {
        let (sess, tc, _rx) = make_session_and_context_with_rx().await;
        spawn_never_ending_task(&sess, &tc, Vec::new(), false).await;
        assert!(sess.has_steerable_turn().await);
        {
            let active = sess.active_turn.lock().await;
            let task = &active.as_ref().expect("active turn").tasks[&tc.sub_id];
            if cancel {
                task.cancellation_token.cancel();
            } else {
                task.handle.abort();
                while !task.handle.is_finished() {
                    tokio::task::yield_now().await;
                }
            }
        }

        assert!(!sess.has_steerable_turn().await);
        let late = text_input("late");
        std::assert_matches!(
            sess.steer_input(late, None).await,
            Err(SteerInputError::NoActiveTurn(_))
        );
        assert!(sess.get_pending_input().await.is_empty());
    }
}

#[tokio::test]
async fn a_task_that_returns_without_closing_steering_has_it_closed() {
    struct ReturnsWithoutClosing;

    impl SessionTask for ReturnsWithoutClosing {
        fn kind(&self) -> TaskKind {
            TaskKind::Regular
        }

        fn span_name(&self) -> &'static str {
            "session_task.returns_without_closing"
        }

        fn run(
            self: Arc<Self>,
            _session: Arc<SessionTaskContext>,
            _ctx: Arc<TurnContext>,
            _input: Vec<UserInput>,
            _cancellation_token: CancellationToken,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<String>> + Send>> {
            Box::pin(async { None })
        }
    }

    let (sess, tc, _rx) = make_session_and_context_with_rx().await;
    sess.spawn_task(Arc::clone(&tc), Vec::new(), ReturnsWithoutClosing)
        .await;
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while sess.completions.finished.lock().await.is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("task should finish");

    // Checked on the latch itself: once the handle finishes, steering is
    // refused for that reason too.
    let active = sess.active_turn.lock().await;
    let turn = active.as_ref().expect("turn waits for finalization");
    assert!(turn.turn_state.lock().await.is_steering_closed());
}

/// Reads no input and returns when released, like `/compact` or a review.
struct GatedOperation(Arc<tokio::sync::Notify>);

impl SessionTask for GatedOperation {
    fn holds_owner_input(&self) -> bool {
        true
    }

    fn kind(&self) -> TaskKind {
        TaskKind::Compact
    }

    fn span_name(&self) -> &'static str {
        "session_task.gated_operation"
    }

    fn run(
        self: Arc<Self>,
        _session: Arc<SessionTaskContext>,
        _ctx: Arc<TurnContext>,
        _input: Vec<UserInput>,
        cancellation_token: CancellationToken,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<String>> + Send>> {
        Box::pin(async move {
            tokio::select! {
                () = self.0.notified() => {}
                () = cancellation_token.cancelled() => {}
            }
            None
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn messages_sent_during_an_operation_wait_and_open_the_next_turn() {
    let (sess, tc, rx) = make_session_and_context_with_rx().await;
    let process = process_with_submission_loop(&sess, &tc, rx, 4).await;
    let release = Arc::new(tokio::sync::Notify::new());
    sess.spawn_task(
        Arc::clone(&tc),
        Vec::new(),
        GatedOperation(Arc::clone(&release)),
    )
    .await;

    assert!(!sess.has_steerable_turn().await);
    std::assert_matches!(
        sess.steer_input(text_input("direct steer"), None).await,
        Err(SteerInputError::NoActiveTurn(_))
    );

    let first = process
        .submit_or_steer(process.user_turn(text_input("first"), None).await)
        .await
        .expect("first message accepted");
    let second = process
        .submit_or_steer(process.user_turn(text_input("second"), None).await)
        .await
        .expect("second message accepted");
    assert_ne!(
        first.id, tc.sub_id,
        "the operation must not take the message"
    );
    assert_eq!(
        second.id, first.id,
        "a later message joins the waiting turn"
    );
    {
        let active = sess.active_turn.lock().await;
        let turn = active.as_ref().expect("the operation is still running");
        assert!(turn.tasks.contains_key(&tc.sub_id));
        let waiting = turn.waiting.as_ref().expect("a turn is waiting");
        assert_eq!(
            waiting.input,
            [text_input("first"), text_input("second")].concat()
        );
    }

    release.notify_one();
    let mut operation_completed = false;
    loop {
        let event = tokio::time::timeout(std::time::Duration::from_secs(5), process.next_event())
            .await
            .expect("timeout waiting for the waiting turn to start")
            .expect("event");
        match event.msg {
            EventMsg::TurnAborted(aborted) => panic!("nothing may be aborted: {aborted:?}"),
            EventMsg::TurnComplete(done) if done.turn_id == tc.sub_id => {
                operation_completed = true;
            }
            EventMsg::TurnStarted(started) if started.turn_id == first.id => {
                assert!(
                    operation_completed,
                    "the operation ends before the turn starts"
                );
                break;
            }
            _ => {}
        }
    }

    process.shutdown_and_wait().await.expect("shutdown");
}

#[tokio::test]
async fn waiting_turn_handoff_stays_non_quiescent_and_retains_recovery_links() {
    let (sess, tc, _rx) = make_session_and_context_with_rx().await;
    let release = Arc::new(tokio::sync::Notify::new());
    sess.spawn_task(
        Arc::clone(&tc),
        Vec::new(),
        GatedOperation(Arc::clone(&release)),
    )
    .await;

    let waiting_tc = sess
        .new_default_turn_with_sub_id("waiting-owner".into())
        .await;
    assert_eq!(
        sess.hold_owner_turn(Arc::clone(&waiting_tc), text_input("first"))
            .await
            .expect("held behind operation"),
        None
    );
    let merged_tc = sess
        .new_default_turn_with_sub_id("merged-owner".into())
        .await;
    assert_eq!(
        sess.hold_owner_turn(Arc::clone(&merged_tc), text_input("second"))
            .await
            .expect("merged into waiting turn"),
        Some("waiting-owner".to_string())
    );
    assert!(
        sess.permission_actor
            .snapshot("merged-owner".into())
            .await
            .is_err(),
        "merged submission context must not leak in permission_actor"
    );
    assert!(
        sess.permission_actor
            .snapshot("waiting-owner".into())
            .await
            .is_ok()
    );

    let (_sub1, recovery1) = crate::TurnSubmission::new("waiting-owner".into());
    let (_sub2, recovery2) = crate::TurnSubmission::new("waiting-owner".into());
    sess.track_recovery("waiting-owner", recovery1).await;
    sess.track_recovery("waiting-owner", recovery2).await;

    let mut activity = sess.services.internal_task_store.subscribe();
    assert!(!activity.borrow_and_update().is_quiescent());

    sess.on_task_finished(Arc::clone(&tc), None).await;

    assert!(
        !activity.has_changed().expect("activity watch open"),
        "handoff to a waiting turn must not pulse active_turn=false"
    );
    assert!(!activity.borrow().is_quiescent());
    {
        let active = sess.active_turn.lock().await;
        let turn = active.as_ref().expect("waiting turn is now active");
        assert!(turn.tasks.contains_key("waiting-owner"));
        assert_eq!(turn.recovery.len(), 2);
    }
    // A caller that joins once the turn runs is added to those before it.
    let (_sub3, recovery3) = crate::TurnSubmission::new("waiting-owner".into());
    sess.track_recovery("waiting-owner", recovery3).await;
    assert_eq!(
        sess.active_turn
            .lock()
            .await
            .as_ref()
            .map(|turn| turn.recovery.len()),
        Some(3)
    );

    sess.abort_all_tasks(TurnAbortReason::Interrupted).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupting_an_operation_aborts_waiting_turn_and_rejects_second_new_only() {
    let (sess, tc, rx) = make_session_and_context_with_rx().await;
    let process = process_with_submission_loop(&sess, &tc, rx, 8).await;
    let release = Arc::new(tokio::sync::Notify::new());
    sess.spawn_task(
        Arc::clone(&tc),
        Vec::new(),
        GatedOperation(Arc::clone(&release)),
    )
    .await;

    let mut first = process
        .submit_new_turn(process.user_turn(text_input("first"), None).await, None)
        .await
        .expect("first new_only turn waits behind operation");
    assert_ne!(first.id, tc.sub_id);

    let mut second_new = process.user_turn(text_input("second new"), None).await;
    let Op::UserTurn { cwd, .. } = &mut second_new else {
        unreachable!("session configuration builds a user turn");
    };
    let cwd_before = cwd.clone();
    cwd.push("elsewhere");
    std::assert_matches!(
        process.submit_new_turn(second_new, None).await,
        Err(crate::error::ChaosErr::InvalidRequest(message)) if message.contains("already running")
    );
    assert_eq!(process.config_snapshot().await.cwd, cwd_before);

    let mut joined = process
        .submit_or_steer(process.user_turn(text_input("joined"), None).await)
        .await
        .expect("submit_or_steer still joins the waiting turn");
    assert_eq!(joined.id, first.id);

    process.submit(Op::Interrupt).await.expect("interrupt");

    let mut aborted_ids = Vec::new();
    while aborted_ids.len() < 2 {
        let event = tokio::time::timeout(std::time::Duration::from_secs(5), process.next_event())
            .await
            .expect("timeout waiting for TurnAborted events")
            .expect("event");
        if let EventMsg::TurnAborted(aborted) = event.msg {
            assert_eq!(aborted.reason, TurnAbortReason::Interrupted);
            aborted_ids.push(aborted.turn_id);
        }
    }
    assert_eq!(aborted_ids, vec![tc.sub_id.clone(), first.id.clone()]);
    assert!(
        sess.permission_actor.snapshot(first.id).await.is_err(),
        "aborted waiting turn must be unregistered from permission_actor"
    );

    process.shutdown_and_wait().await.expect("shutdown");
    for recovery in [&mut first.recovery, &mut joined.recovery] {
        std::assert_matches!(
            recovery.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Closed),
            "nothing may still promise to continue the turn"
        );
    }
}

#[tokio::test]
async fn journal_recovery_during_an_operation_preserves_or_cancels_waiting_turn() {
    let (sess, tc, rx) = make_session_and_context_with_rx().await;
    let release = Arc::new(tokio::sync::Notify::new());
    sess.spawn_task(
        Arc::clone(&tc),
        Vec::new(),
        GatedOperation(Arc::clone(&release)),
    )
    .await;

    let waiting_cancel = sess
        .new_default_turn_with_sub_id("waiting-cancel".into())
        .await;
    assert_eq!(
        sess.hold_owner_turn(Arc::clone(&waiting_cancel), text_input("held"))
            .await
            .expect("held"),
        None
    );
    let (mut sub_cancel, rec_cancel) = crate::TurnSubmission::new(waiting_cancel.sub_id.clone());
    sess.track_recovery(&sub_cancel.id, rec_cancel).await;

    let continuation = crate::chaos::submission_loop::pause_for_journal_recovery(&sess)
        .await
        .expect("waiting turn survives operation abort during journal pause");
    let op_abort = rx.try_recv().expect("operation TurnAborted");
    assert_eq!(op_abort.id, tc.sub_id);
    assert!(rx.try_recv().is_err(), "waiting turn is held while paused");
    assert!(
        sess.permission_actor
            .snapshot("waiting-cancel".into())
            .await
            .is_ok()
    );

    continuation
        .cancel(&sess, TurnAbortReason::Interrupted)
        .await;
    let waiting_abort = rx.try_recv().expect("waiting TurnAborted on cancel");
    match waiting_abort.msg {
        EventMsg::TurnAborted(aborted) => {
            assert_eq!(aborted.turn_id, "waiting-cancel");
            assert_eq!(aborted.reason, TurnAbortReason::Interrupted);
        }
        other => panic!("expected TurnAborted for waiting turn, got {other:?}"),
    }
    std::assert_matches!(
        sub_cancel.recovery.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Closed)
    );
    assert!(
        sess.permission_actor
            .snapshot("waiting-cancel".into())
            .await
            .is_err()
    );

    let op2 = sess.new_default_turn_with_sub_id("op-2".into()).await;
    sess.spawn_task(op2, Vec::new(), GatedOperation(release))
        .await;
    let waiting_resume = sess
        .new_default_turn_with_sub_id("waiting-resume".into())
        .await;
    assert_eq!(
        sess.hold_owner_turn(Arc::clone(&waiting_resume), text_input("resumed"))
            .await
            .expect("held"),
        None
    );
    let (_sub_resume, rec_resume) = crate::TurnSubmission::new(waiting_resume.sub_id.clone());
    sess.track_recovery("waiting-resume", rec_resume).await;

    let continuation = crate::chaos::submission_loop::pause_for_journal_recovery(&sess)
        .await
        .expect("waiting turn preserved");
    crate::chaos::submission_loop::resume_after_journal_recovery(&sess, continuation).await;
    {
        let active = sess.active_turn.lock().await;
        let turn = active
            .as_ref()
            .expect("waiting turn started after recovery");
        assert!(
            Arc::ptr_eq(&turn.tasks["waiting-resume"].turn_context, &waiting_resume),
            "the turn keeps the settings it was submitted with"
        );
        assert_eq!(turn.recovery.len(), 1);
    }

    sess.abort_all_tasks(TurnAbortReason::Interrupted).await;
}

/// Holds `waiting-owner` behind an operation that has returned and is not
/// finalized yet, as when it ends while the session loop is busy.
async fn finished_operation_with_waiting_turn(
    sess: &Arc<Session>,
    tc: &Arc<TurnContext>,
) -> crate::TurnSubmission {
    let release = Arc::new(tokio::sync::Notify::new());
    sess.spawn_task(
        Arc::clone(tc),
        Vec::new(),
        GatedOperation(Arc::clone(&release)),
    )
    .await;
    let waiting = sess
        .new_default_turn_with_sub_id("waiting-owner".into())
        .await;
    assert_eq!(
        sess.hold_owner_turn(waiting, text_input("first"))
            .await
            .expect("held behind the operation"),
        None
    );
    let (submission, recovery) = crate::TurnSubmission::new("waiting-owner".into());
    sess.track_recovery(&submission.id, recovery).await;

    release.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while sess
            .active_turn
            .lock()
            .await
            .as_ref()
            .is_some_and(|turn| turn.tasks.values().any(crate::state::RunningTask::is_live))
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the operation returns");
    submission
}

#[tokio::test]
async fn message_sent_as_an_operation_ends_joins_the_turn_it_releases() {
    let (sess, tc, rx) = make_session_and_context_with_rx().await;
    let _first = finished_operation_with_waiting_turn(&sess, &tc).await;
    assert!(
        sess.has_steerable_or_waiting_turn().await,
        "a turn that needs to be new must still be refused"
    );

    let op = sess
        .state
        .lock()
        .await
        .session_configuration
        .user_turn(text_input("second"), None);
    let joined = crate::chaos::submission_loop::handlers::user_turn(
        &sess,
        "second-owner".into(),
        op,
        crate::TurnScope::never(),
        None,
    )
    .await
    .expect("second message accepted");

    assert_eq!(joined.as_deref(), Some("waiting-owner"));
    {
        let active = sess.active_turn.lock().await;
        let turn = active.as_ref().expect("the released turn is running");
        assert!(turn.tasks.contains_key("waiting-owner"));
    }
    while let Ok(event) = rx.try_recv() {
        assert!(
            !matches!(event.msg, EventMsg::TurnAborted(_)),
            "nothing may be replaced: {event:?}"
        );
    }
    assert!(
        sess.permission_actor
            .snapshot("second-owner".into())
            .await
            .is_err(),
        "the merged context must not leak in permission_actor"
    );
    sess.abort_all_tasks(TurnAbortReason::Interrupted).await;
}

#[tokio::test]
async fn journal_pause_as_an_operation_ends_does_not_start_its_waiting_turn() {
    let (sess, tc, rx) = make_session_and_context_with_rx().await;
    let mut waiting = finished_operation_with_waiting_turn(&sess, &tc).await;

    let continuation = crate::chaos::submission_loop::pause_for_journal_recovery(&sess)
        .await
        .expect("the waiting turn is kept");
    assert!(sess.active_turn.lock().await.is_none());
    std::assert_matches!(
        waiting.recovery.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty),
        "the turn keeps its id"
    );
    let mut operation_completed = false;
    while let Ok(event) = rx.try_recv() {
        match event.msg {
            EventMsg::TurnComplete(done) => {
                assert_eq!(done.turn_id, tc.sub_id);
                operation_completed = true;
            }
            EventMsg::TurnStarted(_) | EventMsg::TurnAborted(_) => {
                panic!("nothing starts or aborts while paused: {}", event.id)
            }
            _ => {}
        }
    }
    assert!(operation_completed);

    crate::chaos::submission_loop::resume_after_journal_recovery(&sess, continuation).await;
    assert!(
        sess.active_turn
            .lock()
            .await
            .as_ref()
            .is_some_and(|turn| turn.tasks.contains_key("waiting-owner"))
    );
    sess.abort_all_tasks(TurnAbortReason::Interrupted).await;
}

#[tokio::test]
async fn refused_input_does_not_leave_its_context_registered() {
    let (sess, tc, _rx) = make_session_and_context_with_rx().await;
    spawn_never_ending_task(&sess, &tc, text_input("hello"), false).await;

    let local_audio = vec![UserInput::LocalAudio {
        path: std::path::PathBuf::from("/nonexistent/clip.wav"),
    }];
    for (id, input) in [("unsupported", local_audio), ("empty", Vec::new())] {
        let op = sess
            .state
            .lock()
            .await
            .session_configuration
            .user_turn(input, None);
        std::assert_matches!(
            crate::chaos::submission_loop::handlers::user_turn(
                &sess,
                id.into(),
                op,
                crate::TurnScope::never(),
                None,
            )
            .await,
            Err(crate::error::ChaosErr::InvalidRequest(_))
        );
        assert!(
            sess.permission_actor.snapshot(id.into()).await.is_err(),
            "{id} input must not leak in permission_actor"
        );
    }
    sess.abort_all_tasks(TurnAbortReason::Interrupted).await;
}

/// Ends a session while the journal is unavailable and a turn is kept for its
/// recovery. Whoever follows that turn has to hear that it will not run.
async fn ending_while_paused_aborts_the_waiting_turn(disconnect: bool) {
    let (sess, tc, rx) = make_session_and_context_with_rx().await;
    let (status, writer_status) =
        tokio::sync::watch::channel(crate::rollout::recorder::JournalWriterStatus::Ready);
    *sess.services.rollout.lock().await = Some(
        crate::rollout::RolloutRecorder::with_writer_status(writer_status),
    );
    let process = process_with_submission_loop(&sess, &tc, rx.clone(), 4).await;
    sess.spawn_task(
        Arc::clone(&tc),
        Vec::new(),
        GatedOperation(Arc::new(tokio::sync::Notify::new())),
    )
    .await;
    let waiting = process
        .submit_or_steer(process.user_turn(text_input("held"), None).await)
        .await
        .expect("held behind the operation");

    let next = async || {
        let event = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("timeout waiting for an event")
            .expect("event");
        assert!(
            !(event.id == waiting.id && matches!(event.msg, EventMsg::TurnStarted(_))),
            "the waiting turn must not start while the journal is paused"
        );
        event
    };
    status.send_replace(crate::rollout::recorder::JournalWriterStatus::Recovering);
    loop {
        let event = next().await;
        match event.msg {
            EventMsg::Warning(_) if event.id == "journal-ownership" => break,
            EventMsg::TurnAborted(aborted) => assert_eq!(aborted.turn_id, tc.sub_id),
            _ => {}
        }
    }

    if disconnect {
        drop(process);
    } else {
        process.submit(Op::Shutdown).await.expect("shutdown");
    }
    let mut aborted = Vec::new();
    loop {
        match next().await.msg {
            EventMsg::TurnAborted(event) => aborted.push((event.turn_id, event.reason)),
            EventMsg::ShutdownComplete => break,
            _ => {}
        }
    }
    assert_eq!(aborted, vec![(waiting.id, TurnAbortReason::Interrupted)]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_while_the_journal_is_paused_aborts_the_waiting_turn() {
    ending_while_paused_aborts_the_waiting_turn(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disconnect_while_the_journal_is_paused_aborts_the_waiting_turn() {
    ending_while_paused_aborts_the_waiting_turn(true).await;
}
