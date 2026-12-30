use super::*;
use rama::futures::poll;
use std::future::ready;
use vitals_machines::probe::ThermalState::{Critical, Normal};

async fn expect_reuse(session: &Session) -> Option<String> {
    session
        .machine_warning_with_observer(|_| async { panic!("duplicate machine probe") })
        .await
        .unwrap()
}

#[test]
fn disabled_warnings_do_not_spawn_a_startup_task() {
    let mut config = crate::config::test_config();
    config.machine_warnings.enabled = false;
    assert!(StartupProbe::start(&config, &config.cwd).is_none());
}

#[tokio::test]
async fn startup_reading_expires_from_completion_not_session_activation() {
    let (session, _) = crate::chaos::make_session_and_context().await;
    let seconds = manual_clock(&session).await;
    let (done, completed) = tokio::sync::oneshot::channel();
    {
        let mut state = session.state.lock().await;
        let request = state.session_configuration.machine_observation_request();
        let clock = state.machine_recovery.clock.clone();
        let probe = StartupProbe::spawn(clock, request, async move {
            done.send(()).unwrap();
            Ok(observation(Critical))
        });
        state.machine_recovery.attach_startup_probe(probe);
    }
    // On this single-thread runtime the probe stamps its result before yielding.
    completed.await.unwrap();
    seconds.store(POLL_INTERVAL.as_secs() - 1, Ordering::Relaxed);
    assert!(expect_reuse(&session).await.is_some());
    seconds.fetch_add(1, Ordering::Relaxed);
    let result = session
        .machine_warning_with_observer(|_| ready(Ok(observation(Normal))))
        .await
        .unwrap();
    assert!(result.is_none());
}

#[tokio::test]
async fn startup_and_concurrent_requests_share_one_probe_and_keep_the_warning() {
    let (session, _) = crate::chaos::make_session_and_context().await;
    let (send, receive) = tokio::sync::oneshot::channel();
    {
        let mut state = session.state.lock().await;
        let request = state.session_configuration.machine_observation_request();
        let probe = StartupProbe::spawn(Clock::default(), request, async {
            Ok(receive.await.unwrap())
        });
        state.machine_recovery.attach_startup_probe(probe);
    }

    let mut monitor = std::pin::pin!(expect_reuse(&session));
    let mut model = std::pin::pin!(expect_reuse(&session));
    assert!(poll!(&mut monitor).is_pending());
    assert!(poll!(&mut model).is_pending());
    let status = observation(Critical);
    let expected = status.warning_instruction.clone().unwrap();
    send.send(status).unwrap();
    assert_eq!(monitor.await.as_deref(), Some(expected.as_str()));
    assert_eq!(model.await.as_deref(), Some(expected.as_str()));
    assert!(session.state.lock().await.machine_recovery.unresolved());
}

#[tokio::test]
async fn healthy_snapshot_bypasses_busy_probe_and_expires_without_advancing_recovery() {
    let (session, _) = crate::chaos::make_session_and_context().await;
    let clock = manual_clock(&session).await;
    unresolved(&session).await;
    sample(&session, Normal).await;
    clock.store(POLL_INTERVAL.as_secs() - 1, Ordering::Relaxed);
    {
        let serial = session.state.lock().await.machine_recovery.probe.clone();
        let _busy = serial.lock().await;
        std::assert_matches!(
            poll!(std::pin::pin!(expect_reuse(&session))),
            std::task::Poll::Ready(None)
        );
    }
    let status = session.machine_recovery_status().await;
    assert_eq!(status.phase, Phase::Stabilizing);
    assert_eq!(status.stable_seconds, 0);
    clock.fetch_add(1, Ordering::Relaxed);
    let warning = session
        .machine_warning_with_observer(|_| ready(Ok(observation(Critical))))
        .await
        .unwrap();
    assert!(warning.is_some());
    assert_eq!(
        session.machine_recovery_status().await.phase,
        Phase::Warning
    );
}

#[tokio::test]
async fn neither_workspace_nor_policy_changes_reuse_a_previous_warning() {
    let (session, _) = crate::chaos::make_session_and_context().await;
    for change_workspace in [true, false] {
        unresolved(&session).await;
        {
            let mut state = session.state.lock().await;
            let settings = &mut state.session_configuration;
            if change_workspace {
                settings.cwd.push("different");
            } else {
                let policy =
                    &mut Arc::make_mut(&mut settings.original_config_do_not_use).machine_warnings;
                policy.thermal = !policy.thermal;
            }
        }
        let warning = session
            .machine_warning_with_observer(|_| ready(Ok(observation(Normal))))
            .await
            .unwrap();
        assert!(warning.is_none());
        assert_eq!(
            session.machine_recovery_status().await.phase,
            Phase::Healthy
        );
    }
}

#[tokio::test]
async fn forced_reads_replace_the_snapshot_even_on_error() {
    let (session, _) = crate::chaos::make_session_and_context().await;
    sample(&session, Normal).await;
    assert!(expect_reuse(&session).await.is_none());
    session
        .machine_resource_observation_with_observer(|_| ready(Ok(observation(Critical))))
        .await
        .unwrap();
    assert!(expect_reuse(&session).await.is_some());
    session
        .refresh_machine_recovery_with_observer(|_| ready(Err("unavailable".into())))
        .await
        .unwrap_err();
    let retry = session
        .machine_warning_with_observer(|_| ready(Err("retried".into())))
        .await;
    assert_eq!(retry, Err("retried".into()));
}
