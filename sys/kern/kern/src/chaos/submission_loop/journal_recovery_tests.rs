use super::*;
use crate::tasks::{SessionTask, SessionTaskContext};
use crate::test_support::text_input;
use chaos_ipc::models::{ContentItem, ResponseInputItem};
use chaos_ipc::user_input::UserInput;
use std::future::Future;
use std::pin::Pin;
use tokio_util::sync::CancellationToken;

struct PausedTask(bool);

impl SessionTask for PausedTask {
    fn resumes_after_journal_recovery(&self) -> bool {
        self.0
    }

    fn kind(&self) -> crate::state::TaskKind {
        crate::state::TaskKind::Regular
    }

    fn span_name(&self) -> &'static str {
        "test.journal_recovery"
    }

    fn run(
        self: Arc<Self>,
        _session: Arc<SessionTaskContext>,
        _context: Arc<TurnContext>,
        _input: Vec<UserInput>,
        cancellation: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Option<String>> + Send>> {
        Box::pin(async move {
            cancellation.cancelled().await;
            None
        })
    }
}

#[tokio::test]
async fn journal_recovery_does_not_resume_idle_sessions() {
    let (session, _) = crate::chaos::make_session_and_context().await;
    assert!(
        pause_for_journal_recovery(&Arc::new(session))
            .await
            .is_none()
    );
}

#[tokio::test]
async fn journal_recovery_does_not_replay_standalone_tasks() {
    let (session, context) = crate::chaos::make_session_and_context().await;
    let session = Arc::new(session);
    session
        .spawn_task(Arc::new(context), Vec::new(), PausedTask(false))
        .await;
    assert!(pause_for_journal_recovery(&session).await.is_none());
    assert!(session.active_turn.lock().await.is_none());
}

#[tokio::test]
async fn journal_recovery_preserves_remaining_queued_input_when_recording_stalls() {
    let (session, context) = crate::chaos::make_session_and_context().await;
    let session = Arc::new(session);
    let context = Arc::new(context);
    assert!(session.host_notice.post(crate::host_notice::HostNotice {
        id: "notice-1".into(),
        text: "host notice".into(),
        expires_at: None,
    }));

    let first = ResponseInputItem::Message {
        role: "user".into(),
        content: vec![ContentItem::InputText {
            text: "queued first".into(),
        }],
    };
    let second = ResponseInputItem::Message {
        role: "user".into(),
        content: vec![ContentItem::InputText {
            text: "queued second".into(),
        }],
    };
    let third = ResponseInputItem::Message {
        role: "user".into(),
        content: vec![ContentItem::InputText {
            text: "queued third".into(),
        }],
    };

    let user_markers = |session: &Arc<Session>| {
        let session = Arc::clone(session);
        async move {
            session
                .clone_history()
                .await
                .raw_items()
                .iter()
                .filter_map(|item| {
                    let chaos_ipc::models::ResponseItem::Message { role, content, .. } = item
                    else {
                        return None;
                    };
                    if role != "user" {
                        return None;
                    }
                    let Some(ContentItem::InputText { text }) = content.first() else {
                        return None;
                    };
                    matches!(
                        text.as_str(),
                        "queued first" | "queued second" | "queued third" | "host notice"
                    )
                    .then(|| text.clone())
                })
                .collect::<Vec<_>>()
        }
    };

    session
        .spawn_task(
            context.clone(),
            Vec::new(),
            crate::tasks::RegularTask::JournalRecovery,
        )
        .await;
    // Hold `active_turn` while `prepare_turn_context` finishes its own rollout
    // writes, then hold `services.rollout` before releasing `active_turn` so
    // the drain stalls right after recording `first` into history.
    let active = session.active_turn.lock().await;
    {
        let mut ts = active.as_ref().unwrap().turn_state.lock().await;
        ts.push_pending_input(first);
        ts.push_pending_input(second.clone());
        ts.push_pending_input(third.clone());
    }
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while session
            .state
            .lock()
            .await
            .reference_context_item()
            .is_none()
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("turn preparation should finish before pending-input drain");
    let hold_rollout = session.services.rollout.lock().await;
    let task_dropped = Arc::clone(&active.as_ref().unwrap().tasks[&context.sub_id].done);
    let task_dropped = task_dropped.notified();
    tokio::pin!(task_dropped);
    task_dropped.as_mut().enable();
    drop(active);

    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while user_markers(&session).await.is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("first queued item should enter history before stalling on rollout");

    // Recording stays stalled until the task is gone. Reporting the abort then
    // needs the rollout itself, so release it only at that point.
    let continuation = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(pause_for_journal_recovery(&session), async {
            task_dropped.await;
            drop(hold_rollout);
        })
        .0
    })
    .await
    .expect("the pause should not wait for the stalled recording")
    .expect("stalled turn should pause for journal recovery");
    assert!(continuation.input.is_empty());
    assert_eq!(continuation.pending, vec![second, third]);
    assert!(session.host_notice.has_pending());

    // Park the resumed turn at `deliver_task_completions` right after it
    // records the preserved pending input and host notice, before sampling.
    let hold_serial = session.completions.journal_serial.lock().await;
    resume_after_journal_recovery(&session, continuation).await;
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while user_markers(&session).await.len() < 4 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("resumed turn should record remaining queued input and host notice");
    drop(hold_serial);
    session
        .abort_all_tasks(chaos_ipc::protocol::TurnAbortReason::Replaced)
        .await;

    assert_eq!(
        user_markers(&session).await,
        vec![
            "queued first",
            "queued second",
            "queued third",
            "host notice"
        ]
    );
}

#[tokio::test]
async fn journal_recovery_preserves_unrecorded_and_steered_input() {
    let (session, context) = crate::chaos::make_session_and_context().await;
    let session = Arc::new(session);
    let context = Arc::new(context);
    let input = text_input("original request");
    session
        .spawn_task(context.clone(), input.clone(), PausedTask(true))
        .await;
    let pending = ResponseInputItem::Message {
        role: "user".into(),
        content: vec![ContentItem::InputText {
            text: "steering".into(),
        }],
    };
    {
        let active = session.active_turn.lock().await;
        active
            .as_ref()
            .unwrap()
            .turn_state
            .lock()
            .await
            .push_pending_input(pending.clone());
    }

    let (mut submission, recovery) = crate::TurnSubmission::new(context.sub_id.clone());
    session.track_recovery(&submission.id, recovery).await;
    let continuation = pause_for_journal_recovery(&session).await.unwrap();
    let recovered = submission.recovery.try_recv().expect("linked replacement");
    assert_eq!(continuation.context.sub_id, context.sub_id);
    assert_eq!(continuation.input, input);
    assert_eq!(continuation.pending, vec![pending]);
    assert!(session.active_turn.lock().await.is_none());
    assert!(session.clone_history().await.raw_items().is_empty());

    resume_after_journal_recovery(&session, continuation).await;
    {
        let active = session.active_turn.lock().await;
        let task = active.as_ref().unwrap().tasks.values().next().unwrap();
        assert_ne!(task.turn_context.sub_id, context.sub_id);
        assert_eq!(task.turn_context.sub_id, recovered.id);
        assert_eq!(task.turn_context.model_info.slug, context.model_info.slug);
        assert!(task.task.resumes_after_journal_recovery());
    }
    session
        .abort_all_tasks(chaos_ipc::protocol::TurnAbortReason::Replaced)
        .await;
    let history = session.clone_history().await;
    let texts: Vec<_> = history
        .raw_items()
        .iter()
        .filter_map(|item| {
            let chaos_ipc::models::ResponseItem::Message { role, content, .. } = item else {
                return None;
            };
            if role != "user" {
                return None;
            }
            let ContentItem::InputText { text } = &content[0] else {
                return None;
            };
            Some(text.as_str())
        })
        .collect();
    assert_eq!(&texts[..2], &["original request", "steering"]);
    for expected in ["original request", "steering"] {
        assert_eq!(texts.iter().filter(|text| **text == expected).count(), 1);
    }
    assert!(texts.iter().all(|text| !text.is_empty()));
}

#[tokio::test]
async fn journal_recovery_records_placeholder_note_for_local_audio() {
    let (session, context) = crate::chaos::make_session_and_context().await;
    let session = Arc::new(session);
    let context = Arc::new(context);
    let input = vec![
        UserInput::Text {
            text: "which tone came first?".into(),
            text_elements: Vec::new(),
        },
        UserInput::LocalAudio {
            path: std::path::PathBuf::from("/tmp/nonexistent-clip.wav"),
        },
    ];
    session
        .spawn_task(context.clone(), input.clone(), PausedTask(true))
        .await;

    let continuation = pause_for_journal_recovery(&session).await.unwrap();
    resume_after_journal_recovery(&session, continuation).await;
    session
        .abort_all_tasks(chaos_ipc::protocol::TurnAbortReason::Replaced)
        .await;

    let history = session.clone_history().await;
    let texts: Vec<_> = history
        .raw_items()
        .iter()
        .filter_map(|item| {
            let chaos_ipc::models::ResponseItem::Message { role, content, .. } = item else {
                return None;
            };
            if role != "user" {
                return None;
            }
            Some(
                content
                    .iter()
                    .filter_map(|part| match part {
                        ContentItem::InputText { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>(),
            )
        })
        .flatten()
        .collect();
    assert!(
        texts.contains(&"[audio clip not re-sent after recovery: nonexistent-clip.wav]"),
        "expected recovery note in history, got: {texts:?}"
    );
}

#[tokio::test]
async fn journal_recovery_does_not_duplicate_recorded_input() {
    let (session, context) = crate::chaos::make_session_and_context().await;
    let session = Arc::new(session);
    let context = Arc::new(context);
    let input = text_input("already recorded");
    session
        .spawn_task(context.clone(), input.clone(), PausedTask(true))
        .await;
    let unrecorded = {
        let active = session.active_turn.lock().await;
        active
            .as_ref()
            .unwrap()
            .tasks
            .values()
            .next()
            .unwrap()
            .unrecorded_input
            .clone()
    };
    session
        .record_initial_user_prompt(
            &context,
            &input,
            crate::prompt_images::response_input_item_from_user_input(input.clone()).into(),
            &unrecorded,
        )
        .await;
    let continuation = pause_for_journal_recovery(&session).await.unwrap();
    assert!(continuation.input.is_empty());
    assert!(continuation.pending.is_empty());
    assert_eq!(session.clone_history().await.raw_items().len(), 1);
}

#[tokio::test]
async fn journal_recovery_does_not_restart_finished_turns() {
    let (session, context) = crate::chaos::make_session_and_context().await;
    let session = Arc::new(session);
    let context = Arc::new(context);
    session
        .spawn_task(context.clone(), Vec::new(), PausedTask(true))
        .await;
    session
        .completions
        .finished
        .lock()
        .await
        .push((context, Some("done".into())));
    assert!(pause_for_journal_recovery(&session).await.is_none());
    assert!(session.active_turn.lock().await.is_none());
}

#[tokio::test]
async fn an_ended_turn_takes_neither_queued_input_nor_the_host_notice() {
    let (session, context) = crate::chaos::make_session_and_context().await;
    assert!(session.host_notice.post(crate::host_notice::HostNotice {
        id: "notice-1".into(),
        text: "host notice".into(),
        expires_at: None,
    }));
    let turn = crate::state::ActiveTurn::default();
    turn.turn_state
        .lock()
        .await
        .push_pending_input(ResponseInputItem::Message {
            role: "user".into(),
            content: vec![ContentItem::InputText {
                text: "for the next turn".into(),
            }],
        });
    *session.active_turn.lock().await = Some(turn);

    assert!(!session.record_next_pending_input(&context).await);
    session.record_pending_host_notice(&context).await;

    assert_eq!(session.get_pending_input().await.len(), 1);
    assert!(session.host_notice.has_pending());
    assert!(session.clone_history().await.raw_items().is_empty());
}

#[tokio::test]
async fn queued_tool_output_settles_its_background_submission() {
    let (session, context) = crate::chaos::make_session_and_context().await;
    let session = Arc::new(session);
    let context = Arc::new(context);
    session
        .spawn_task(context.clone(), Vec::new(), PausedTask(true))
        .await;
    let store = &session.services.internal_task_store;
    store.begin_submission("call").await;
    session
        .inject_response_items(vec![ResponseInputItem::FunctionCallOutput {
            call_id: "call".into(),
            tool_name: None,
            output: chaos_ipc::models::FunctionCallOutputPayload::from_text("failed".into()),
        }])
        .await
        .expect("queued on the running turn");

    assert!(session.record_next_pending_input(&context).await);

    assert_eq!(
        store
            .get(&crate::background_tasks::TaskRegistry::submission_id(
                "call"
            ))
            .await
            .expect("submission")
            .state,
        chaos_ipc::background_tasks::TaskState::SubmissionUnknown
    );
    session
        .abort_all_tasks(chaos_ipc::protocol::TurnAbortReason::Replaced)
        .await;
}

#[tokio::test]
async fn every_queued_message_is_recorded_before_the_next_sample() {
    let (session, context) = crate::chaos::make_session_and_context().await;
    let session = Arc::new(session);
    let context = Arc::new(context);
    let queued = ["one", "two", "three"];
    // Park the turn at `deliver_task_completions`, right before it samples.
    let hold_serial = session.completions.journal_serial.lock().await;
    session
        .spawn_task(
            context.clone(),
            Vec::new(),
            crate::tasks::RegularTask::JournalRecovery,
        )
        .await;
    session
        .inject_response_items(
            queued
                .iter()
                .map(|text| ResponseInputItem::Message {
                    role: "user".into(),
                    content: vec![ContentItem::InputText {
                        text: (*text).into(),
                    }],
                })
                .collect(),
        )
        .await
        .expect("queued on the running turn");

    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let recorded = session
                .clone_history()
                .await
                .raw_items()
                .iter()
                .filter(|item| {
                    matches!(
                        item,
                        chaos_ipc::models::ResponseItem::Message { content, .. }
                            if matches!(
                                content.first(),
                                Some(ContentItem::InputText { text })
                                    if queued.contains(&text.as_str())
                            )
                    )
                })
                .count();
            if recorded == queued.len() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the whole queue should be recorded");
    drop(hold_serial);
    session
        .abort_all_tasks(chaos_ipc::protocol::TurnAbortReason::Replaced)
        .await;
}
