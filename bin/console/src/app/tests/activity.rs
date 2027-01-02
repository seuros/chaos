use super::*;
use libui::activity::Phase;
use pretty_assertions::assert_eq;

#[test]
fn background_activity_survives_replay_and_resets_with_the_session() {
    crate::tests::run_console_test(check_background_activity);
}

async fn check_background_activity() {
    let mut app = make_test_app().await;
    let parent = ProcessId::new();
    let child = ProcessId::new();
    app.enqueue_primary_event(session_configured_event(parent))
        .await
        .unwrap();
    app.ensure_process_channel(child);
    let started = turn_started("child-turn", "child-turn", None);
    app.handle_routed_process_event(child, started.clone())
        .await
        .unwrap();
    assert_eq!(app.active_process_id, Some(parent));
    assert_eq!(app.activity.get(parent).phase, Phase::Idle);
    assert_eq!(app.activity.get(child).phase, Phase::Working);
    let recorded = app.activity.get(child);
    let snapshot = app.process_event_channels[&child]
        .store
        .lock()
        .await
        .snapshot();
    app.replay_process_snapshot(snapshot, false);
    assert_eq!(
        app.activity.get(child),
        recorded,
        "replay cannot renew activity"
    );
    app.handle_routed_process_event(child, turn_complete("child-turn", "child-turn"))
        .await
        .unwrap();
    assert_eq!(app.activity.get(child).phase, Phase::Idle);
    app.reset_process_event_state();
    app.handle_routed_process_event(child, started)
        .await
        .unwrap();
    assert_eq!(
        app.activity.snapshot(None, false),
        Default::default(),
        "late events from a reset session must not resurrect activity"
    );
}
