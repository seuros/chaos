use super::*;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use crate::machine_recovery::{Clock, POLL_INTERVAL};

mod checkpoints;
mod snapshots;

fn observation(thermal: vitals_machines::probe::ThermalState) -> MachineStatus {
    use vitals_machines::probe::*;
    let machine = MachineSnapshot {
        observed_at: SystemTime::now(),
        os: "test",
        arch: "test",
        profile: MachineProfile::default(),
        power: PowerInfo::default(),
        thermal: ThermalInfo {
            state: thermal,
            cpu_temperatures: vec![],
            ..Default::default()
        },
    };
    let warnings = if thermal == ThermalState::Critical {
        vec![crate::machine_warnings::MachineWarning::Thermal { state: thermal }]
    } else {
        vec![]
    };
    MachineStatus {
        indexing: None,
        machine,
        storage: StorageSnapshot {
            observed_at: SystemTime::now(),
            filesystems: vec![],
            unavailable: vec![],
        },
        warning_instruction: crate::machine_warnings::instructions(&warnings),
        warnings,
    }
}

async fn sample(session: &Session, thermal: vitals_machines::probe::ThermalState) {
    session
        .refresh_machine_recovery_with_observer(|_| async move { Ok(observation(thermal)) })
        .await
        .unwrap();
}

async fn manual_clock(session: &Session) -> Arc<AtomicU64> {
    let seconds = Arc::new(AtomicU64::new(0));
    let now = seconds.clone();
    session.state.lock().await.machine_recovery.clock =
        Clock::from_fn(move || Duration::from_secs(now.load(Ordering::Relaxed)));
    seconds
}

fn advance(clock: &AtomicU64) {
    clock.fetch_add(POLL_INTERVAL.as_secs(), Ordering::Relaxed);
}

async fn unresolved(session: &Session) {
    sample(session, vitals_machines::probe::ThermalState::Critical).await;
}

#[tokio::test]
async fn indexing_resource_read_does_not_reset_recovery_context_or_wait() {
    use vitals_machines::probe::{IndexingObservation, IndexingSnapshot};

    let (session, turn) = crate::chaos::make_session_and_context().await;
    unresolved(&session).await;
    let id = session
        .state
        .lock()
        .await
        .machine_recovery
        .request_wait(&turn.sub_id)
        .unwrap();
    let config = session.get_config().await;
    let cwd = session.state.lock().await.session_configuration.cwd.clone();
    let base = ObservationRequest::new(&config, &cwd);
    let status = session
        .machine_resource_observation_with_observer(|request| {
            assert_eq!(request, base.clone().with_indexing());
            let mut status = observation(vitals_machines::probe::ThermalState::Critical);
            status.indexing = Some(IndexingSnapshot {
                observed_at: SystemTime::now(),
                workspace: cwd,
                volume: None,
                spotlight: IndexingObservation::PermissionDenied,
                processes: IndexingObservation::TimedOut,
            });
            std::future::ready(Ok(status))
        })
        .await
        .unwrap();
    assert!(
        status.indexing.is_some(),
        "diagnostic failures stay visible"
    );
    {
        let state = session.state.lock().await;
        assert_eq!(state.machine_recovery.context.as_ref(), Some(&base));
        assert_eq!(state.machine_recovery.wait_id(), Some(id.as_str()));
    }
    session
        .refresh_machine_recovery_with_observer(|request| {
            assert_eq!(request, base, "monitor keeps indexing probes disabled");
            std::future::ready(Ok(observation(
                vitals_machines::probe::ThermalState::Critical,
            )))
        })
        .await
        .unwrap();
    assert_eq!(
        session.state.lock().await.machine_recovery.wait_id(),
        Some(id.as_str())
    );
}

#[tokio::test]
async fn machine_recovery_wait_parks_only_after_a_single_tool_batch() {
    let (session, turn) = crate::chaos::make_session_and_context().await;
    unresolved(&session).await;
    let id = session
        .state
        .lock()
        .await
        .machine_recovery
        .request_wait(&turn.sub_id)
        .unwrap();
    {
        let mut state = session.state.lock().await;
        let recovery = &mut state.machine_recovery;
        assert!(recovery.park_wait("another turn").is_none());
        assert_eq!(recovery.wait_id(), Some(id.as_str()));
        assert_eq!(recovery.requested_turn(), Some(turn.sub_id.as_str()));
    }
    assert!(!session.machine_recovery_parked().await);
    session.finish_machine_wait_request(&turn, 2).await;
    assert!(!session.machine_recovery_parked().await);
    assert!(session.machine_recovery_status().await.wait_id.is_none());
    assert_eq!(session.clone_history().await.raw_items().len(), 1);
    session.state.lock().await.machine_recovery.begin_sample();
    session
        .state
        .lock()
        .await
        .machine_recovery
        .request_wait(&turn.sub_id)
        .unwrap();
    session.finish_machine_wait_request(&turn, 1).await;
    assert!(session.machine_recovery_parked().await);
    assert!(
        session
            .state
            .lock()
            .await
            .machine_recovery
            .requested_turn()
            .is_none()
    );
    session.cancel_machine_recovery_wait().await;
    assert!(!session.machine_recovery_parked().await);
    session.finish_machine_wait_request(&turn, 1).await;
    assert!(session.machine_recovery_status().await.wait_id.is_none());
}

#[tokio::test]
async fn machine_recovery_cancellation_revokes_an_already_queued_success() {
    let (session, turn) = crate::chaos::make_session_and_context().await;
    unresolved(&session).await;
    let id = session
        .state
        .lock()
        .await
        .machine_recovery
        .request_wait(&turn.sub_id)
        .unwrap();
    session.finish_machine_wait_request(&turn, 1).await;
    session
        .services
        .internal_task_store
        .register(BackgroundTask {
            id: id.clone(),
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
    assert_eq!(
        session.services.internal_task_store.pending().await.len(),
        1
    );
    session.cancel_machine_recovery_wait().await;
    assert!(
        session
            .services
            .internal_task_store
            .pending()
            .await
            .is_empty()
    );
    assert_eq!(
        session
            .services
            .internal_task_store
            .get(&id)
            .await
            .unwrap()
            .state,
        TaskState::Cancelled
    );
}

#[tokio::test]
async fn machine_recovery_monitor_only_completes_opted_in_waits_once() {
    use vitals_machines::probe::ThermalState;
    for opted_in in [false, true] {
        let (session, turn) = crate::chaos::make_session_and_context().await;
        let clock = manual_clock(&session).await;
        unresolved(&session).await;
        if opted_in {
            session
                .state
                .lock()
                .await
                .machine_recovery
                .request_wait(&turn.sub_id)
                .unwrap();
            session.finish_machine_wait_request(&turn, 1).await;
            assert_eq!(
                session
                    .services
                    .internal_task_store
                    .subscribe()
                    .borrow()
                    .outstanding_tasks,
                1
            );
        }
        sample(&session, ThermalState::Normal).await;
        for _ in 0..9 {
            advance(&clock);
            sample(&session, ThermalState::Normal).await;
            assert!(
                session
                    .services
                    .internal_task_store
                    .pending()
                    .await
                    .is_empty()
            );
        }
        advance(&clock);
        sample(&session, ThermalState::Normal).await;
        assert_eq!(
            session.machine_recovery_status().await.phase,
            Phase::Recovered
        );
        let pending = session.services.internal_task_store.pending().await;
        assert_eq!(pending.len(), usize::from(opted_in));
        if opted_in {
            let id = pending[0].id.clone();
            sample(&session, ThermalState::Critical).await;
            assert!(
                session
                    .services
                    .internal_task_store
                    .pending()
                    .await
                    .is_empty()
            );
            assert_eq!(
                session
                    .services
                    .internal_task_store
                    .get(&id)
                    .await
                    .unwrap()
                    .state,
                TaskState::Running
            );
            sample(&session, ThermalState::Normal).await;
            for _ in 0..10 {
                advance(&clock);
                sample(&session, ThermalState::Normal).await;
            }
            assert_eq!(
                session.services.internal_task_store.pending().await.len(),
                1
            );
            session
                .services
                .internal_task_store
                .acknowledge(&[id], "wake")
                .await;
            sample(&session, ThermalState::Normal).await;
            assert!(
                session
                    .services
                    .internal_task_store
                    .pending()
                    .await
                    .is_empty()
            );
            assert_eq!(session.services.internal_task_store.list().await.len(), 1);
        }
    }
}

#[tokio::test]
async fn machine_recovery_probe_timeout_resets_the_window() {
    let (session, _) = crate::chaos::make_session_and_context().await;
    tokio::time::pause();
    unresolved(&session).await;
    sample(&session, vitals_machines::probe::ThermalState::Normal).await;
    let result = session
        .refresh_machine_recovery_with_observer(|_| std::future::pending())
        .await;
    assert!(result.is_err());
    let status = session.machine_recovery_status().await;
    assert_eq!(status.phase, Phase::Unavailable);
    assert_eq!(status.stable_seconds, 0);
    let retry = session
        .machine_warning_with_observer(|_| async { Err("retry failed".into()) })
        .await;
    assert_eq!(retry, Err("retry failed".into()));
}

#[tokio::test]
async fn machine_recovery_after_session_resume_can_publish_a_wake() {
    use chaos_ipc::background_tasks::{TaskJournalEvent, WakePolicy};
    use chaos_ipc::protocol::RolloutItem;
    use vitals_machines::probe::ThermalState;

    let (session, turn) = crate::chaos::make_session_and_context().await;
    let session = Arc::new(session);
    session
        .recover_background_tasks(&[RolloutItem::BackgroundTask(TaskJournalEvent::WakePolicy {
            policy: WakePolicy::Closed,
        })])
        .await;
    // Ordinary operator input must enable wakes in this new session even though
    // the previous session wrote Closed during its orderly shutdown.
    session.suspend_completion_wakes(WakePolicy::Enabled).await;
    assert_eq!(
        session
            .services
            .internal_task_store
            .subscribe()
            .borrow()
            .wake_policy,
        WakePolicy::Enabled
    );
    assert!(
        !session
            .services
            .internal_task_store
            .observer_cancel
            .is_cancelled()
    );

    let clock = manual_clock(&session).await;
    unresolved(&session).await;
    session
        .state
        .lock()
        .await
        .machine_recovery
        .request_wait(&turn.sub_id)
        .unwrap();
    session.finish_machine_wait_request(&turn, 1).await;
    sample(&session, ThermalState::Normal).await;
    for _ in 0..10 {
        advance(&clock);
        sample(&session, ThermalState::Normal).await;
    }
    assert_eq!(
        session.machine_recovery_status().await.phase,
        Phase::Recovered
    );
    let pending = session.services.internal_task_store.pending().await;
    assert_eq!(
        pending.len(),
        1,
        "stable recovery must be eligible for runner admission"
    );
    assert_eq!(pending[0].source, Some(TaskSource::MachineRecovery));
    use chaos_ipc::models::{ContentItem, ResponseItem};

    session.deliver_task_completions(&turn).await.unwrap();
    let history = session.clone_history().await;
    let Some(ResponseItem::Message { content, .. }) = history.raw_items().last() else {
        panic!("expected a recovery completion message");
    };
    let ContentItem::InputText { text } = &content[0] else {
        panic!("expected recovery completion text");
    };
    assert!(text.contains("\"machine_health\":"));
    assert!(text.contains("\"phase\":\"recovered\""));
    assert!(text.contains("\"outstanding_warnings\":[]"));
    assert!(!text.contains("\"observations\":"));
}

#[tokio::test]
async fn machine_recovery_parked_session_does_not_admit_unrelated_completions() {
    let (session, turn) = crate::chaos::make_session_and_context().await;
    let session = Arc::new(session);
    unresolved(&session).await;
    session
        .state
        .lock()
        .await
        .machine_recovery
        .request_wait(&turn.sub_id)
        .unwrap();
    session.finish_machine_wait_request(&turn, 1).await;
    session
        .services
        .internal_task_store
        .register(BackgroundTask {
            id: "other-work".into(),
            source: None,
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
    session.admit_completion_turn().await;
    assert!(session.active_turn.lock().await.is_none());
    assert!(session.machine_recovery_parked().await);
    assert_eq!(
        session.services.internal_task_store.pending().await.len(),
        1
    );
}
