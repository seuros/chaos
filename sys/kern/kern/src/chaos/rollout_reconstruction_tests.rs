use super::*;

use crate::protocol::CompactedItem;
use crate::protocol::InitialHistory;
use crate::protocol::ResumedHistory;
use chaos_ipc::ProcessId;
use chaos_ipc::models::ContentItem;
use chaos_ipc::models::ResponseItem;
use chaos_ipc::protocol::CompactionControlAction;
use chaos_ipc::protocol::CompactionControlItem;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn observed_context_window_is_persisted_on_receipt_and_restores_policy_and_pending_control() {
    use crate::chaos::tests::attach_rollout_recorder;
    use crate::chaos::tests::make_session_and_context_with_rx;
    use crate::config::AgentCompactionControl;
    use chaos_context::pressure::Control;
    use chaos_context::pressure::Deferral;

    // Session A runs a slug the catalog does not describe, as clamp does.
    let (session_a, turn_a, _events_a) = make_session_and_context_with_rx().await;
    assert!(turn_a.model_info.used_fallback_model_metadata);
    assert_eq!(turn_a.model_context_window(), None);
    let process_id = attach_rollout_recorder(&session_a).await;

    // The transport reports the window during the turn. It is persisted on
    // receipt, not when a later turn context happens to be recorded.
    session_a
        .record_observed_context_window(turn_a.as_ref(), &turn_a.model_info.slug, 1_000_000)
        .await;
    // Duplicates and invalid values do not create journal noise. A second
    // model's latest observation must not hide the first model on resume.
    for (model, window) in [
        (turn_a.model_info.slug.as_str(), 1_000_000),
        ("second-model", 200_000),
        ("second-model", 250_000),
        ("second-model", 0),
    ] {
        session_a
            .record_observed_context_window(turn_a.as_ref(), model, window)
            .await;
    }
    session_a.flush_rollout().await;
    let recorder = session_a
        .services
        .rollout
        .lock()
        .await
        .clone()
        .expect("session A records a rollout");
    let persisted = recorder.snapshot_rollout_items();
    assert_eq!(
        persisted
            .iter()
            .filter(|item| matches!(item, RolloutItem::ObservedModelContextWindow(_)))
            .count(),
        3
    );
    let observed = persisted
        .iter()
        .find_map(|item| match item {
            RolloutItem::ObservedModelContextWindow(item) => Some(item.clone()),
            _ => None,
        })
        .expect("the observation is persisted");
    assert_eq!(observed.provider, turn_a.config.model_provider_id);
    assert_eq!(observed.model, turn_a.model_info.slug);
    assert_eq!(observed.context_window, 1_000_000);
    assert_eq!(
        observed.scope.wire_api,
        turn_a.config.model_provider.wire_api.to_string()
    );

    // Session B is a fresh process with its own catalog. It resumes the
    // persisted records plus a deferral granted under the observed window.
    let (session_b, turn_b, _events_b) = make_session_and_context_with_rx().await;
    {
        let mut state = session_b.state.lock().await;
        let mut config = (*state.session_configuration.original_config_do_not_use).clone();
        config.agent_compaction_control = AgentCompactionControl::Bounded;
        state.session_configuration.original_config_do_not_use = std::sync::Arc::new(config);
    }
    assert_eq!(turn_b.model_context_window(), None);
    let deferral = CompactionControlItem {
        // No compaction has happened yet, so this is pressure window 0.
        window_number: 0,
        window_id: "window-0".to_string(),
        action: CompactionControlAction::DeferOnce,
        model: turn_b.model_info.slug.clone(),
        effective_context_window: 950_000,
        deferral_ceiling: Some(900_000),
        active_tokens: 850_000,
    };
    let mut history = persisted;
    history.push(RolloutItem::CompactionControl(deferral.clone()));
    let fork_history = history.clone();
    session_b
        .record_initial_history(InitialHistory::Resumed(ResumedHistory {
            conversation_id: process_id,
            history,
        }))
        .await;

    // The resumed policy is in force before any request, and the pending
    // deferral was kept rather than discarded against a windowless context.
    let resumed = session_b.new_default_turn().await;
    assert_eq!(resumed.model_info.context_window, Some(1_000_000));
    assert_eq!(resumed.model_context_window(), Some(950_000));
    assert_eq!(resumed.model_info.auto_compact_token_limit(), Some(800_000));
    let second = session_b
        .services
        .models_manager
        .get_model_info("second-model", &turn_b.config)
        .await;
    assert_eq!(second.context_window, Some(250_000));
    let state = session_b.state.lock().await;
    assert_eq!(
        state.pressure.control(),
        &Control::Deferred(Deferral {
            model: deferral.model,
            effective_context_window: 950_000,
            ceiling: 900_000,
        })
    );
    drop(state);

    let (fork, _, _fork_events) = make_session_and_context_with_rx().await;
    fork.record_initial_history(InitialHistory::Forked(fork_history))
        .await;
    let fork_turn = fork.new_default_turn().await;
    assert_eq!(fork_turn.model_info.context_window, Some(1_000_000));
    let second = fork
        .services
        .models_manager
        .get_model_info("second-model", &fork_turn.config)
        .await;
    assert_eq!(second.context_window, Some(250_000));
}

fn user_message(text: &str) -> ResponseItem {
    ResponseItem::Message {
        id: None,
        role: "user".to_string(),
        content: vec![ContentItem::InputText {
            text: text.to_string(),
        }],
        end_turn: None,
        phase: None,
    }
}

fn assistant_message(text: &str) -> ResponseItem {
    ResponseItem::Message {
        id: None,
        role: "assistant".to_string(),
        content: vec![ContentItem::OutputText {
            text: text.to_string(),
        }],
        end_turn: None,
        phase: None,
    }
}

#[tokio::test]
async fn reconstruction_uses_compaction_count_as_durable_pressure_window_identity() {
    let (session, turn_context) = make_session_and_context().await;
    let current = CompactionControlItem {
        window_number: 2,
        window_id: "process-local-id".to_string(),
        action: CompactionControlAction::DeferOnce,
        model: turn_context.model_info.slug.clone(),
        effective_context_window: turn_context.model_context_window().unwrap_or(128_000),
        deferral_ceiling: Some(100_000),
        active_tokens: 90_000,
    };
    let rollout_items = vec![
        RolloutItem::CompactionControl(CompactionControlItem {
            window_number: 0,
            ..current.clone()
        }),
        RolloutItem::Compacted(CompactedItem {
            message: "first".to_string(),
            replacement_history: Vec::new(),
        }),
        RolloutItem::Compacted(CompactedItem {
            message: "second".to_string(),
            replacement_history: Vec::new(),
        }),
        RolloutItem::CompactionControl(current.clone()),
    ];

    let reconstructed = session
        .reconstruct_history_from_rollout(&turn_context, &rollout_items)
        .await;

    assert_eq!(reconstructed.pressure_window_number, 2);
    assert_eq!(reconstructed.compaction_control, Some(current));
    assert!(reconstructed.deferral_used);

    {
        let mut state = session.state.lock().await;
        assert!(state.pressure.claim_reminder());
    }
    session
        .apply_rollout_reconstruction(&turn_context, &rollout_items)
        .await;
    let state = session.state.lock().await;
    assert_eq!(state.pressure.window_number(), 2);
    assert!(!state.pressure.reminder_claimed());
}

#[tokio::test]
async fn record_initial_history_resumed_bare_turn_context_does_not_hydrate_previous_turn_settings()
{
    let (session, turn_context) = make_session_and_context().await;
    let previous_model = "previous-rollout-model";
    let previous_context_item = TurnContextItem {
        model_provider: turn_context.config.model_provider_id.clone(),
        turn_id: Some(turn_context.sub_id.clone()),
        trace_id: turn_context.trace_id.clone(),
        cwd: turn_context.cwd.clone(),
        current_date: turn_context.current_date.clone(),
        timezone: turn_context.timezone.clone(),
        approval_policy: turn_context.approval_policy.value(),
        vfs_policy: turn_context.vfs_policy.clone(),
        socket_policy: turn_context.socket_policy,
        network: None,
        model: previous_model.to_string(),
        personality: turn_context.personality,
        collaboration_mode: Some(turn_context.collaboration_mode.clone()),

        effort: turn_context.reasoning_effort,
        summary: turn_context.reasoning_summary,
        user_instructions: None,
        developer_instructions: None,
        final_output_json_schema: None,
        truncation_policy: Some(turn_context.truncation_policy.into()),
    };
    let rollout_items = vec![RolloutItem::TurnContext(previous_context_item)];

    session
        .record_initial_history(InitialHistory::Resumed(ResumedHistory {
            conversation_id: ProcessId::default(),
            history: rollout_items,
        }))
        .await;

    assert_eq!(session.previous_turn_settings().await, None);
    assert!(session.reference_context_item().await.is_none());
}

#[tokio::test]
async fn record_initial_history_resumed_hydrates_previous_turn_settings_from_lifecycle_turn_with_missing_turn_context_id()
 {
    let (session, turn_context) = make_session_and_context().await;
    let previous_model = "previous-rollout-model";
    let mut previous_context_item = TurnContextItem {
        model_provider: turn_context.config.model_provider_id.clone(),
        turn_id: Some(turn_context.sub_id.clone()),
        trace_id: turn_context.trace_id.clone(),
        cwd: turn_context.cwd.clone(),
        current_date: turn_context.current_date.clone(),
        timezone: turn_context.timezone.clone(),
        approval_policy: turn_context.approval_policy.value(),
        vfs_policy: turn_context.vfs_policy.clone(),
        socket_policy: turn_context.socket_policy,
        network: None,
        model: previous_model.to_string(),
        personality: turn_context.personality,
        collaboration_mode: Some(turn_context.collaboration_mode.clone()),

        effort: turn_context.reasoning_effort,
        summary: turn_context.reasoning_summary,
        user_instructions: None,
        developer_instructions: None,
        final_output_json_schema: None,
        truncation_policy: Some(turn_context.truncation_policy.into()),
    };
    let turn_id = previous_context_item
        .turn_id
        .clone()
        .expect("turn context should have turn_id");
    previous_context_item.turn_id = None;

    let rollout_items = vec![
        RolloutItem::EventMsg(EventMsg::TurnStarted(
            chaos_ipc::protocol::TurnStartedEvent {
                turn_id: turn_id.clone(),
                model_context_window: Some(128_000),
                collaboration_mode_kind: ModeKind::Default,
            },
        )),
        RolloutItem::EventMsg(EventMsg::UserMessage(
            chaos_ipc::protocol::UserMessageEvent {
                message: "seed".to_string(),
                images: None,
                local_images: Vec::new(),
                text_elements: Vec::new(),
            },
        )),
        RolloutItem::TurnContext(previous_context_item),
        RolloutItem::EventMsg(EventMsg::TurnComplete(
            chaos_ipc::protocol::TurnCompleteEvent {
                turn_id,
                last_agent_message: None,
            },
        )),
    ];

    session
        .record_initial_history(InitialHistory::Resumed(ResumedHistory {
            conversation_id: ProcessId::default(),
            history: rollout_items,
        }))
        .await;

    assert_eq!(
        session.previous_turn_settings().await,
        Some(PreviousTurnSettings {
            model: previous_model.to_string(),
        })
    );
}

#[tokio::test]
async fn reconstruct_history_rollback_keeps_history_and_metadata_in_sync_for_completed_turns() {
    let (session, turn_context) = make_session_and_context().await;
    let first_context_item = turn_context.to_turn_context_item();
    let first_turn_id = first_context_item
        .turn_id
        .clone()
        .expect("turn context should have turn_id");
    let mut rolled_back_context_item = first_context_item.clone();
    rolled_back_context_item.turn_id = Some("rolled-back-turn".to_string());
    rolled_back_context_item.model = "rolled-back-model".to_string();
    let rolled_back_turn_id = rolled_back_context_item
        .turn_id
        .clone()
        .expect("turn context should have turn_id");
    let turn_one_user = user_message("turn 1 user");
    let turn_one_assistant = assistant_message("turn 1 assistant");
    let turn_two_user = user_message("turn 2 user");
    let turn_two_assistant = assistant_message("turn 2 assistant");

    let rollout_items = vec![
        RolloutItem::EventMsg(EventMsg::TurnStarted(
            chaos_ipc::protocol::TurnStartedEvent {
                turn_id: first_turn_id.clone(),
                model_context_window: Some(128_000),
                collaboration_mode_kind: ModeKind::Default,
            },
        )),
        RolloutItem::EventMsg(EventMsg::UserMessage(
            chaos_ipc::protocol::UserMessageEvent {
                message: "turn 1 user".to_string(),
                images: None,
                local_images: Vec::new(),
                text_elements: Vec::new(),
            },
        )),
        RolloutItem::TurnContext(first_context_item.clone()),
        RolloutItem::ResponseItem(turn_one_user.clone()),
        RolloutItem::ResponseItem(turn_one_assistant.clone()),
        RolloutItem::EventMsg(EventMsg::TurnComplete(
            chaos_ipc::protocol::TurnCompleteEvent {
                turn_id: first_turn_id,
                last_agent_message: None,
            },
        )),
        RolloutItem::EventMsg(EventMsg::TurnStarted(
            chaos_ipc::protocol::TurnStartedEvent {
                turn_id: rolled_back_turn_id.clone(),
                model_context_window: Some(128_000),
                collaboration_mode_kind: ModeKind::Default,
            },
        )),
        RolloutItem::EventMsg(EventMsg::UserMessage(
            chaos_ipc::protocol::UserMessageEvent {
                message: "turn 2 user".to_string(),
                images: None,
                local_images: Vec::new(),
                text_elements: Vec::new(),
            },
        )),
        RolloutItem::TurnContext(rolled_back_context_item),
        RolloutItem::ResponseItem(turn_two_user),
        RolloutItem::ResponseItem(turn_two_assistant),
        RolloutItem::EventMsg(EventMsg::TurnComplete(
            chaos_ipc::protocol::TurnCompleteEvent {
                turn_id: rolled_back_turn_id,
                last_agent_message: None,
            },
        )),
        RolloutItem::EventMsg(EventMsg::ProcessRolledBack(
            chaos_ipc::protocol::ProcessRolledBackEvent { num_turns: 1 },
        )),
    ];

    let reconstructed = session
        .reconstruct_history_from_rollout(&turn_context, &rollout_items)
        .await;

    assert_eq!(
        reconstructed.history,
        vec![turn_one_user, turn_one_assistant]
    );
    assert_eq!(
        reconstructed.previous_turn_settings,
        Some(PreviousTurnSettings {
            model: turn_context.model_info.slug.clone(),
        })
    );
    assert_eq!(
        serde_json::to_value(reconstructed.reference_context_item)
            .expect("serialize reconstructed reference context item"),
        serde_json::to_value(Some(first_context_item))
            .expect("serialize expected reference context item")
    );
}

#[tokio::test]
async fn reconstruct_history_rollback_keeps_history_and_metadata_in_sync_for_incomplete_turn() {
    let (session, turn_context) = make_session_and_context().await;
    let first_context_item = turn_context.to_turn_context_item();
    let first_turn_id = first_context_item
        .turn_id
        .clone()
        .expect("turn context should have turn_id");
    let incomplete_turn_id = "incomplete-rolled-back-turn".to_string();
    let turn_one_user = user_message("turn 1 user");
    let turn_one_assistant = assistant_message("turn 1 assistant");
    let turn_two_user = user_message("turn 2 user");

    let rollout_items = vec![
        RolloutItem::EventMsg(EventMsg::TurnStarted(
            chaos_ipc::protocol::TurnStartedEvent {
                turn_id: first_turn_id.clone(),
                model_context_window: Some(128_000),
                collaboration_mode_kind: ModeKind::Default,
            },
        )),
        RolloutItem::EventMsg(EventMsg::UserMessage(
            chaos_ipc::protocol::UserMessageEvent {
                message: "turn 1 user".to_string(),
                images: None,
                local_images: Vec::new(),
                text_elements: Vec::new(),
            },
        )),
        RolloutItem::TurnContext(first_context_item.clone()),
        RolloutItem::ResponseItem(turn_one_user.clone()),
        RolloutItem::ResponseItem(turn_one_assistant.clone()),
        RolloutItem::EventMsg(EventMsg::TurnComplete(
            chaos_ipc::protocol::TurnCompleteEvent {
                turn_id: first_turn_id,
                last_agent_message: None,
            },
        )),
        RolloutItem::EventMsg(EventMsg::TurnStarted(
            chaos_ipc::protocol::TurnStartedEvent {
                turn_id: incomplete_turn_id,
                model_context_window: Some(128_000),
                collaboration_mode_kind: ModeKind::Default,
            },
        )),
        RolloutItem::EventMsg(EventMsg::UserMessage(
            chaos_ipc::protocol::UserMessageEvent {
                message: "turn 2 user".to_string(),
                images: None,
                local_images: Vec::new(),
                text_elements: Vec::new(),
            },
        )),
        RolloutItem::ResponseItem(turn_two_user),
        RolloutItem::EventMsg(EventMsg::ProcessRolledBack(
            chaos_ipc::protocol::ProcessRolledBackEvent { num_turns: 1 },
        )),
    ];

    let reconstructed = session
        .reconstruct_history_from_rollout(&turn_context, &rollout_items)
        .await;

    assert_eq!(
        reconstructed.history,
        vec![turn_one_user, turn_one_assistant]
    );
    assert_eq!(
        reconstructed.previous_turn_settings,
        Some(PreviousTurnSettings {
            model: turn_context.model_info.slug.clone(),
        })
    );
    assert_eq!(
        serde_json::to_value(reconstructed.reference_context_item)
            .expect("serialize reconstructed reference context item"),
        serde_json::to_value(Some(first_context_item))
            .expect("serialize expected reference context item")
    );
}

#[tokio::test]
async fn reconstruct_history_rollback_skips_non_user_turns_for_history_and_metadata() {
    let (session, turn_context) = make_session_and_context().await;
    let first_context_item = turn_context.to_turn_context_item();
    let first_turn_id = first_context_item
        .turn_id
        .clone()
        .expect("turn context should have turn_id");
    let second_turn_id = "rolled-back-user-turn".to_string();
    let standalone_turn_id = "standalone-turn".to_string();
    let turn_one_user = user_message("turn 1 user");
    let turn_one_assistant = assistant_message("turn 1 assistant");
    let turn_two_user = user_message("turn 2 user");
    let turn_two_assistant = assistant_message("turn 2 assistant");
    let standalone_assistant = assistant_message("standalone assistant");

    let rollout_items = vec![
        RolloutItem::EventMsg(EventMsg::TurnStarted(
            chaos_ipc::protocol::TurnStartedEvent {
                turn_id: first_turn_id.clone(),
                model_context_window: Some(128_000),
                collaboration_mode_kind: ModeKind::Default,
            },
        )),
        RolloutItem::EventMsg(EventMsg::UserMessage(
            chaos_ipc::protocol::UserMessageEvent {
                message: "turn 1 user".to_string(),
                images: None,
                local_images: Vec::new(),
                text_elements: Vec::new(),
            },
        )),
        RolloutItem::TurnContext(first_context_item.clone()),
        RolloutItem::ResponseItem(turn_one_user.clone()),
        RolloutItem::ResponseItem(turn_one_assistant.clone()),
        RolloutItem::EventMsg(EventMsg::TurnComplete(
            chaos_ipc::protocol::TurnCompleteEvent {
                turn_id: first_turn_id,
                last_agent_message: None,
            },
        )),
        RolloutItem::EventMsg(EventMsg::TurnStarted(
            chaos_ipc::protocol::TurnStartedEvent {
                turn_id: second_turn_id.clone(),
                model_context_window: Some(128_000),
                collaboration_mode_kind: ModeKind::Default,
            },
        )),
        RolloutItem::EventMsg(EventMsg::UserMessage(
            chaos_ipc::protocol::UserMessageEvent {
                message: "turn 2 user".to_string(),
                images: None,
                local_images: Vec::new(),
                text_elements: Vec::new(),
            },
        )),
        RolloutItem::ResponseItem(turn_two_user),
        RolloutItem::ResponseItem(turn_two_assistant),
        RolloutItem::EventMsg(EventMsg::TurnComplete(
            chaos_ipc::protocol::TurnCompleteEvent {
                turn_id: second_turn_id,
                last_agent_message: None,
            },
        )),
        RolloutItem::EventMsg(EventMsg::TurnStarted(
            chaos_ipc::protocol::TurnStartedEvent {
                turn_id: standalone_turn_id.clone(),
                model_context_window: Some(128_000),
                collaboration_mode_kind: ModeKind::Default,
            },
        )),
        RolloutItem::ResponseItem(standalone_assistant),
        RolloutItem::EventMsg(EventMsg::TurnComplete(
            chaos_ipc::protocol::TurnCompleteEvent {
                turn_id: standalone_turn_id,
                last_agent_message: None,
            },
        )),
        RolloutItem::EventMsg(EventMsg::ProcessRolledBack(
            chaos_ipc::protocol::ProcessRolledBackEvent { num_turns: 1 },
        )),
    ];

    let reconstructed = session
        .reconstruct_history_from_rollout(&turn_context, &rollout_items)
        .await;

    assert_eq!(
        reconstructed.history,
        vec![turn_one_user, turn_one_assistant]
    );
    assert_eq!(
        reconstructed.previous_turn_settings,
        Some(PreviousTurnSettings {
            model: turn_context.model_info.slug.clone(),
        })
    );
    assert_eq!(
        serde_json::to_value(reconstructed.reference_context_item)
            .expect("serialize reconstructed reference context item"),
        serde_json::to_value(Some(first_context_item))
            .expect("serialize expected reference context item")
    );
}

#[tokio::test]
async fn reconstruct_history_rollback_clears_history_and_metadata_when_exceeding_user_turns() {
    let (session, turn_context) = make_session_and_context().await;
    let only_context_item = turn_context.to_turn_context_item();
    let only_turn_id = only_context_item
        .turn_id
        .clone()
        .expect("turn context should have turn_id");
    let rollout_items = vec![
        RolloutItem::EventMsg(EventMsg::TurnStarted(
            chaos_ipc::protocol::TurnStartedEvent {
                turn_id: only_turn_id.clone(),
                model_context_window: Some(128_000),
                collaboration_mode_kind: ModeKind::Default,
            },
        )),
        RolloutItem::EventMsg(EventMsg::UserMessage(
            chaos_ipc::protocol::UserMessageEvent {
                message: "only user".to_string(),
                images: None,
                local_images: Vec::new(),
                text_elements: Vec::new(),
            },
        )),
        RolloutItem::TurnContext(only_context_item),
        RolloutItem::ResponseItem(user_message("only user")),
        RolloutItem::ResponseItem(assistant_message("only assistant")),
        RolloutItem::EventMsg(EventMsg::TurnComplete(
            chaos_ipc::protocol::TurnCompleteEvent {
                turn_id: only_turn_id,
                last_agent_message: None,
            },
        )),
        RolloutItem::EventMsg(EventMsg::ProcessRolledBack(
            chaos_ipc::protocol::ProcessRolledBackEvent { num_turns: 99 },
        )),
    ];

    let reconstructed = session
        .reconstruct_history_from_rollout(&turn_context, &rollout_items)
        .await;

    assert_eq!(reconstructed.history, Vec::new());
    assert_eq!(reconstructed.previous_turn_settings, None);
    assert!(reconstructed.reference_context_item.is_none());
}

#[tokio::test]
async fn record_initial_history_resumed_rollback_skips_only_user_turns() {
    let (session, turn_context) = make_session_and_context().await;
    let previous_context_item = turn_context.to_turn_context_item();
    let user_turn_id = previous_context_item
        .turn_id
        .clone()
        .expect("turn context should have turn_id");
    let standalone_turn_id = "standalone-task-turn".to_string();
    let rollout_items = vec![
        RolloutItem::EventMsg(EventMsg::TurnStarted(
            chaos_ipc::protocol::TurnStartedEvent {
                turn_id: user_turn_id.clone(),
                model_context_window: Some(128_000),
                collaboration_mode_kind: ModeKind::Default,
            },
        )),
        RolloutItem::EventMsg(EventMsg::UserMessage(
            chaos_ipc::protocol::UserMessageEvent {
                message: "seed".to_string(),
                images: None,
                local_images: Vec::new(),
                text_elements: Vec::new(),
            },
        )),
        RolloutItem::TurnContext(previous_context_item),
        RolloutItem::EventMsg(EventMsg::TurnComplete(
            chaos_ipc::protocol::TurnCompleteEvent {
                turn_id: user_turn_id,
                last_agent_message: None,
            },
        )),
        // Standalone task turn (no UserMessage) should not consume rollback skips.
        RolloutItem::EventMsg(EventMsg::TurnStarted(
            chaos_ipc::protocol::TurnStartedEvent {
                turn_id: standalone_turn_id.clone(),
                model_context_window: Some(128_000),
                collaboration_mode_kind: ModeKind::Default,
            },
        )),
        RolloutItem::EventMsg(EventMsg::TurnComplete(
            chaos_ipc::protocol::TurnCompleteEvent {
                turn_id: standalone_turn_id,
                last_agent_message: None,
            },
        )),
        RolloutItem::EventMsg(EventMsg::ProcessRolledBack(
            chaos_ipc::protocol::ProcessRolledBackEvent { num_turns: 1 },
        )),
    ];

    session
        .record_initial_history(InitialHistory::Resumed(ResumedHistory {
            conversation_id: ProcessId::default(),
            history: rollout_items,
        }))
        .await;

    assert_eq!(session.previous_turn_settings().await, None);
    assert!(session.reference_context_item().await.is_none());
}

#[tokio::test]
async fn record_initial_history_resumed_rollback_drops_incomplete_user_turn_compaction_metadata() {
    let (session, turn_context) = make_session_and_context().await;
    let previous_context_item = turn_context.to_turn_context_item();
    let previous_turn_id = previous_context_item
        .turn_id
        .clone()
        .expect("turn context should have turn_id");
    let incomplete_turn_id = "incomplete-compacted-user-turn".to_string();

    let rollout_items = vec![
        RolloutItem::EventMsg(EventMsg::TurnStarted(
            chaos_ipc::protocol::TurnStartedEvent {
                turn_id: previous_turn_id.clone(),
                model_context_window: Some(128_000),
                collaboration_mode_kind: ModeKind::Default,
            },
        )),
        RolloutItem::EventMsg(EventMsg::UserMessage(
            chaos_ipc::protocol::UserMessageEvent {
                message: "seed".to_string(),
                images: None,
                local_images: Vec::new(),
                text_elements: Vec::new(),
            },
        )),
        RolloutItem::TurnContext(previous_context_item.clone()),
        RolloutItem::EventMsg(EventMsg::TurnComplete(
            chaos_ipc::protocol::TurnCompleteEvent {
                turn_id: previous_turn_id,
                last_agent_message: None,
            },
        )),
        RolloutItem::EventMsg(EventMsg::TurnStarted(
            chaos_ipc::protocol::TurnStartedEvent {
                turn_id: incomplete_turn_id,
                model_context_window: Some(128_000),
                collaboration_mode_kind: ModeKind::Default,
            },
        )),
        RolloutItem::EventMsg(EventMsg::UserMessage(
            chaos_ipc::protocol::UserMessageEvent {
                message: "rolled back".to_string(),
                images: None,
                local_images: Vec::new(),
                text_elements: Vec::new(),
            },
        )),
        RolloutItem::Compacted(CompactedItem {
            message: String::new(),
            replacement_history: Vec::new(),
        }),
        RolloutItem::EventMsg(EventMsg::ProcessRolledBack(
            chaos_ipc::protocol::ProcessRolledBackEvent { num_turns: 1 },
        )),
    ];

    session
        .record_initial_history(InitialHistory::Resumed(ResumedHistory {
            conversation_id: ProcessId::default(),
            history: rollout_items,
        }))
        .await;

    assert_eq!(
        session.previous_turn_settings().await,
        Some(PreviousTurnSettings {
            model: turn_context.model_info.slug.clone(),
        })
    );
    assert_eq!(
        serde_json::to_value(session.reference_context_item().await)
            .expect("serialize seeded reference context item"),
        serde_json::to_value(Some(previous_context_item))
            .expect("serialize expected reference context item")
    );
}

#[tokio::test]
async fn record_initial_history_resumed_bare_turn_context_does_not_seed_reference_context_item() {
    let (session, turn_context) = make_session_and_context().await;
    let previous_context_item = turn_context.to_turn_context_item();
    let rollout_items = vec![RolloutItem::TurnContext(previous_context_item.clone())];

    session
        .record_initial_history(InitialHistory::Resumed(ResumedHistory {
            conversation_id: ProcessId::default(),
            history: rollout_items,
        }))
        .await;

    assert!(session.reference_context_item().await.is_none());
}

#[tokio::test]
async fn record_initial_history_resumed_does_not_seed_reference_context_item_after_compaction() {
    let (session, turn_context) = make_session_and_context().await;
    let previous_context_item = turn_context.to_turn_context_item();
    let rollout_items = vec![
        RolloutItem::TurnContext(previous_context_item),
        RolloutItem::Compacted(CompactedItem {
            message: String::new(),
            replacement_history: Vec::new(),
        }),
    ];

    session
        .record_initial_history(InitialHistory::Resumed(ResumedHistory {
            conversation_id: ProcessId::default(),
            history: rollout_items,
        }))
        .await;

    assert_eq!(session.previous_turn_settings().await, None);
    assert!(session.reference_context_item().await.is_none());
}

#[tokio::test]
async fn record_initial_history_resumed_turn_context_after_compaction_reestablishes_reference_context_item()
 {
    let (session, turn_context) = make_session_and_context().await;
    let previous_model = "previous-rollout-model";
    let previous_context_item = TurnContextItem {
        model_provider: turn_context.config.model_provider_id.clone(),
        turn_id: Some(turn_context.sub_id.clone()),
        trace_id: turn_context.trace_id.clone(),
        cwd: turn_context.cwd.clone(),
        current_date: turn_context.current_date.clone(),
        timezone: turn_context.timezone.clone(),
        approval_policy: turn_context.approval_policy.value(),
        vfs_policy: turn_context.vfs_policy.clone(),
        socket_policy: turn_context.socket_policy,
        network: None,
        model: previous_model.to_string(),
        personality: turn_context.personality,
        collaboration_mode: Some(turn_context.collaboration_mode.clone()),

        effort: turn_context.reasoning_effort,
        summary: turn_context.reasoning_summary,
        user_instructions: None,
        developer_instructions: None,
        final_output_json_schema: None,
        truncation_policy: Some(turn_context.truncation_policy.into()),
    };
    let previous_turn_id = previous_context_item
        .turn_id
        .clone()
        .expect("turn context should have turn_id");
    let rollout_items = vec![
        RolloutItem::EventMsg(EventMsg::TurnStarted(
            chaos_ipc::protocol::TurnStartedEvent {
                turn_id: previous_turn_id.clone(),
                model_context_window: Some(128_000),
                collaboration_mode_kind: ModeKind::Default,
            },
        )),
        RolloutItem::EventMsg(EventMsg::UserMessage(
            chaos_ipc::protocol::UserMessageEvent {
                message: "seed".to_string(),
                images: None,
                local_images: Vec::new(),
                text_elements: Vec::new(),
            },
        )),
        // Compaction clears baseline until a later TurnContextItem re-establishes it.
        RolloutItem::Compacted(CompactedItem {
            message: String::new(),
            replacement_history: Vec::new(),
        }),
        RolloutItem::TurnContext(previous_context_item),
        RolloutItem::EventMsg(EventMsg::TurnComplete(
            chaos_ipc::protocol::TurnCompleteEvent {
                turn_id: previous_turn_id,
                last_agent_message: None,
            },
        )),
    ];

    session
        .record_initial_history(InitialHistory::Resumed(ResumedHistory {
            conversation_id: ProcessId::default(),
            history: rollout_items,
        }))
        .await;

    assert_eq!(
        session.previous_turn_settings().await,
        Some(PreviousTurnSettings {
            model: previous_model.to_string(),
        })
    );
    assert_eq!(
        serde_json::to_value(session.reference_context_item().await)
            .expect("serialize seeded reference context item"),
        serde_json::to_value(Some(TurnContextItem {
            model_provider: turn_context.config.model_provider_id.clone(),
            turn_id: Some(turn_context.sub_id.clone()),
            trace_id: turn_context.trace_id.clone(),
            cwd: turn_context.cwd.clone(),
            current_date: turn_context.current_date.clone(),
            timezone: turn_context.timezone.clone(),
            approval_policy: turn_context.approval_policy.value(),
            vfs_policy: turn_context.vfs_policy.clone(),
            socket_policy: turn_context.socket_policy,
            network: None,
            model: previous_model.to_string(),
            personality: turn_context.personality,
            collaboration_mode: Some(turn_context.collaboration_mode.clone()),

            effort: turn_context.reasoning_effort,
            summary: turn_context.reasoning_summary,
            user_instructions: None,
            developer_instructions: None,
            final_output_json_schema: None,
            truncation_policy: Some(turn_context.truncation_policy.into()),
        }))
        .expect("serialize expected reference context item")
    );
}

#[tokio::test]
async fn record_initial_history_resumed_aborted_turn_clears_active_turn_for_compaction_accounting()
{
    let (session, turn_context) = make_session_and_context().await;
    let previous_model = "previous-rollout-model";
    let previous_context_item = TurnContextItem {
        model_provider: turn_context.config.model_provider_id.clone(),
        turn_id: Some(turn_context.sub_id.clone()),
        trace_id: turn_context.trace_id.clone(),
        cwd: turn_context.cwd.clone(),
        current_date: turn_context.current_date.clone(),
        timezone: turn_context.timezone.clone(),
        approval_policy: turn_context.approval_policy.value(),
        vfs_policy: turn_context.vfs_policy.clone(),
        socket_policy: turn_context.socket_policy,
        network: None,
        model: previous_model.to_string(),
        personality: turn_context.personality,
        collaboration_mode: Some(turn_context.collaboration_mode.clone()),

        effort: turn_context.reasoning_effort,
        summary: turn_context.reasoning_summary,
        user_instructions: None,
        developer_instructions: None,
        final_output_json_schema: None,
        truncation_policy: Some(turn_context.truncation_policy.into()),
    };
    let previous_turn_id = previous_context_item
        .turn_id
        .clone()
        .expect("turn context should have turn_id");
    let aborted_turn_id = "aborted-turn".to_string();

    let rollout_items = vec![
        RolloutItem::EventMsg(EventMsg::TurnStarted(
            chaos_ipc::protocol::TurnStartedEvent {
                turn_id: previous_turn_id.clone(),
                model_context_window: Some(128_000),
                collaboration_mode_kind: ModeKind::Default,
            },
        )),
        RolloutItem::EventMsg(EventMsg::UserMessage(
            chaos_ipc::protocol::UserMessageEvent {
                message: "seed".to_string(),
                images: None,
                local_images: Vec::new(),
                text_elements: Vec::new(),
            },
        )),
        RolloutItem::TurnContext(previous_context_item),
        RolloutItem::EventMsg(EventMsg::TurnComplete(
            chaos_ipc::protocol::TurnCompleteEvent {
                turn_id: previous_turn_id,
                last_agent_message: None,
            },
        )),
        RolloutItem::EventMsg(EventMsg::TurnStarted(
            chaos_ipc::protocol::TurnStartedEvent {
                turn_id: aborted_turn_id.clone(),
                model_context_window: Some(128_000),
                collaboration_mode_kind: ModeKind::Default,
            },
        )),
        RolloutItem::EventMsg(EventMsg::UserMessage(
            chaos_ipc::protocol::UserMessageEvent {
                message: "aborted".to_string(),
                images: None,
                local_images: Vec::new(),
                text_elements: Vec::new(),
            },
        )),
        RolloutItem::EventMsg(EventMsg::TurnAborted(
            chaos_ipc::protocol::TurnAbortedEvent {
                turn_id: aborted_turn_id,
                reason: TurnAbortReason::Interrupted,
            },
        )),
        RolloutItem::Compacted(CompactedItem {
            message: String::new(),
            replacement_history: Vec::new(),
        }),
    ];

    session
        .record_initial_history(InitialHistory::Resumed(ResumedHistory {
            conversation_id: ProcessId::default(),
            history: rollout_items,
        }))
        .await;

    assert_eq!(
        session.previous_turn_settings().await,
        Some(PreviousTurnSettings {
            model: previous_model.to_string(),
        })
    );
    assert!(session.reference_context_item().await.is_none());
}

async fn configure_bounded_million_window_session(
    session: &std::sync::Arc<Session>,
    model_override: Option<&str>,
) {
    use crate::config::AgentCompactionControl;

    let mut state = session.state.lock().await;
    if let Some(model) = model_override {
        state
            .session_configuration
            .collaboration_mode
            .settings
            .model = model.to_string();
    }
    let mut config = (*state.session_configuration.original_config_do_not_use).clone();
    config.agent_compaction_control = AgentCompactionControl::Bounded;
    config.model_context_window = Some(1_000_000);
    config.model_auto_compact_token_limit = Some(400_000);
    state.session_configuration.original_config_do_not_use = std::sync::Arc::new(config);
}

fn set_active_tokens(state: &mut crate::state::SessionState, active_tokens: i64) {
    use chaos_ipc::protocol::TokenUsage;
    use chaos_ipc::protocol::TokenUsageInfo;

    state.set_token_info(Some(TokenUsageInfo {
        total_token_usage: TokenUsage::default(),
        last_token_usage: TokenUsage {
            total_tokens: active_tokens,
            ..Default::default()
        },
        model_context_window: Some(950_000),
    }));
}

fn extract_latest_compaction_reflex_window_id(items: &[ResponseItem]) -> Option<String> {
    items.iter().rev().find_map(|item| match item {
        ResponseItem::Message { role, content, .. } if role == "system" => {
            content.iter().find_map(|content| match content {
                ContentItem::InputText { text } if text.starts_with("<compaction_reflex ") => {
                    let rest = text.strip_prefix("<compaction_reflex window_id=\"")?;
                    let (window_id, _) = rest.split_once('"')?;
                    Some(window_id.to_string())
                }
                _ => None,
            })
        }
        _ => None,
    })
}

async fn invoke_compaction_control(
    session: &std::sync::Arc<Session>,
    turn: &std::sync::Arc<TurnContext>,
    action: &str,
    window_id: Option<&str>,
) -> Result<crate::tools::context::FunctionToolOutput, crate::function_tool::FunctionCallError> {
    use crate::tools::context::ToolInvocation;
    use crate::tools::context::ToolPayload;
    use crate::tools::handlers::CompactionControlHandler;
    use crate::tools::registry::ToolHandler;

    let arguments = match window_id {
        Some(window_id) => serde_json::json!({
            "action": action,
            "window_id": window_id,
        }),
        None => serde_json::json!({
            "action": action,
        }),
    };
    CompactionControlHandler
        .handle(ToolInvocation {
            session: std::sync::Arc::clone(session),
            turn: std::sync::Arc::clone(turn),
            tracker: std::sync::Arc::new(tokio::sync::Mutex::new(
                crate::turn_diff_tracker::TurnDiffTracker::default(),
            )),
            call_id: format!("call-{action}"),
            tool_name: "compaction_control".to_string(),
            tool_namespace: None,
            payload: ToolPayload::Function {
                arguments: arguments.to_string(),
            },
        })
        .await
}

#[tokio::test]
async fn resumed_session_preserves_reflex_window_id_and_claim_across_compaction_and_model_switch() {
    use crate::chaos::tests::attach_rollout_recorder;
    use crate::chaos::tests::make_session_and_context_with_rx;
    use crate::function_tool::FunctionCallError;
    use chaos_context::pressure::Control;
    use chaos_context::pressure::Deferral;

    // Session A advances once through compaction (window 0 -> 1), enters the
    // reserve band at the end of a turn, and persists `<compaction_reflex>`.
    let (session_a, _, _events_a) = make_session_and_context_with_rx().await;
    configure_bounded_million_window_session(&session_a, None).await;
    let process_id = attach_rollout_recorder(&session_a).await;
    let turn_a = session_a.new_default_turn().await;

    session_a
        .replace_compacted_history(
            vec![user_message("distilled summary")],
            Some(turn_a.to_turn_context_item()),
            CompactedItem {
                message: "distilled summary".to_string(),
                replacement_history: vec![user_message("distilled summary")],
            },
        )
        .await;
    {
        let mut state = session_a.state.lock().await;
        assert_eq!(state.pressure.window_number(), 1);
        set_active_tokens(&mut state, 320_000);
    }
    let (_, injected_a, _) = session_a
        .maybe_inject_compaction_reflex(turn_a.as_ref())
        .await;
    assert!(injected_a);
    session_a.flush_rollout().await;

    let history_a = session_a.clone_history().await;
    let noticed_window_id = extract_latest_compaction_reflex_window_id(history_a.raw_items())
        .expect("compaction reflex persisted with window_id");
    let recorder_a = session_a
        .services
        .rollout
        .lock()
        .await
        .clone()
        .expect("session A has a rollout recorder");
    let persisted_after_reflex = recorder_a.snapshot_rollout_items();

    // Session B resumes in a fresh process: window_id and reminder_claimed both
    // survive, no duplicate reflex fires, and `defer_once` with the noticed id succeeds.
    let (session_b, _, _events_b) = make_session_and_context_with_rx().await;
    configure_bounded_million_window_session(&session_b, None).await;
    attach_rollout_recorder(&session_b).await;
    session_b
        .record_initial_history(InitialHistory::Resumed(ResumedHistory {
            conversation_id: process_id,
            history: persisted_after_reflex.clone(),
        }))
        .await;
    {
        let mut state = session_b.state.lock().await;
        assert_eq!(state.pressure.window_number(), 1);
        assert_eq!(state.pressure.window_id().to_string(), noticed_window_id);
        assert!(state.pressure.reminder_claimed());
        assert!(!state.pressure.deferral_used());
        set_active_tokens(&mut state, 320_000);
    }
    let turn_b = session_b.new_default_turn().await;
    let (_, duplicate_injected, _) = session_b
        .maybe_inject_compaction_reflex(turn_b.as_ref())
        .await;
    assert!(
        !duplicate_injected,
        "resumed window must not emit a duplicate reflex"
    );

    invoke_compaction_control(
        &session_b,
        &turn_b,
        "defer_once",
        Some(noticed_window_id.as_str()),
    )
    .await
    .expect("defer_once with the pre-resume window_id should succeed");
    {
        let state = session_b.state.lock().await;
        assert!(state.pressure.deferral_used());
        assert_eq!(
            state.pressure.control(),
            &Control::Deferred(Deferral {
                model: turn_b.model_info.slug.clone(),
                effective_context_window: 950_000,
                ceiling: 500_000,
            }),
        );
    }

    // `compact_now` supplying the pre-resume window_id also validates on a fresh resume.
    let (session_b_compact, _, _events_bc) = make_session_and_context_with_rx().await;
    configure_bounded_million_window_session(&session_b_compact, None).await;
    attach_rollout_recorder(&session_b_compact).await;
    session_b_compact
        .record_initial_history(InitialHistory::Resumed(ResumedHistory {
            conversation_id: process_id,
            history: persisted_after_reflex.clone(),
        }))
        .await;
    let turn_bc = session_b_compact.new_default_turn().await;
    invoke_compaction_control(
        &session_b_compact,
        &turn_bc,
        "compact_now",
        Some(noticed_window_id.as_str()),
    )
    .await
    .expect("compact_now with the pre-resume window_id should succeed");

    // Spend the deferral in the journal, then resume on a different model:
    // active control resets, but the window stays claimed and the deferral stays spent.
    let recorder_b = session_b
        .services
        .rollout
        .lock()
        .await
        .clone()
        .expect("session B has a rollout recorder");
    let mut persisted_after_deferral = persisted_after_reflex;
    persisted_after_deferral.extend(
        recorder_b
            .snapshot_rollout_items()
            .into_iter()
            .filter(|item| matches!(item, RolloutItem::CompactionControl(_))),
    );

    let (session_c, _, _events_c) = make_session_and_context_with_rx().await;
    configure_bounded_million_window_session(&session_c, Some("second-model")).await;
    attach_rollout_recorder(&session_c).await;
    session_c
        .record_initial_history(InitialHistory::Resumed(ResumedHistory {
            conversation_id: process_id,
            history: persisted_after_deferral.clone(),
        }))
        .await;
    {
        let mut state = session_c.state.lock().await;
        assert_eq!(state.pressure.window_id().to_string(), noticed_window_id);
        assert_eq!(state.pressure.control(), &Control::Normal);
        assert!(state.pressure.reminder_claimed());
        assert!(state.pressure.deferral_used());
        set_active_tokens(&mut state, 320_000);
    }
    let turn_c = session_c.new_default_turn().await;
    let (_, model_switch_injected, _) = session_c
        .maybe_inject_compaction_reflex(turn_c.as_ref())
        .await;
    assert!(!model_switch_injected);
    let Err(FunctionCallError::RespondToModel(message)) = invoke_compaction_control(
        &session_c,
        &turn_c,
        "defer_once",
        Some(noticed_window_id.as_str()),
    )
    .await
    else {
        panic!("spent deferral must remain spent after model switch and resume");
    };
    assert!(
        message.contains("already been used"),
        "unexpected refusal: {message}"
    );

    // Forking from the post-deferral parent rotates window_id, clears the reflex
    // claim and spent deferral, and keeps them clear across a subsequent resume of the fork.
    let (fork, _, _fork_events) = make_session_and_context_with_rx().await;
    configure_bounded_million_window_session(&fork, None).await;
    let fork_process_id = attach_rollout_recorder(&fork).await;
    fork.record_initial_history(InitialHistory::Forked(persisted_after_deferral))
        .await;
    let fork_window_id = {
        let state = fork.state.lock().await;
        assert_eq!(state.pressure.window_number(), 1);
        assert_ne!(state.pressure.window_id().to_string(), noticed_window_id);
        assert!(!state.pressure.reminder_claimed());
        assert!(!state.pressure.deferral_used());
        assert_eq!(state.pressure.control(), &Control::Normal);
        state.pressure.window_id().to_string()
    };
    let fork_recorder = fork
        .services
        .rollout
        .lock()
        .await
        .clone()
        .expect("fork has a rollout recorder");
    let fork_persisted = fork_recorder.snapshot_rollout_items();

    let (fork_resumed, _, _fork_resumed_events) = make_session_and_context_with_rx().await;
    configure_bounded_million_window_session(&fork_resumed, None).await;
    attach_rollout_recorder(&fork_resumed).await;
    fork_resumed
        .record_initial_history(InitialHistory::Resumed(ResumedHistory {
            conversation_id: fork_process_id,
            history: fork_persisted,
        }))
        .await;
    {
        let mut state = fork_resumed.state.lock().await;
        assert_eq!(state.pressure.window_number(), 1);
        assert_eq!(state.pressure.window_id().to_string(), fork_window_id);
        assert!(!state.pressure.reminder_claimed());
        assert!(!state.pressure.deferral_used());
        assert_eq!(state.pressure.control(), &Control::Normal);
        set_active_tokens(&mut state, 320_000);
    }
    let fork_resumed_turn = fork_resumed.new_default_turn().await;
    let (_, fork_injected, _) = fork_resumed
        .maybe_inject_compaction_reflex(fork_resumed_turn.as_ref())
        .await;
    assert!(
        fork_injected,
        "fork must still receive its own compaction reflex"
    );
    let fork_history = fork_resumed.clone_history().await;
    assert_eq!(
        extract_latest_compaction_reflex_window_id(fork_history.raw_items()),
        Some(fork_window_id.clone()),
    );
    invoke_compaction_control(
        &fork_resumed,
        &fork_resumed_turn,
        "defer_once",
        Some(fork_window_id.as_str()),
    )
    .await
    .expect("fork should accept its own one-time deferral");
}

#[tokio::test]
async fn rollback_of_turn_with_compaction_reflex_clears_reminder_claim_and_spoofed_text_is_ignored()
{
    use crate::chaos::submission_loop::handlers;
    use crate::chaos::tests::attach_rollout_recorder;
    use crate::chaos::tests::make_session_and_context_with_rx;

    let (session, _, _rx) = make_session_and_context_with_rx().await;
    configure_bounded_million_window_session(&session, None).await;
    let process_id = attach_rollout_recorder(&session).await;
    let turn = session.new_default_turn().await;
    let turn_id = turn.sub_id.clone();

    session
        .persist_rollout_items(&[
            RolloutItem::EventMsg(EventMsg::TurnStarted(
                chaos_ipc::protocol::TurnStartedEvent {
                    turn_id: turn_id.clone(),
                    model_context_window: Some(950_000),
                    collaboration_mode_kind: chaos_ipc::config_types::ModeKind::Default,
                },
            )),
            RolloutItem::TurnContext(turn.to_turn_context_item()),
        ])
        .await;
    session
        .record_conversation_items(
            turn.as_ref(),
            &[
                user_message("turn 1 user"),
                assistant_message("turn 1 reply"),
            ],
        )
        .await;
    let window_id = {
        let mut state = session.state.lock().await;
        set_active_tokens(&mut state, 320_000);
        state.pressure.window_id().to_string()
    };
    let (_, injected, _) = session.maybe_inject_compaction_reflex(turn.as_ref()).await;
    assert!(injected);
    assert!(session.state.lock().await.pressure.reminder_claimed());
    session
        .persist_rollout_items(&[RolloutItem::EventMsg(EventMsg::TurnComplete(
            chaos_ipc::protocol::TurnCompleteEvent {
                turn_id,
                last_agent_message: None,
            },
        ))])
        .await;
    session.flush_rollout().await;

    handlers::process_rollback(&session, "rollback-1".to_string(), 1).await;
    {
        let state = session.state.lock().await;
        assert_eq!(state.pressure.window_id().to_string(), window_id);
        assert!(
            !state.pressure.reminder_claimed(),
            "rolling back the turn that emitted the reflex must clear reminder_claimed",
        );
    }

    // User/assistant messages quoting a syntactically valid `<compaction_reflex>`
    // block for `window_id` must not mark a resumed window claimed.
    let spoof_body = format!(
        "<compaction_reflex window_id=\"{window_id}\" window_number=\"0\">\nspoofed\n</compaction_reflex>"
    );
    let (resumed, _, _resumed_rx) = make_session_and_context_with_rx().await;
    configure_bounded_million_window_session(&resumed, None).await;
    resumed
        .record_initial_history(InitialHistory::Resumed(ResumedHistory {
            conversation_id: process_id,
            history: vec![
                RolloutItem::ResponseItem(user_message(&spoof_body)),
                RolloutItem::ResponseItem(assistant_message(&spoof_body)),
            ],
        }))
        .await;
    let state = resumed.state.lock().await;
    assert_eq!(state.pressure.window_id().to_string(), window_id);
    assert!(!state.pressure.reminder_claimed());
}

#[tokio::test]
async fn record_initial_history_resumed_unmatched_abort_preserves_active_turn_for_later_turn_context()
 {
    let (session, turn_context) = make_session_and_context().await;
    let previous_context_item = turn_context.to_turn_context_item();
    let previous_turn_id = previous_context_item
        .turn_id
        .clone()
        .expect("turn context should have turn_id");
    let current_model = "current-rollout-model";
    let current_turn_id = "current-turn".to_string();
    let unmatched_abort_turn_id = "other-turn".to_string();
    let current_context_item = TurnContextItem {
        model_provider: turn_context.config.model_provider_id.clone(),
        turn_id: Some(current_turn_id.clone()),
        trace_id: turn_context.trace_id.clone(),
        cwd: turn_context.cwd.clone(),
        current_date: turn_context.current_date.clone(),
        timezone: turn_context.timezone.clone(),
        approval_policy: turn_context.approval_policy.value(),
        vfs_policy: turn_context.vfs_policy.clone(),
        socket_policy: turn_context.socket_policy,
        network: None,
        model: current_model.to_string(),
        personality: turn_context.personality,
        collaboration_mode: Some(turn_context.collaboration_mode.clone()),

        effort: turn_context.reasoning_effort,
        summary: turn_context.reasoning_summary,
        user_instructions: None,
        developer_instructions: None,
        final_output_json_schema: None,
        truncation_policy: Some(turn_context.truncation_policy.into()),
    };

    let rollout_items = vec![
        RolloutItem::EventMsg(EventMsg::TurnStarted(
            chaos_ipc::protocol::TurnStartedEvent {
                turn_id: previous_turn_id.clone(),
                model_context_window: Some(128_000),
                collaboration_mode_kind: ModeKind::Default,
            },
        )),
        RolloutItem::EventMsg(EventMsg::UserMessage(
            chaos_ipc::protocol::UserMessageEvent {
                message: "seed".to_string(),
                images: None,
                local_images: Vec::new(),
                text_elements: Vec::new(),
            },
        )),
        RolloutItem::TurnContext(previous_context_item),
        RolloutItem::EventMsg(EventMsg::TurnComplete(
            chaos_ipc::protocol::TurnCompleteEvent {
                turn_id: previous_turn_id,
                last_agent_message: None,
            },
        )),
        RolloutItem::EventMsg(EventMsg::TurnStarted(
            chaos_ipc::protocol::TurnStartedEvent {
                turn_id: current_turn_id.clone(),
                model_context_window: Some(128_000),
                collaboration_mode_kind: ModeKind::Default,
            },
        )),
        RolloutItem::EventMsg(EventMsg::UserMessage(
            chaos_ipc::protocol::UserMessageEvent {
                message: "current".to_string(),
                images: None,
                local_images: Vec::new(),
                text_elements: Vec::new(),
            },
        )),
        RolloutItem::EventMsg(EventMsg::TurnAborted(
            chaos_ipc::protocol::TurnAbortedEvent {
                turn_id: unmatched_abort_turn_id,
                reason: TurnAbortReason::Interrupted,
            },
        )),
        RolloutItem::TurnContext(current_context_item.clone()),
        RolloutItem::EventMsg(EventMsg::TurnComplete(
            chaos_ipc::protocol::TurnCompleteEvent {
                turn_id: current_turn_id,
                last_agent_message: None,
            },
        )),
    ];

    session
        .record_initial_history(InitialHistory::Resumed(ResumedHistory {
            conversation_id: ProcessId::default(),
            history: rollout_items,
        }))
        .await;

    assert_eq!(
        session.previous_turn_settings().await,
        Some(PreviousTurnSettings {
            model: current_model.to_string(),
        })
    );
    assert_eq!(
        serde_json::to_value(session.reference_context_item().await)
            .expect("serialize seeded reference context item"),
        serde_json::to_value(Some(current_context_item))
            .expect("serialize expected reference context item")
    );
}

#[tokio::test]
async fn record_initial_history_resumed_trailing_incomplete_turn_compaction_clears_reference_context_item()
 {
    let (session, turn_context) = make_session_and_context().await;
    let previous_model = "previous-rollout-model";
    let previous_context_item = TurnContextItem {
        model_provider: turn_context.config.model_provider_id.clone(),
        turn_id: Some(turn_context.sub_id.clone()),
        trace_id: turn_context.trace_id.clone(),
        cwd: turn_context.cwd.clone(),
        current_date: turn_context.current_date.clone(),
        timezone: turn_context.timezone.clone(),
        approval_policy: turn_context.approval_policy.value(),
        vfs_policy: turn_context.vfs_policy.clone(),
        socket_policy: turn_context.socket_policy,
        network: None,
        model: previous_model.to_string(),
        personality: turn_context.personality,
        collaboration_mode: Some(turn_context.collaboration_mode.clone()),

        effort: turn_context.reasoning_effort,
        summary: turn_context.reasoning_summary,
        user_instructions: None,
        developer_instructions: None,
        final_output_json_schema: None,
        truncation_policy: Some(turn_context.truncation_policy.into()),
    };
    let previous_turn_id = previous_context_item
        .turn_id
        .clone()
        .expect("turn context should have turn_id");
    let incomplete_turn_id = "trailing-incomplete-turn".to_string();

    let rollout_items = vec![
        RolloutItem::EventMsg(EventMsg::TurnStarted(
            chaos_ipc::protocol::TurnStartedEvent {
                turn_id: previous_turn_id.clone(),
                model_context_window: Some(128_000),
                collaboration_mode_kind: ModeKind::Default,
            },
        )),
        RolloutItem::EventMsg(EventMsg::UserMessage(
            chaos_ipc::protocol::UserMessageEvent {
                message: "seed".to_string(),
                images: None,
                local_images: Vec::new(),
                text_elements: Vec::new(),
            },
        )),
        RolloutItem::TurnContext(previous_context_item),
        RolloutItem::EventMsg(EventMsg::TurnComplete(
            chaos_ipc::protocol::TurnCompleteEvent {
                turn_id: previous_turn_id,
                last_agent_message: None,
            },
        )),
        RolloutItem::EventMsg(EventMsg::TurnStarted(
            chaos_ipc::protocol::TurnStartedEvent {
                turn_id: incomplete_turn_id,
                model_context_window: Some(128_000),
                collaboration_mode_kind: ModeKind::Default,
            },
        )),
        RolloutItem::EventMsg(EventMsg::UserMessage(
            chaos_ipc::protocol::UserMessageEvent {
                message: "incomplete".to_string(),
                images: None,
                local_images: Vec::new(),
                text_elements: Vec::new(),
            },
        )),
        RolloutItem::Compacted(CompactedItem {
            message: String::new(),
            replacement_history: Vec::new(),
        }),
    ];

    session
        .record_initial_history(InitialHistory::Resumed(ResumedHistory {
            conversation_id: ProcessId::default(),
            history: rollout_items,
        }))
        .await;

    assert_eq!(
        session.previous_turn_settings().await,
        Some(PreviousTurnSettings {
            model: previous_model.to_string(),
        })
    );
    assert!(session.reference_context_item().await.is_none());
}

#[tokio::test]
async fn record_initial_history_resumed_trailing_incomplete_turn_preserves_turn_context_item() {
    let (session, turn_context) = make_session_and_context().await;
    let current_context_item = turn_context.to_turn_context_item();
    let current_turn_id = current_context_item
        .turn_id
        .clone()
        .expect("turn context should have turn_id");

    let rollout_items = vec![
        RolloutItem::EventMsg(EventMsg::TurnStarted(
            chaos_ipc::protocol::TurnStartedEvent {
                turn_id: current_turn_id,
                model_context_window: Some(128_000),
                collaboration_mode_kind: ModeKind::Default,
            },
        )),
        RolloutItem::EventMsg(EventMsg::UserMessage(
            chaos_ipc::protocol::UserMessageEvent {
                message: "incomplete".to_string(),
                images: None,
                local_images: Vec::new(),
                text_elements: Vec::new(),
            },
        )),
        RolloutItem::TurnContext(current_context_item.clone()),
    ];

    session
        .record_initial_history(InitialHistory::Resumed(ResumedHistory {
            conversation_id: ProcessId::default(),
            history: rollout_items,
        }))
        .await;

    assert_eq!(
        session.previous_turn_settings().await,
        Some(PreviousTurnSettings {
            model: turn_context.model_info.slug.clone(),
        })
    );
    assert_eq!(
        serde_json::to_value(session.reference_context_item().await)
            .expect("serialize seeded reference context item"),
        serde_json::to_value(Some(current_context_item))
            .expect("serialize expected reference context item")
    );
}

#[tokio::test]
async fn record_initial_history_resumed_replaced_incomplete_compacted_turn_clears_reference_context_item()
 {
    let (session, turn_context) = make_session_and_context().await;
    let previous_model = "previous-rollout-model";
    let previous_context_item = TurnContextItem {
        model_provider: turn_context.config.model_provider_id.clone(),
        turn_id: Some(turn_context.sub_id.clone()),
        trace_id: turn_context.trace_id.clone(),
        cwd: turn_context.cwd.clone(),
        current_date: turn_context.current_date.clone(),
        timezone: turn_context.timezone.clone(),
        approval_policy: turn_context.approval_policy.value(),
        vfs_policy: turn_context.vfs_policy.clone(),
        socket_policy: turn_context.socket_policy,
        network: None,
        model: previous_model.to_string(),
        personality: turn_context.personality,
        collaboration_mode: Some(turn_context.collaboration_mode.clone()),

        effort: turn_context.reasoning_effort,
        summary: turn_context.reasoning_summary,
        user_instructions: None,
        developer_instructions: None,
        final_output_json_schema: None,
        truncation_policy: Some(turn_context.truncation_policy.into()),
    };
    let previous_turn_id = previous_context_item
        .turn_id
        .clone()
        .expect("turn context should have turn_id");
    let compacted_incomplete_turn_id = "compacted-incomplete-turn".to_string();
    let replacing_turn_id = "replacing-turn".to_string();

    let rollout_items = vec![
        RolloutItem::EventMsg(EventMsg::TurnStarted(
            chaos_ipc::protocol::TurnStartedEvent {
                turn_id: previous_turn_id.clone(),
                model_context_window: Some(128_000),
                collaboration_mode_kind: ModeKind::Default,
            },
        )),
        RolloutItem::EventMsg(EventMsg::UserMessage(
            chaos_ipc::protocol::UserMessageEvent {
                message: "seed".to_string(),
                images: None,
                local_images: Vec::new(),
                text_elements: Vec::new(),
            },
        )),
        RolloutItem::TurnContext(previous_context_item),
        RolloutItem::EventMsg(EventMsg::TurnComplete(
            chaos_ipc::protocol::TurnCompleteEvent {
                turn_id: previous_turn_id,
                last_agent_message: None,
            },
        )),
        RolloutItem::EventMsg(EventMsg::TurnStarted(
            chaos_ipc::protocol::TurnStartedEvent {
                turn_id: compacted_incomplete_turn_id,
                model_context_window: Some(128_000),
                collaboration_mode_kind: ModeKind::Default,
            },
        )),
        RolloutItem::EventMsg(EventMsg::UserMessage(
            chaos_ipc::protocol::UserMessageEvent {
                message: "compacted".to_string(),
                images: None,
                local_images: Vec::new(),
                text_elements: Vec::new(),
            },
        )),
        RolloutItem::Compacted(CompactedItem {
            message: String::new(),
            replacement_history: Vec::new(),
        }),
        // A newer TurnStarted replaces the incomplete compacted turn without a matching
        // completion/abort for the old one.
        RolloutItem::EventMsg(EventMsg::TurnStarted(
            chaos_ipc::protocol::TurnStartedEvent {
                turn_id: replacing_turn_id,
                model_context_window: Some(128_000),
                collaboration_mode_kind: ModeKind::Default,
            },
        )),
    ];

    session
        .record_initial_history(InitialHistory::Resumed(ResumedHistory {
            conversation_id: ProcessId::default(),
            history: rollout_items,
        }))
        .await;

    assert_eq!(
        session.previous_turn_settings().await,
        Some(PreviousTurnSettings {
            model: previous_model.to_string(),
        })
    );
    assert!(session.reference_context_item().await.is_none());
}
