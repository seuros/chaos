use super::*;

#[test]
fn queued_terminals_cannot_complete_a_later_submission() {
    use chaos_ipc::protocol::{ErrorEvent, TurnCompleteEvent};

    let (_sender, receiver) = watch::channel(ProcessActivity::default());
    let mut wait = BackgroundWait::from_activity(receiver, true, DEFAULT_BACKGROUND_TIMEOUT)
        .with_submission(TurnSubmission::new("current".into()).0);
    let complete = |id: &str| Event {
        id: id.into(),
        msg: EventMsg::TurnComplete(TurnCompleteEvent {
            turn_id: id.into(),
            last_agent_message: None,
        }),
    };
    assert!(!wait.accept_event(&complete("previous")));
    assert!(!wait.accept_event(&Event {
        id: "previous".into(),
        msg: EventMsg::Error(ErrorEvent {
            message: "previous error".into(),
            chaos_error_info: None,
        }),
    }));
    let completed = |wait: &BackgroundWait| {
        wait.lifecycle
            .waiting_data()
            .expect("waiting")
            .completed_turn
    };
    assert!(!completed(&wait));
    assert!(wait.accept_event(&complete("current")));
    assert!(completed(&wait));
    assert!(wait.accept_event(&complete("background")));
}

#[test]
fn follows_only_the_admitted_journal_recovery_chain() {
    use chaos_ipc::protocol::{TurnAbortedEvent, TurnCompleteEvent};

    let (_, activity) = watch::channel(ProcessActivity::default());
    let (turn, mut link) = TurnSubmission::new("owner".into());
    let mut wait = BackgroundWait::from_activity(activity, false, DEFAULT_BACKGROUND_TIMEOUT)
        .with_submission(turn);
    let replaced = |id: &str| Event {
        id: id.into(),
        msg: EventMsg::TurnAborted(TurnAbortedEvent {
            turn_id: Some(id.into()),
            reason: TurnAbortReason::Replaced,
        }),
    };
    let complete = |id: &str| Event {
        id: id.into(),
        msg: EventMsg::TurnComplete(TurnCompleteEvent {
            turn_id: id.into(),
            last_agent_message: None,
        }),
    };
    let mut current = "owner";
    for id in ["journal-recovery-1", "journal-recovery-3"] {
        let (next, sender) = TurnSubmission::new(id.into());
        link.send(next).expect("watching turn");
        link = sender;
        assert!(!wait.accept_event(&replaced("previous")));
        assert!(!wait.accept_event(&replaced(current)));
        assert!(!wait.accept_event(&complete(current)));
        assert!(!wait.accept_event(&complete("journal-recovery-2")));
        current = id;
    }
    assert!(wait.accept_event(&complete(current)));
    let mut wait = wait.with_submission(TurnSubmission::new("ordinary".into()).0);
    assert!(wait.accept_event(&replaced("ordinary")));
}

#[test]
fn quiescence_requires_a_completed_turn_and_no_pending_work() {
    let mut activity = ProcessActivity::default();
    assert!(disposition(&activity, false).is_none());
    std::assert_matches!(disposition(&activity, true), Some(WaitEvent::Complete));
    activity.outstanding_tasks = 1;
    assert!(disposition(&activity, true).is_none());
    activity.outstanding_tasks = 0;
    activity.pending_completions = 1;
    assert!(disposition(&activity, true).is_none());
    activity.pending_completions = 0;
    activity.active_turn = true;
    assert!(disposition(&activity, true).is_none());
    activity.active_turn = false;
    let (sender, receiver) = watch::channel(activity.clone());
    let mut wait = BackgroundWait::from_activity(receiver, true, DEFAULT_BACKGROUND_TIMEOUT);
    let outcome = disposition(&activity, true).unwrap();
    std::assert_matches!(wait.finish(outcome), WaitEvent::Complete);
    assert!(sender.is_closed());
}

#[test]
fn interrupted_or_blocked_is_not_success() {
    let mut activity = ProcessActivity {
        wake_policy: WakePolicy::Interrupted,
        ..Default::default()
    };
    std::assert_matches!(disposition(&activity, true), Some(WaitEvent::Stopped(_)));
    activity.wake_policy = WakePolicy::Enabled;
    activity.blocked = Some("storage".into());
    std::assert_matches!(disposition(&activity, false), Some(WaitEvent::Stopped(_)));
    let (sender, receiver) = watch::channel(activity.clone());
    let mut wait = BackgroundWait::from_activity(receiver, true, DEFAULT_BACKGROUND_TIMEOUT);
    let outcome = disposition(&activity, false).unwrap();
    std::assert_matches!(wait.finish(outcome), WaitEvent::Stopped(reason) if reason == "storage");
    assert!(wait.is_enabled());
    assert!(sender.is_closed());
}
