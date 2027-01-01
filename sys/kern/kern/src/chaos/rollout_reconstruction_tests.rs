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
    let persisted = snapshot_rollout(&session_a).await;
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
    resume_history(&session_b, process_id, history).await;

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

fn turn_started(turn_id: impl Into<String>, model_context_window: i64) -> RolloutItem {
    RolloutItem::EventMsg(EventMsg::TurnStarted(
        chaos_ipc::protocol::TurnStartedEvent {
            turn_id: turn_id.into(),
            model_context_window: Some(model_context_window),
            collaboration_mode_kind: ModeKind::Default,
        },
    ))
}

fn turn_complete(turn_id: impl Into<String>) -> RolloutItem {
    RolloutItem::EventMsg(EventMsg::TurnComplete(
        chaos_ipc::protocol::TurnCompleteEvent {
            turn_id: turn_id.into(),
            last_agent_message: None,
        },
    ))
}

fn turn_interrupted(turn_id: impl Into<String>) -> RolloutItem {
    RolloutItem::EventMsg(EventMsg::TurnAborted(
        chaos_ipc::protocol::TurnAbortedEvent {
            turn_id: turn_id.into(),
            reason: TurnAbortReason::Interrupted,
        },
    ))
}

fn rolled_back(num_turns: u32) -> RolloutItem {
    RolloutItem::EventMsg(EventMsg::ProcessRolledBack(
        chaos_ipc::protocol::ProcessRolledBackEvent { num_turns },
    ))
}

fn user_message_event(message: &str) -> RolloutItem {
    RolloutItem::EventMsg(EventMsg::UserMessage(
        chaos_ipc::protocol::UserMessageEvent {
            message: message.to_string(),
            images: None,
            local_images: Vec::new(),
            text_elements: Vec::new(),
        },
    ))
}

fn compacted(message: &str, replacement_history: Vec<ResponseItem>) -> RolloutItem {
    RolloutItem::Compacted(CompactedItem {
        message: message.to_string(),
        replacement_history,
    })
}

fn compacted_summary(summary: &str) -> RolloutItem {
    compacted(summary, vec![user_message(summary)])
}

fn context_turn_id(item: &TurnContextItem) -> String {
    item.turn_id
        .clone()
        .expect("turn context should have turn_id")
}

fn context_item_for_model(
    turn_context: &TurnContext,
    turn_id: &str,
    model: &str,
) -> TurnContextItem {
    TurnContextItem {
        model_provider: turn_context.config.model_provider_id.clone(),
        turn_id: Some(turn_id.to_string()),
        trace_id: turn_context.trace_id.clone(),
        cwd: turn_context.cwd.clone(),
        current_date: turn_context.current_date.clone(),
        timezone: turn_context.timezone.clone(),
        approval_policy: turn_context.approval_policy.value(),
        vfs_policy: turn_context.vfs_policy.clone(),
        socket_policy: turn_context.socket_policy,
        network: None,
        model: model.to_string(),
        personality: turn_context.personality,
        collaboration_mode: Some(turn_context.collaboration_mode.clone()),

        effort: turn_context.reasoning_effort,
        summary: turn_context.reasoning_summary,
        user_instructions: None,
        developer_instructions: None,
        final_output_json_schema: None,
        truncation_policy: Some(turn_context.truncation_policy.into()),
    }
}

#[track_caller]
fn assert_reference_context_item(actual: Option<TurnContextItem>, expected: TurnContextItem) {
    assert_eq!(
        serde_json::to_value(actual).expect("serialize reference context item"),
        serde_json::to_value(Some(expected)).expect("serialize expected reference context item")
    );
}

async fn resume_history(session: &Session, conversation_id: ProcessId, history: Vec<RolloutItem>) {
    session
        .record_initial_history(InitialHistory::Resumed(ResumedHistory {
            conversation_id,
            history,
        }))
        .await;
}

async fn snapshot_rollout(session: &Session) -> Vec<RolloutItem> {
    session
        .services
        .rollout
        .lock()
        .await
        .clone()
        .expect("session has a rollout recorder")
        .snapshot_rollout_items()
}

async fn bounded_session_with_recorder(
    model_override: Option<&str>,
) -> (
    std::sync::Arc<Session>,
    async_channel::Receiver<Event>,
    ProcessId,
) {
    let (session, _, events) = make_session_and_context_with_rx().await;
    configure_bounded_million_window_session(&session, model_override).await;
    let process_id = crate::chaos::tests::attach_rollout_recorder(&session).await;
    (session, events, process_id)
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
        compacted("first", Vec::new()),
        compacted("second", Vec::new()),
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
    let previous_context_item =
        context_item_for_model(&turn_context, &turn_context.sub_id, previous_model);
    let rollout_items = vec![RolloutItem::TurnContext(previous_context_item)];

    resume_history(&session, ProcessId::default(), rollout_items).await;

    assert_eq!(session.previous_turn_settings().await, None);
    assert!(session.reference_context_item().await.is_none());
}

#[tokio::test]
async fn record_initial_history_resumed_hydrates_previous_turn_settings_from_lifecycle_turn_with_missing_turn_context_id()
 {
    let (session, turn_context) = make_session_and_context().await;
    let previous_model = "previous-rollout-model";
    let mut previous_context_item =
        context_item_for_model(&turn_context, &turn_context.sub_id, previous_model);
    let turn_id = context_turn_id(&previous_context_item);
    previous_context_item.turn_id = None;

    let rollout_items = vec![
        turn_started(turn_id.clone(), 128_000),
        user_message_event("seed"),
        RolloutItem::TurnContext(previous_context_item),
        turn_complete(turn_id),
    ];

    resume_history(&session, ProcessId::default(), rollout_items).await;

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
    let first_turn_id = context_turn_id(&first_context_item);
    let mut rolled_back_context_item = first_context_item.clone();
    rolled_back_context_item.turn_id = Some("rolled-back-turn".to_string());
    rolled_back_context_item.model = "rolled-back-model".to_string();
    let rolled_back_turn_id = context_turn_id(&rolled_back_context_item);
    let turn_one_user = user_message("turn 1 user");
    let turn_one_assistant = assistant_message("turn 1 assistant");
    let turn_two_user = user_message("turn 2 user");
    let turn_two_assistant = assistant_message("turn 2 assistant");

    let rollout_items = vec![
        turn_started(first_turn_id.clone(), 128_000),
        user_message_event("turn 1 user"),
        RolloutItem::TurnContext(first_context_item.clone()),
        RolloutItem::ResponseItem(turn_one_user.clone()),
        RolloutItem::ResponseItem(turn_one_assistant.clone()),
        turn_complete(first_turn_id),
        turn_started(rolled_back_turn_id.clone(), 128_000),
        user_message_event("turn 2 user"),
        RolloutItem::TurnContext(rolled_back_context_item),
        RolloutItem::ResponseItem(turn_two_user),
        RolloutItem::ResponseItem(turn_two_assistant),
        turn_complete(rolled_back_turn_id),
        rolled_back(1),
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
    assert_reference_context_item(reconstructed.reference_context_item, first_context_item);
}

#[tokio::test]
async fn reconstruct_history_rollback_keeps_history_and_metadata_in_sync_for_incomplete_turn() {
    let (session, turn_context) = make_session_and_context().await;
    let first_context_item = turn_context.to_turn_context_item();
    let first_turn_id = context_turn_id(&first_context_item);
    let incomplete_turn_id = "incomplete-rolled-back-turn".to_string();
    let turn_one_user = user_message("turn 1 user");
    let turn_one_assistant = assistant_message("turn 1 assistant");
    let turn_two_user = user_message("turn 2 user");

    let rollout_items = vec![
        turn_started(first_turn_id.clone(), 128_000),
        user_message_event("turn 1 user"),
        RolloutItem::TurnContext(first_context_item.clone()),
        RolloutItem::ResponseItem(turn_one_user.clone()),
        RolloutItem::ResponseItem(turn_one_assistant.clone()),
        turn_complete(first_turn_id),
        turn_started(incomplete_turn_id, 128_000),
        user_message_event("turn 2 user"),
        RolloutItem::ResponseItem(turn_two_user),
        rolled_back(1),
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
    assert_reference_context_item(reconstructed.reference_context_item, first_context_item);
}

#[tokio::test]
async fn reconstruct_history_rollback_skips_non_user_turns_for_history_and_metadata() {
    let (session, turn_context) = make_session_and_context().await;
    let first_context_item = turn_context.to_turn_context_item();
    let first_turn_id = context_turn_id(&first_context_item);
    let second_turn_id = "rolled-back-user-turn".to_string();
    let standalone_turn_id = "standalone-turn".to_string();
    let turn_one_user = user_message("turn 1 user");
    let turn_one_assistant = assistant_message("turn 1 assistant");
    let turn_two_user = user_message("turn 2 user");
    let turn_two_assistant = assistant_message("turn 2 assistant");
    let standalone_assistant = assistant_message("standalone assistant");

    let rollout_items = vec![
        turn_started(first_turn_id.clone(), 128_000),
        user_message_event("turn 1 user"),
        RolloutItem::TurnContext(first_context_item.clone()),
        RolloutItem::ResponseItem(turn_one_user.clone()),
        RolloutItem::ResponseItem(turn_one_assistant.clone()),
        turn_complete(first_turn_id),
        turn_started(second_turn_id.clone(), 128_000),
        user_message_event("turn 2 user"),
        RolloutItem::ResponseItem(turn_two_user),
        RolloutItem::ResponseItem(turn_two_assistant),
        turn_complete(second_turn_id),
        turn_started(standalone_turn_id.clone(), 128_000),
        RolloutItem::ResponseItem(standalone_assistant),
        turn_complete(standalone_turn_id),
        rolled_back(1),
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
    assert_reference_context_item(reconstructed.reference_context_item, first_context_item);
}

#[tokio::test]
async fn reconstruct_history_rollback_clears_history_and_metadata_when_exceeding_user_turns() {
    let (session, turn_context) = make_session_and_context().await;
    let only_context_item = turn_context.to_turn_context_item();
    let only_turn_id = context_turn_id(&only_context_item);
    let rollout_items = vec![
        turn_started(only_turn_id.clone(), 128_000),
        user_message_event("only user"),
        RolloutItem::TurnContext(only_context_item),
        RolloutItem::ResponseItem(user_message("only user")),
        RolloutItem::ResponseItem(assistant_message("only assistant")),
        turn_complete(only_turn_id),
        rolled_back(99),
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
    let user_turn_id = context_turn_id(&previous_context_item);
    let standalone_turn_id = "standalone-task-turn".to_string();
    let rollout_items = vec![
        turn_started(user_turn_id.clone(), 128_000),
        user_message_event("seed"),
        RolloutItem::TurnContext(previous_context_item),
        turn_complete(user_turn_id),
        // Standalone task turn (no UserMessage) should not consume rollback skips.
        turn_started(standalone_turn_id.clone(), 128_000),
        turn_complete(standalone_turn_id),
        rolled_back(1),
    ];

    resume_history(&session, ProcessId::default(), rollout_items).await;

    assert_eq!(session.previous_turn_settings().await, None);
    assert!(session.reference_context_item().await.is_none());
}

#[tokio::test]
async fn record_initial_history_resumed_rollback_drops_incomplete_user_turn_compaction_metadata() {
    let (session, turn_context) = make_session_and_context().await;
    let previous_context_item = turn_context.to_turn_context_item();
    let previous_turn_id = context_turn_id(&previous_context_item);
    let incomplete_turn_id = "incomplete-compacted-user-turn".to_string();

    let rollout_items = vec![
        turn_started(previous_turn_id.clone(), 128_000),
        user_message_event("seed"),
        RolloutItem::TurnContext(previous_context_item.clone()),
        turn_complete(previous_turn_id),
        turn_started(incomplete_turn_id, 128_000),
        user_message_event("rolled back"),
        compacted("", Vec::new()),
        rolled_back(1),
    ];

    resume_history(&session, ProcessId::default(), rollout_items).await;

    assert_eq!(
        session.previous_turn_settings().await,
        Some(PreviousTurnSettings {
            model: turn_context.model_info.slug.clone(),
        })
    );
    assert_reference_context_item(
        session.reference_context_item().await,
        previous_context_item,
    );
}

#[tokio::test]
async fn rollback_of_turn_that_compacted_keeps_the_turns_before_it() {
    let (session, turn) = crate::chaos::tests::make_session_and_context().await;
    let items = vec![
        turn_started("a", 950_000),
        RolloutItem::ResponseItem(user_message("user A")),
        RolloutItem::ResponseItem(assistant_message("reply A")),
        turn_complete("a"),
        turn_started("b", 950_000),
        RolloutItem::ResponseItem(user_message("user B")),
        compacted_summary("summary"),
        RolloutItem::ResponseItem(assistant_message("reply B")),
        turn_complete("b"),
        rolled_back(1),
    ];
    let rebuilt = session
        .reconstruct_history_from_rollout(&turn, &items)
        .await;
    assert_eq!(
        rebuilt.history,
        vec![user_message("user A"), assistant_message("reply A")]
    );
    assert_eq!(rebuilt.pressure_window_number, 0);
}

#[tokio::test]
async fn rollback_of_compacted_turn_restores_prior_checkpoint_pressure_control_and_later_turns() {
    let (session, turn) = crate::chaos::tests::make_session_and_context().await;
    let window_one_deferral = CompactionControlItem {
        window_number: 1,
        window_id: "window-1".to_string(),
        action: CompactionControlAction::DeferOnce,
        model: turn.model_info.slug.clone(),
        effective_context_window: 950_000,
        deferral_ceiling: Some(900_000),
        active_tokens: 820_000,
    };
    let rolled_back_window_two_control = CompactionControlItem {
        window_number: 2,
        window_id: "window-2".to_string(),
        action: CompactionControlAction::CompactNow,
        ..window_one_deferral.clone()
    };

    // Older surviving compaction in turn A + two post-compaction items + window-1 deferral,
    // followed by a rolled-back turn B that compacted pre-sampling AND mid-turn, plus a
    // trailing contextual `<user_shell_command>` non-user turn that must not absorb the rollback.
    let items_with_prior_checkpoint = vec![
        turn_started("a", 950_000),
        RolloutItem::ResponseItem(user_message("user A0")),
        compacted_summary("summary A"),
        RolloutItem::ResponseItem(assistant_message("reply A1")),
        RolloutItem::ResponseItem(assistant_message("reply A2")),
        RolloutItem::CompactionControl(window_one_deferral.clone()),
        turn_complete("a"),
        turn_started("b", 950_000),
        compacted_summary("pre-sampling B"),
        RolloutItem::TurnContext(turn.to_turn_context_item()),
        RolloutItem::ResponseItem(user_message("user B")),
        compacted_summary("mid-turn B"),
        RolloutItem::CompactionControl(rolled_back_window_two_control),
        RolloutItem::ResponseItem(assistant_message("reply B")),
        turn_complete("b"),
        turn_started("shell", 950_000),
        RolloutItem::ResponseItem(user_message(
            "<user_shell_command>echo 42</user_shell_command>",
        )),
        turn_complete("shell"),
        rolled_back(1),
    ];
    let rebuilt = session
        .reconstruct_history_from_rollout(&turn, &items_with_prior_checkpoint)
        .await;
    assert_eq!(
        rebuilt.history,
        vec![
            user_message("summary A"),
            assistant_message("reply A1"),
            assistant_message("reply A2"),
        ]
    );
    assert_eq!(rebuilt.pressure_window_number, 1);
    assert_eq!(rebuilt.compaction_control, Some(window_one_deferral));
    assert!(rebuilt.deferral_used);

    // A deferral spent in a rolled-back turn must not stay spent, an incomplete rolled-back
    // compacted turn without `TurnComplete` must not leak its trailing assistant reply, and a
    // newer turn C after the rollback must survive intact.
    let rolled_back_window_zero_deferral = CompactionControlItem {
        window_number: 0,
        window_id: "window-0".to_string(),
        action: CompactionControlAction::DeferOnce,
        model: turn.model_info.slug.clone(),
        effective_context_window: 950_000,
        deferral_ceiling: Some(900_000),
        active_tokens: 820_000,
    };
    let items_with_followup_turn = vec![
        turn_started("a", 950_000),
        RolloutItem::ResponseItem(user_message("user A")),
        RolloutItem::ResponseItem(assistant_message("reply A")),
        turn_complete("a"),
        turn_started("b-incomplete", 950_000),
        RolloutItem::ResponseItem(user_message("user B")),
        RolloutItem::CompactionControl(rolled_back_window_zero_deferral),
        compacted_summary("summary B"),
        RolloutItem::ResponseItem(assistant_message("trailing reply B without TurnComplete")),
        rolled_back(1),
        turn_started("c", 950_000),
        RolloutItem::ResponseItem(user_message("user C")),
        RolloutItem::ResponseItem(assistant_message("reply C")),
        turn_complete("c"),
    ];
    let rebuilt_followup = session
        .reconstruct_history_from_rollout(&turn, &items_with_followup_turn)
        .await;
    assert_eq!(
        rebuilt_followup.history,
        vec![
            user_message("user A"),
            assistant_message("reply A"),
            user_message("user C"),
            assistant_message("reply C"),
        ]
    );
    assert_eq!(rebuilt_followup.pressure_window_number, 0);
    assert_eq!(rebuilt_followup.compaction_control, None);
    assert!(!rebuilt_followup.deferral_used);

    // Unbracketed rollouts (no `TurnStarted`) also drop rolled-back compactions while keeping
    // leading contextual session-prefix items.
    let prefix_ctx = user_message("<environment_context>ctx</environment_context>");
    let unbracketed_items = vec![
        RolloutItem::ResponseItem(prefix_ctx.clone()),
        RolloutItem::ResponseItem(user_message("user A")),
        RolloutItem::ResponseItem(assistant_message("reply A")),
        RolloutItem::ResponseItem(user_message("user B")),
        compacted_summary("summary B"),
        RolloutItem::ResponseItem(assistant_message("reply B")),
        rolled_back(1),
    ];
    let rebuilt_unbracketed = session
        .reconstruct_history_from_rollout(&turn, &unbracketed_items)
        .await;
    assert_eq!(
        rebuilt_unbracketed.history,
        vec![
            prefix_ctx.clone(),
            user_message("user A"),
            assistant_message("reply A"),
        ]
    );
    assert_eq!(rebuilt_unbracketed.pressure_window_number, 0);

    // Rolling back more messages than there are leaves only that prefix.
    let mut excessive = unbracketed_items;
    excessive.pop();
    excessive.push(rolled_back(99));
    let rebuilt_prefix = session
        .reconstruct_history_from_rollout(&turn, &excessive)
        .await;
    assert_eq!(rebuilt_prefix.history, vec![prefix_ctx]);
}

#[tokio::test]
async fn rollback_counts_user_messages_not_turns() {
    // The console counts every user message it shows, including ones typed
    // while a turn was running, so one turn can hold several.
    let (session, turn) = crate::chaos::tests::make_session_and_context().await;
    // A live turn records the response item first, then the matching event.
    let prompt = |text: &str| {
        [
            RolloutItem::ResponseItem(user_message(text)),
            user_message_event(text),
        ]
    };
    let context = RolloutItem::TurnContext(turn.to_turn_context_item());
    let journal = |num_turns: u32| {
        let mut items = vec![turn_started("a", 950_000), context.clone()];
        items.extend(prompt("user A"));
        items.push(RolloutItem::ResponseItem(assistant_message("reply A")));
        items.push(turn_complete("a"));
        items.push(turn_started("b", 950_000));
        items.push(context.clone());
        items.extend(prompt("user B"));
        items.push(RolloutItem::ResponseItem(assistant_message("working on B")));
        items.push(compacted_summary("summary B"));
        items.extend(prompt("user B, typed mid-turn"));
        items.push(RolloutItem::ResponseItem(assistant_message("reply B")));
        items.push(turn_complete("b"));
        items.push(rolled_back(num_turns));
        items
    };

    for (num_turns, history, window_number) in [
        (1, vec![user_message("summary B")], 1),
        (
            2,
            vec![user_message("user A"), assistant_message("reply A")],
            0,
        ),
        (3, Vec::new(), 0),
    ] {
        let rebuilt = session
            .reconstruct_history_from_rollout(&turn, &journal(num_turns))
            .await;
        assert_eq!(rebuilt.history, history, "rolling back {num_turns}");
        assert_eq!(
            rebuilt.pressure_window_number, window_number,
            "rolling back {num_turns}"
        );
    }

    // The second message arrived before the model answered the first.
    let mut items = vec![turn_started("a", 950_000), context];
    items.extend(prompt("user A"));
    items.extend(prompt("and this"));
    items.push(rolled_back(1));
    let rebuilt = session
        .reconstruct_history_from_rollout(&turn, &items)
        .await;
    assert_eq!(rebuilt.history, vec![user_message("user A")]);
}

#[tokio::test]
async fn a_second_rollback_counts_only_messages_the_first_one_left() {
    let (session, turn) = crate::chaos::tests::make_session_and_context().await;
    let items = vec![
        RolloutItem::ResponseItem(user_message("user A")),
        RolloutItem::ResponseItem(assistant_message("reply A")),
        RolloutItem::ResponseItem(user_message("user B")),
        RolloutItem::ResponseItem(assistant_message("reply B")),
        RolloutItem::ResponseItem(user_message("user C")),
        RolloutItem::ResponseItem(assistant_message("reply C")),
        rolled_back(2),
        RolloutItem::ResponseItem(user_message("user D")),
        RolloutItem::ResponseItem(assistant_message("reply D")),
        rolled_back(1),
    ];
    let rebuilt = session
        .reconstruct_history_from_rollout(&turn, &items)
        .await;
    assert_eq!(
        rebuilt.history,
        vec![user_message("user A"), assistant_message("reply A")]
    );

    let mut all_gone = items;
    all_gone.push(rolled_back(1));
    let rebuilt = session
        .reconstruct_history_from_rollout(&turn, &all_gone)
        .await;
    assert_eq!(rebuilt.history, Vec::new());
}

#[tokio::test]
async fn rollback_drops_a_compaction_ahead_of_a_prompt_whose_event_came_first() {
    let (session, turn) = crate::chaos::tests::make_session_and_context().await;
    let items = vec![
        RolloutItem::ResponseItem(user_message("user A")),
        RolloutItem::ResponseItem(assistant_message("reply A")),
        turn_started("b", 950_000),
        compacted_summary("summary"),
        RolloutItem::TurnContext(turn.to_turn_context_item()),
        user_message_event("user B"),
        RolloutItem::ResponseItem(user_message("user B")),
        RolloutItem::ResponseItem(assistant_message("reply B")),
        rolled_back(1),
    ];
    let rebuilt = session
        .reconstruct_history_from_rollout(&turn, &items)
        .await;
    assert_eq!(
        rebuilt.history,
        vec![user_message("user A"), assistant_message("reply A")]
    );
    assert_eq!(rebuilt.pressure_window_number, 0);
}

#[tokio::test]
async fn rollback_keeps_a_finished_turn_that_had_no_user_message() {
    let (session, turn) = crate::chaos::tests::make_session_and_context().await;
    let shell = user_message("<user_shell_command>echo 42</user_shell_command>");
    let items = vec![
        turn_started("shell", 950_000),
        RolloutItem::ResponseItem(shell.clone()),
        turn_complete("shell"),
        RolloutItem::ResponseItem(user_message("user A")),
        RolloutItem::ResponseItem(assistant_message("reply A")),
        rolled_back(1),
    ];
    let rebuilt = session
        .reconstruct_history_from_rollout(&turn, &items)
        .await;
    assert_eq!(rebuilt.history, vec![shell]);
}

#[tokio::test]
async fn rollback_of_a_steer_keeps_the_wake_and_work_that_opened_its_turn() {
    let (session, turn) = crate::chaos::tests::make_session_and_context().await;
    let wake = ResponseItem::Message {
        id: None,
        role: "system".to_string(),
        content: vec![ContentItem::InputText {
            text: "<mcp_wake>\nread it\n</mcp_wake>".to_string(),
        }],
        end_turn: None,
        phase: None,
    };
    let call = ResponseItem::FunctionCall {
        id: None,
        name: "read_mcp_resource".to_string(),
        namespace: None,
        arguments: "{}".to_string(),
        call_id: "call-1".to_string(),
        provider_metadata: None,
    };
    let output = ResponseItem::FunctionCallOutput {
        call_id: "call-1".to_string(),
        tool_name: None,
        output: chaos_ipc::models::FunctionCallOutputPayload::from_text("done".to_string()),
    };
    let journal = |work: &[ResponseItem]| {
        let mut items = vec![
            RolloutItem::ResponseItem(user_message("user A")),
            RolloutItem::ResponseItem(assistant_message("reply A")),
            turn_started("wake", 950_000),
            RolloutItem::TurnContext(turn.to_turn_context_item()),
        ];
        items.extend(work.iter().cloned().map(RolloutItem::ResponseItem));
        // A model switch inside the turn records another context.
        items.push(RolloutItem::TurnContext(turn.to_turn_context_item()));
        items.extend([
            RolloutItem::ResponseItem(user_message("steer")),
            user_message_event("steer"),
            RolloutItem::ResponseItem(assistant_message("reply to steer")),
            turn_complete("wake"),
            rolled_back(1),
        ]);
        items
    };
    for work in [vec![wake.clone()], vec![wake, call, output]] {
        let rebuilt = session
            .reconstruct_history_from_rollout(&turn, &journal(&work))
            .await;
        let mut expected = vec![user_message("user A"), assistant_message("reply A")];
        expected.extend(work);
        assert_eq!(rebuilt.history, expected);
    }
}

#[tokio::test]
async fn a_decision_made_before_the_last_compaction_is_not_restored() {
    // Written by a build that numbered windows by every compaction, including rolled-back ones:
    // turn B's was rolled back, and turn C's `compact_now` was then carried out.
    let (session, turn) = crate::chaos::tests::make_session_and_context().await;
    let control = |action: CompactionControlAction| {
        RolloutItem::CompactionControl(CompactionControlItem {
            window_number: 1,
            window_id: "window-1".to_string(),
            action,
            model: turn.model_info.slug.clone(),
            effective_context_window: 950_000,
            deferral_ceiling: Some(900_000),
            active_tokens: 820_000,
        })
    };
    let mut items = vec![
        RolloutItem::ResponseItem(user_message("user A")),
        RolloutItem::ResponseItem(user_message("user B")),
        compacted_summary("summary B"),
        rolled_back(1),
        RolloutItem::ResponseItem(user_message("user C")),
        control(CompactionControlAction::DeferOnce),
        control(CompactionControlAction::CompactNow),
        compacted_summary("summary C"),
    ];
    let rebuilt = session
        .reconstruct_history_from_rollout(&turn, &items)
        .await;
    assert_eq!(rebuilt.pressure_window_number, 1);
    assert_eq!(rebuilt.compaction_control, None);
    assert!(!rebuilt.deferral_used);

    // One made since that compaction is.
    items.push(control(CompactionControlAction::DeferOnce));
    let rebuilt = session
        .reconstruct_history_from_rollout(&turn, &items)
        .await;
    assert_eq!(
        rebuilt.compaction_control.map(|control| control.action),
        Some(CompactionControlAction::DeferOnce)
    );
    assert!(rebuilt.deferral_used);
}

#[tokio::test]
async fn rollback_of_a_message_typed_during_a_manual_compaction_keeps_the_compaction() {
    // A standalone task prepares no context, so nothing it records belongs to the message.
    let (session, turn) = crate::chaos::tests::make_session_and_context().await;
    let items = vec![
        RolloutItem::ResponseItem(user_message("user A")),
        turn_started("compact", 950_000),
        compacted_summary("summary"),
        RolloutItem::ResponseItem(user_message("typed meanwhile")),
        turn_complete("compact"),
        rolled_back(1),
    ];
    let rebuilt = session
        .reconstruct_history_from_rollout(&turn, &items)
        .await;
    assert_eq!(rebuilt.history, vec![user_message("summary")]);
    assert_eq!(rebuilt.pressure_window_number, 1);
}

#[tokio::test]
async fn state_of_a_finished_or_crashed_turn_does_not_reach_a_later_rollback() {
    let (session, turn) = crate::chaos::tests::make_session_and_context().await;
    let started = turn_started("b", 950_000);
    let rollback = rolled_back(1);

    // The turn crashed before its prompt, and the rollback cuts ahead of where it started.
    let crashed = vec![
        RolloutItem::ResponseItem(assistant_message("kept")),
        RolloutItem::ResponseItem(user_message("user A")),
        RolloutItem::ResponseItem(assistant_message("reply A")),
        started.clone(),
        RolloutItem::TurnContext(turn.to_turn_context_item()),
        rollback.clone(),
        RolloutItem::ResponseItem(user_message("user C")),
        rollback.clone(),
    ];
    // The turn's prompt was journaled only as an event.
    let event_only = vec![
        started,
        user_message_event("user B"),
        RolloutItem::ResponseItem(assistant_message("kept")),
        turn_complete("b"),
        RolloutItem::ResponseItem(user_message("user C")),
        rollback,
    ];
    for (name, items) in [("crashed", crashed), ("event only", event_only)] {
        let rebuilt = session
            .reconstruct_history_from_rollout(&turn, &items)
            .await;
        assert_eq!(rebuilt.history, vec![assistant_message("kept")], "{name}");
    }
}

#[tokio::test]
async fn live_process_rollback_and_resume_after_compacted_turn_preserve_earlier_turns() {
    use crate::chaos::submission_loop::handlers;
    use crate::chaos::tests::attach_rollout_recorder;
    use crate::chaos::tests::make_session_and_context_with_rx;

    let (session, turn, _rx) = make_session_and_context_with_rx().await;
    let process_id = attach_rollout_recorder(&session).await;
    let first_ctx = turn.to_turn_context_item();
    let turn_a_id = context_turn_id(&first_ctx);
    let mut second_ctx = first_ctx.clone();
    second_ctx.turn_id = Some("turn-b".to_string());
    second_ctx.model = "rolled-back-model".to_string();

    session
        .persist_rollout_items(&[
            turn_started(turn_a_id.clone(), 950_000),
            RolloutItem::TurnContext(first_ctx.clone()),
            RolloutItem::ResponseItem(user_message("user A")),
            RolloutItem::ResponseItem(assistant_message("reply A")),
            turn_complete(turn_a_id),
            turn_started("turn-b", 950_000),
            RolloutItem::TurnContext(second_ctx),
            RolloutItem::ResponseItem(user_message("user B")),
            compacted_summary("summary B"),
            RolloutItem::ResponseItem(assistant_message("reply B")),
            turn_complete("turn-b"),
        ])
        .await;
    session.flush_rollout().await;

    handlers::process_rollback(&session, "rollback-1".to_string(), 1).await;
    assert_eq!(
        session.clone_history().await.raw_items(),
        vec![user_message("user A"), assistant_message("reply A")]
    );
    assert_eq!(session.state.lock().await.pressure.window_number(), 0);

    let persisted = snapshot_rollout(&session).await;
    let (resumed, _resumed_turn) = crate::chaos::tests::make_session_and_context().await;
    resume_history(&resumed, process_id, persisted).await;
    assert_eq!(
        resumed.clone_history().await.raw_items(),
        vec![user_message("user A"), assistant_message("reply A")]
    );
    assert_eq!(resumed.state.lock().await.pressure.window_number(), 0);
    assert_eq!(
        resumed.previous_turn_settings().await,
        Some(PreviousTurnSettings {
            model: turn.model_info.slug.clone(),
        })
    );
}

#[tokio::test]
async fn record_initial_history_resumed_bare_turn_context_does_not_seed_reference_context_item() {
    let (session, turn_context) = make_session_and_context().await;
    let previous_context_item = turn_context.to_turn_context_item();
    let rollout_items = vec![RolloutItem::TurnContext(previous_context_item.clone())];

    resume_history(&session, ProcessId::default(), rollout_items).await;

    assert!(session.reference_context_item().await.is_none());
}

#[tokio::test]
async fn record_initial_history_resumed_does_not_seed_reference_context_item_after_compaction() {
    let (session, turn_context) = make_session_and_context().await;
    let previous_context_item = turn_context.to_turn_context_item();
    let rollout_items = vec![
        RolloutItem::TurnContext(previous_context_item),
        compacted("", Vec::new()),
    ];

    resume_history(&session, ProcessId::default(), rollout_items).await;

    assert_eq!(session.previous_turn_settings().await, None);
    assert!(session.reference_context_item().await.is_none());
}

#[tokio::test]
async fn record_initial_history_resumed_turn_context_after_compaction_reestablishes_reference_context_item()
 {
    let (session, turn_context) = make_session_and_context().await;
    let previous_model = "previous-rollout-model";
    let previous_context_item =
        context_item_for_model(&turn_context, &turn_context.sub_id, previous_model);
    let previous_turn_id = context_turn_id(&previous_context_item);
    let rollout_items = vec![
        turn_started(previous_turn_id.clone(), 128_000),
        user_message_event("seed"),
        // Compaction clears baseline until a later TurnContextItem re-establishes it.
        compacted("", Vec::new()),
        RolloutItem::TurnContext(previous_context_item),
        turn_complete(previous_turn_id),
    ];

    resume_history(&session, ProcessId::default(), rollout_items).await;

    assert_eq!(
        session.previous_turn_settings().await,
        Some(PreviousTurnSettings {
            model: previous_model.to_string(),
        })
    );
    assert_reference_context_item(
        session.reference_context_item().await,
        context_item_for_model(&turn_context, &turn_context.sub_id, previous_model),
    );
}

#[tokio::test]
async fn record_initial_history_resumed_aborted_turn_clears_active_turn_for_compaction_accounting()
{
    let (session, turn_context) = make_session_and_context().await;
    let previous_model = "previous-rollout-model";
    let previous_context_item =
        context_item_for_model(&turn_context, &turn_context.sub_id, previous_model);
    let previous_turn_id = context_turn_id(&previous_context_item);
    let aborted_turn_id = "aborted-turn".to_string();

    let rollout_items = vec![
        turn_started(previous_turn_id.clone(), 128_000),
        user_message_event("seed"),
        RolloutItem::TurnContext(previous_context_item),
        turn_complete(previous_turn_id),
        turn_started(aborted_turn_id.clone(), 128_000),
        user_message_event("aborted"),
        turn_interrupted(aborted_turn_id),
        compacted("", Vec::new()),
    ];

    resume_history(&session, ProcessId::default(), rollout_items).await;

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
    use crate::function_tool::FunctionCallError;
    use chaos_context::pressure::Control;
    use chaos_context::pressure::Deferral;

    // Session A advances once through compaction (window 0 -> 1), enters the
    // reserve band at the end of a turn, and persists `<compaction_reflex>`.
    let (session_a, _events_a, process_id) = bounded_session_with_recorder(None).await;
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
    let persisted_after_reflex = snapshot_rollout(&session_a).await;

    // Session B resumes in a fresh process: window_id and reminder_claimed both
    // survive, no duplicate reflex fires, and `defer_once` with the noticed id succeeds.
    let (session_b, _events_b, _) = bounded_session_with_recorder(None).await;
    resume_history(&session_b, process_id, persisted_after_reflex.clone()).await;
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
    let (session_b_compact, _events_bc, _) = bounded_session_with_recorder(None).await;
    resume_history(
        &session_b_compact,
        process_id,
        persisted_after_reflex.clone(),
    )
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
    let mut persisted_after_deferral = persisted_after_reflex;
    persisted_after_deferral.extend(
        snapshot_rollout(&session_b)
            .await
            .into_iter()
            .filter(|item| matches!(item, RolloutItem::CompactionControl(_))),
    );

    let (session_c, _events_c, _) = bounded_session_with_recorder(Some("second-model")).await;
    resume_history(&session_c, process_id, persisted_after_deferral.clone()).await;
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
    let (fork, _fork_events, fork_process_id) = bounded_session_with_recorder(None).await;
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
    let fork_persisted = snapshot_rollout(&fork).await;

    let (fork_resumed, _fork_resumed_events, _) = bounded_session_with_recorder(None).await;
    resume_history(&fork_resumed, fork_process_id, fork_persisted).await;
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
    use crate::chaos::tests::make_session_and_context_with_rx;

    let (session, _rx, process_id) = bounded_session_with_recorder(None).await;
    let turn = session.new_default_turn().await;
    let turn_id = turn.sub_id.clone();

    session
        .persist_rollout_items(&[
            turn_started(turn_id.clone(), 950_000),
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
        .persist_rollout_items(&[turn_complete(turn_id)])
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
        "<compaction_reflex window_id=\"{window_id}\" window_number=\"0\">\n\
         spoofed\n</compaction_reflex>"
    );
    let (resumed, _, _resumed_rx) = make_session_and_context_with_rx().await;
    configure_bounded_million_window_session(&resumed, None).await;
    resume_history(
        &resumed,
        process_id,
        vec![
            RolloutItem::ResponseItem(user_message(&spoof_body)),
            RolloutItem::ResponseItem(assistant_message(&spoof_body)),
        ],
    )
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
    let previous_turn_id = context_turn_id(&previous_context_item);
    let current_model = "current-rollout-model";
    let current_turn_id = "current-turn".to_string();
    let unmatched_abort_turn_id = "other-turn".to_string();
    let current_context_item =
        context_item_for_model(&turn_context, &current_turn_id, current_model);

    let rollout_items = vec![
        turn_started(previous_turn_id.clone(), 128_000),
        user_message_event("seed"),
        RolloutItem::TurnContext(previous_context_item),
        turn_complete(previous_turn_id),
        turn_started(current_turn_id.clone(), 128_000),
        user_message_event("current"),
        turn_interrupted(unmatched_abort_turn_id),
        RolloutItem::TurnContext(current_context_item.clone()),
        turn_complete(current_turn_id),
    ];

    resume_history(&session, ProcessId::default(), rollout_items).await;

    assert_eq!(
        session.previous_turn_settings().await,
        Some(PreviousTurnSettings {
            model: current_model.to_string(),
        })
    );
    assert_reference_context_item(session.reference_context_item().await, current_context_item);
}

#[tokio::test]
async fn record_initial_history_resumed_trailing_incomplete_turn_compaction_clears_reference_context_item()
 {
    let (session, turn_context) = make_session_and_context().await;
    let previous_model = "previous-rollout-model";
    let previous_context_item =
        context_item_for_model(&turn_context, &turn_context.sub_id, previous_model);
    let previous_turn_id = context_turn_id(&previous_context_item);
    let incomplete_turn_id = "trailing-incomplete-turn".to_string();

    let rollout_items = vec![
        turn_started(previous_turn_id.clone(), 128_000),
        user_message_event("seed"),
        RolloutItem::TurnContext(previous_context_item),
        turn_complete(previous_turn_id),
        turn_started(incomplete_turn_id, 128_000),
        user_message_event("incomplete"),
        compacted("", Vec::new()),
    ];

    resume_history(&session, ProcessId::default(), rollout_items).await;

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
    let current_turn_id = context_turn_id(&current_context_item);

    let rollout_items = vec![
        turn_started(current_turn_id, 128_000),
        user_message_event("incomplete"),
        RolloutItem::TurnContext(current_context_item.clone()),
    ];

    resume_history(&session, ProcessId::default(), rollout_items).await;

    assert_eq!(
        session.previous_turn_settings().await,
        Some(PreviousTurnSettings {
            model: turn_context.model_info.slug.clone(),
        })
    );
    assert_reference_context_item(session.reference_context_item().await, current_context_item);
}

#[tokio::test]
async fn record_initial_history_resumed_replaced_incomplete_compacted_turn_clears_reference_context_item()
 {
    let (session, turn_context) = make_session_and_context().await;
    let previous_model = "previous-rollout-model";
    let previous_context_item =
        context_item_for_model(&turn_context, &turn_context.sub_id, previous_model);
    let previous_turn_id = context_turn_id(&previous_context_item);
    let compacted_incomplete_turn_id = "compacted-incomplete-turn".to_string();
    let replacing_turn_id = "replacing-turn".to_string();

    let rollout_items = vec![
        turn_started(previous_turn_id.clone(), 128_000),
        user_message_event("seed"),
        RolloutItem::TurnContext(previous_context_item),
        turn_complete(previous_turn_id),
        turn_started(compacted_incomplete_turn_id, 128_000),
        user_message_event("compacted"),
        compacted("", Vec::new()),
        // A newer TurnStarted replaces the incomplete compacted turn without a matching
        // completion/abort for the old one.
        turn_started(replacing_turn_id, 128_000),
    ];

    resume_history(&session, ProcessId::default(), rollout_items).await;

    assert_eq!(
        session.previous_turn_settings().await,
        Some(PreviousTurnSettings {
            model: previous_model.to_string(),
        })
    );
    assert!(session.reference_context_item().await.is_none());
}
