use super::*;

#[tokio::test]
async fn ordinary_terminal_records_cannot_be_reopened_via_registration() {
    let registry = TaskRegistry::default();
    registry.begin_submission("call").await;
    let id = TaskRegistry::submission_id("call");
    registry
        .complete(&id, TaskState::Succeeded, None, None)
        .await;
    let mut task = registry.get(&id).await.unwrap();
    task.state = TaskState::Running;
    registry.register(task).await;
    assert_eq!(registry.get(&id).await.unwrap().state, TaskState::Succeeded);
}

#[tokio::test]
async fn only_undelivered_machine_recovery_success_can_be_withdrawn() {
    let registry = TaskRegistry::default();
    registry.begin_submission("recovery").await;
    let id = TaskRegistry::submission_id("recovery");
    let mut task = registry.get(&id).await.unwrap();
    task.source = Some(TaskSource::MachineRecovery);
    task.state = TaskState::Running;
    registry.register(task).await;
    registry
        .complete(&id, TaskState::Succeeded, None, None)
        .await;
    let mut task = registry.get(&id).await.unwrap();
    task.state = TaskState::Running;
    registry.register(task).await;
    assert_eq!(registry.get(&id).await.unwrap().state, TaskState::Running);
    registry
        .complete(&id, TaskState::Succeeded, None, None)
        .await;
    registry
        .acknowledge(std::slice::from_ref(&id), "wake")
        .await;
    let mut task = registry.get(&id).await.unwrap();
    task.state = TaskState::Running;
    registry.register(task).await;
    assert_eq!(registry.get(&id).await.unwrap().state, TaskState::Succeeded);
}

#[tokio::test]
async fn closed_wake_policy_cannot_restart_cancelled_observers() {
    let registry = TaskRegistry::default();
    registry.set_policy(WakePolicy::Closed).await;
    registry.set_policy(WakePolicy::Enabled).await;
    assert_eq!(
        registry.subscribe().borrow().wake_policy,
        WakePolicy::Closed
    );
    assert!(registry.observer_cancel.is_cancelled());
}

#[tokio::test]
async fn resumed_closed_policy_requires_owner_input_without_reopening_discovery() {
    let previous = TaskRegistry::default();
    previous.begin_submission("completed").await;
    let id = TaskRegistry::submission_id("completed");
    previous
        .complete(&id, TaskState::Succeeded, None, None)
        .await;
    previous.response_recorded("completed").await;
    previous.set_policy(WakePolicy::Closed).await;
    let history = previous.take_journal().await;

    let discovery = TaskRegistry::default();
    discovery.restore(&history).await;
    assert_eq!(
        discovery.subscribe().borrow().wake_policy,
        WakePolicy::Closed
    );
    assert!(discovery.pending().await.is_empty());

    let resumed = TaskRegistry::default();
    resumed.restore_for_session(&history).await;
    assert_eq!(
        resumed.subscribe().borrow().wake_policy,
        WakePolicy::Interrupted
    );
    assert!(resumed.pending().await.is_empty());
    assert!(!resumed.observer_cancel.is_cancelled());
    std::assert_matches!(
        resumed.take_journal().await.last(),
        Some(RolloutItem::BackgroundTask(TaskJournalEvent::WakePolicy {
            policy: WakePolicy::Interrupted
        }))
    );
    resumed.set_policy(WakePolicy::Enabled).await;
    assert_eq!(resumed.pending().await.len(), 1);

    previous.set_policy(WakePolicy::Enabled).await;
    assert_eq!(
        previous.subscribe().borrow().wake_policy,
        WakePolicy::Closed
    );
}

#[tokio::test]
async fn resume_cannot_reopen_a_registry_closed_in_this_lifetime() {
    let registry = TaskRegistry::default();
    registry.set_policy(WakePolicy::Closed).await;
    registry
        .restore_for_session(&[RolloutItem::BackgroundTask(TaskJournalEvent::WakePolicy {
            policy: WakePolicy::Enabled,
        })])
        .await;
    registry.set_policy(WakePolicy::Enabled).await;
    assert_eq!(
        registry.subscribe().borrow().wake_policy,
        WakePolicy::Closed
    );
    assert!(registry.observer_cancel.is_cancelled());
}

#[tokio::test]
async fn machine_recovery_pending_success_is_never_replayed() {
    let registry = TaskRegistry::default();
    registry
        .register(BackgroundTask {
            id: "machine-recovery:old".into(),
            source: Some(TaskSource::MachineRecovery),
            state: TaskState::Succeeded,
            status_message: None,
            created_at: "now".into(),
            updated_at: "now".into(),
            result: None,
            origin_call_id: None,
            origin_turn_id: None,
            execution_id: None,
            ready: true,
            notify: true,
            delivered: false,
        })
        .await;
    let history = registry.take_journal().await;
    let restored = TaskRegistry::default();
    restored.restore(&history).await;
    assert!(restored.pending().await.is_empty());
    assert_eq!(restored.list().await[0].state, TaskState::Cancelled);
    let resumed = TaskRegistry::default();
    resumed.restore_for_session(&history).await;
    assert!(resumed.pending().await.is_empty());
    assert_eq!(resumed.list().await[0].state, TaskState::Cancelled);
}

#[tokio::test]
async fn completion_is_gated_deduplicated_and_resume_stable() {
    let registry = TaskRegistry::default();
    registry
        .register(BackgroundTask {
            id: "task".into(),
            source: None,
            state: TaskState::Running,
            status_message: None,
            created_at: "now".into(),
            updated_at: "now".into(),
            result: None,
            origin_call_id: Some("call".into()),
            ready: false,
            notify: true,
            delivered: false,
            origin_turn_id: None,
            execution_id: None,
        })
        .await;
    registry
        .complete("task", TaskState::Succeeded, None, Some(Value::Null))
        .await;
    assert!(registry.pending().await.is_empty());
    registry.response_recorded("call").await;
    let mut late_registration = registry.get("task").await.unwrap();
    late_registration.ready = false;
    registry.register(late_registration).await;
    assert_eq!(registry.pending().await.len(), 1);
    registry.set_policy(WakePolicy::Interrupted).await;
    assert!(registry.pending().await.is_empty());
    registry.set_policy(WakePolicy::Enabled).await;
    let late_registration = registry.get("task").await.unwrap();
    registry.acknowledge(&["task".into()], "turn").await;
    registry.register(late_registration).await;
    registry
        .complete("task", TaskState::Failed, None, None)
        .await;
    assert!(registry.pending().await.is_empty());
    let restored = TaskRegistry::default();
    restored.restore(&registry.take_journal().await).await;
    assert!(restored.pending().await.is_empty());
    assert_eq!(
        restored.get("task").await.unwrap().state,
        TaskState::Succeeded
    );
}

#[tokio::test]
async fn explicit_result_preceding_exit_observation_is_acknowledged() {
    let registry = TaskRegistry::default();
    registry.begin_submission("exec").await;
    let id = TaskRegistry::submission_id("exec");
    registry.complete(&id, TaskState::Running, None, None).await;
    registry.response_recorded("exec").await;
    registry.result_read(id.clone(), "read").await;
    registry.response_recorded("read").await;
    registry
        .complete(&id, TaskState::Succeeded, None, Some(Value::Null))
        .await;
    assert!(registry.get(&id).await.unwrap().delivered);
    assert!(registry.pending().await.is_empty());
}

#[tokio::test]
async fn interrupted_continuation_is_not_replayed_on_recovery() {
    let registry = TaskRegistry::default();
    registry.continuation_started("turn").await;
    let restored = TaskRegistry::default();
    restored.restore(&registry.take_journal().await).await;
    assert_eq!(
        restored.subscribe().borrow().wake_policy,
        WakePolicy::Interrupted
    );
}

#[tokio::test]
async fn unknown_submission_is_not_reexecuted_or_notified_after_error_response() {
    let registry = TaskRegistry::default();
    registry.begin_submission("remote").await;
    registry.response_recorded("remote").await;
    assert_eq!(
        registry
            .get(&TaskRegistry::submission_id("remote"))
            .await
            .unwrap()
            .state,
        TaskState::SubmissionUnknown
    );
    assert!(registry.pending().await.is_empty());
}

#[test]
fn retained_results_have_a_utf8_safe_bound() {
    let result = bound_result(Value::String("💥".repeat(100_000)));
    assert_eq!(result["truncated"], true);
    assert!(serde_json::to_vec(&result).unwrap().len() <= 64 * 1024);
}

fn wake(server: &str, uri: &str) -> BackgroundTask {
    crate::background_tasks::mcp_wake(server.into(), uri.into())
}

#[tokio::test]
async fn a_burst_of_wakes_for_one_resource_is_one_wake_until_it_is_delivered() {
    let registry = TaskRegistry::default();
    registry.set_policy(WakePolicy::Enabled).await;
    let first = wake("world", "game:///world");
    for _ in 0..3 {
        registry
            .register_wakes_if_absent(vec![wake("world", "game:///world")])
            .await;
    }
    // Another resource, and another server with the same URI, are other wakes.
    registry
        .register_wakes_if_absent(vec![
            wake("world", "game:///news"),
            wake("other", "game:///world"),
        ])
        .await;
    assert_eq!(registry.pending().await.len(), 3);

    // Delivered, the wake is retired: the next update for the same resource wakes again.
    registry
        .acknowledge(std::slice::from_ref(&first.id), "turn")
        .await;
    assert!(registry.get(&first.id).await.is_none());
    assert_eq!(registry.pending().await.len(), 2);
    registry
        .register_wakes_if_absent(vec![wake("world", "game:///world")])
        .await;
    assert_eq!(registry.pending().await.len(), 3);
}

#[tokio::test]
async fn delivered_wakes_do_not_pile_up_live_or_in_a_replayed_journal() {
    let registry = TaskRegistry::default();
    registry.set_policy(WakePolicy::Enabled).await;
    let mut journal = Vec::new();
    for _ in 0..3000 {
        let task = wake("world", "game:///world");
        registry.register_wakes_if_absent(vec![task.clone()]).await;
        assert_eq!(registry.list().await.len(), 1);
        registry
            .acknowledge(std::slice::from_ref(&task.id), "turn")
            .await;
        assert!(registry.list().await.is_empty());
        journal.extend(registry.take_journal().await);
    }
    // The journal is append-only, so it keeps every cycle ...
    assert!(journal.len() >= 6000);
    // ... but a registry rebuilt from it holds nothing for the cycles that finished.
    let restored = TaskRegistry::default();
    restored.restore(&journal).await;
    assert!(restored.list().await.is_empty());

    // A wake still waiting at the end survives the replay, once.
    let waiting = wake("world", "game:///world");
    registry
        .register_wakes_if_absent(vec![waiting.clone()])
        .await;
    journal.extend(registry.take_journal().await);
    let restored = TaskRegistry::default();
    restored.restore(&journal).await;
    let ids = restored
        .list()
        .await
        .into_iter()
        .map(|task| task.id)
        .collect::<Vec<_>>();
    assert_eq!(ids, [waiting.id]);
}

#[tokio::test]
async fn a_revoked_wake_stays_revoked_after_replay() {
    let registry = TaskRegistry::default();
    registry.set_policy(WakePolicy::Enabled).await;
    let task = wake("world", "game:///world");
    registry.register_wakes_if_absent(vec![task.clone()]).await;
    let registered = registry.take_journal().await;

    registry
        .acknowledge(std::slice::from_ref(&task.id), "mcp-wake-revoked")
        .await;
    let revoked = registry.take_journal().await;
    assert!(registry.pending().await.is_empty());

    // Without the revocation the restart would still owe the wake; with it, nothing is owed.
    let before = TaskRegistry::default();
    before.set_policy(WakePolicy::Enabled).await;
    before.restore(&registered).await;
    assert_eq!(before.list().await.len(), 1);
    let after = TaskRegistry::default();
    after.restore(&[registered, revoked].concat()).await;
    assert!(after.list().await.is_empty());
}
