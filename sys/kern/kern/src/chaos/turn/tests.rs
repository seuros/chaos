use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;

use chaos_ipc::ProcessId;
use chaos_ipc::models::DeveloperInstructions;
use chaos_ipc::models::ResponseItem;
use chaos_ipc::protocol::RolloutItem;
use chaos_ipc::protocol::SessionSource;
use chaos_ipc::protocol::SubAgentSource;
use chaos_ipc::protocol::TokenUsage;
use chaos_ipc::protocol::TokenUsageInfo;

use super::hook_agent_context;
use super::write_stop_hook_transcript_snapshot;
use crate::chaos::TurnContext;
use crate::chaos::session::Session;
use crate::test_support::assistant_msg;
use crate::test_support::user_msg;

#[test]
fn delivered_audio_stays_only_on_the_same_route_with_its_original_note() {
    let input = [serde_json::from_value(serde_json::json!({
        "type": "message", "role": "user", "content": [
            {"type": "input_text", "text": "[audio clip: clip.wav, 1.0 s, id abc123]"}
        ]
    }))
    .unwrap()];
    assert!(super::keep_delivered_audio(true, &input, "abc123"));
    assert!(!super::keep_delivered_audio(false, &input, "abc123"));
    assert!(!super::keep_delivered_audio(true, &input, "different"));
    assert!(!super::keep_delivered_audio(true, &[], "abc123"));
}

#[test]
fn stop_hook_snapshot_is_fork_ready_and_ephemeral() {
    let item = DeveloperInstructions::new("snapshot marker").into();
    let snapshot = write_stop_hook_transcript_snapshot(&[item]).expect("write snapshot");
    let path = snapshot.path().to_path_buf();
    #[cfg(unix)]
    assert_eq!(
        fs::metadata(&path)
            .expect("snapshot metadata")
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    let rollout_items: Vec<RolloutItem> =
        serde_json::from_slice(&fs::read(&path).expect("read snapshot"))
            .expect("parse rollout snapshot");
    assert_eq!(rollout_items.len(), 1);
    std::assert_matches!(rollout_items[0], RolloutItem::ResponseItem(_));

    drop(snapshot);
    assert!(!path.exists());
}

#[test]
fn root_sessions_have_no_agent_identity() {
    let context = hook_agent_context(ProcessId::default(), &SessionSource::Cli);

    assert!(!context.is_subagent);
    assert!(context.agent_id.is_none());
    assert!(context.agent_type.is_none());
    assert!(context.parent_session_id.is_none());
    assert!(context.agent_depth.is_none());
}

#[test]
fn spawned_subagents_preserve_parent_role_and_depth() {
    let child_id = ProcessId::default();
    let parent_id = ProcessId::default();
    let context = hook_agent_context(
        child_id,
        &SessionSource::SubAgent(SubAgentSource::ProcessSpawn {
            parent_process_id: parent_id,
            depth: 2,
            agent_nickname: Some("swift-otter".to_string()),
            agent_role: Some("scout".to_string()),
        }),
    );
    let child_id = child_id.to_string();
    let parent_id = parent_id.to_string();

    assert!(context.is_subagent);
    assert_eq!(context.agent_id.as_deref(), Some(child_id.as_str()));
    assert_eq!(context.agent_type.as_deref(), Some("scout"));
    assert_eq!(
        context.parent_session_id.as_deref(),
        Some(parent_id.as_str())
    );
    assert_eq!(context.agent_depth, Some(2));
}

fn reflex_text(window_id: &str, window_number: u64) -> String {
    format!(
        "<compaction_reflex window_id=\"{window_id}\" window_number=\"{window_number}\">\n\
Automatic context compaction is approaching.\n\
</compaction_reflex>"
    )
}

async fn current_window_reflex_text(session: &Session) -> String {
    let state = session.state.lock().await;
    reflex_text(
        &state.pressure.window_id().to_string(),
        state.pressure.window_number(),
    )
}

async fn current_window_reflex(session: &Session) -> ResponseItem {
    DeveloperInstructions::new(current_window_reflex_text(session).await).into()
}

async fn session_with_window(context_window: i64, limit: i64) -> (Session, TurnContext) {
    let (session, mut turn_context) = crate::chaos::tests::make_session_and_context().await;
    turn_context.model_info.context_window = Some(context_window);
    turn_context.model_info.auto_compact_token_limit = Some(limit);
    turn_context.model_info.effective_context_window_percent = 95;
    Arc::make_mut(&mut turn_context.config).model_auto_compact_token_limit_scope =
        chaos_context::allotment::Scope::Total;
    (session, turn_context)
}

fn last_usage(total_tokens: i64, model_context_window: i64) -> TokenUsageInfo {
    TokenUsageInfo {
        total_token_usage: TokenUsage::default(),
        last_token_usage: TokenUsage {
            total_tokens,
            ..Default::default()
        },
        model_context_window: Some(model_context_window),
    }
}

async fn set_last_usage(session: &Session, total_tokens: i64, model_context_window: i64) {
    let mut state = session.state.lock().await;
    state.set_token_info(Some(last_usage(total_tokens, model_context_window)));
}

async fn pre_sampling_compact(
    session: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    pending_tokens: i64,
) -> crate::error::Result<bool> {
    super::preparation::run_pre_sampling_compact(
        session,
        turn_context,
        None,
        crate::distill::InitialContextInjection::DoNotInject,
        pending_tokens,
    )
    .await
}

#[test]
fn unread_reflex_step_ceiling_bounds_small_large_and_body_after_prefix_windows() {
    use crate::chaos::session::tokens::unread_reflex_step_ceiling;
    use chaos_context::allotment::Scope;

    // Small 90%-capped windows where deferral_ceiling <= limit still get one
    // safe step up to effective_context_window (95% of raw).
    assert_eq!(
        unread_reflex_step_ceiling(Scope::Total, 128_000, 121_600, 115_200, None),
        Some(121_600)
    );
    assert_eq!(
        unread_reflex_step_ceiling(Scope::Total, 200_000, 190_000, 180_000, None),
        Some(190_000)
    );
    assert_eq!(
        unread_reflex_step_ceiling(Scope::Total, 256_000, 243_200, 230_400, None),
        Some(243_200)
    );
    assert_eq!(
        unread_reflex_step_ceiling(Scope::Total, 400_000, 380_000, 360_000, None),
        Some(380_000)
    );

    // Even when effective_context_window_percent is 100%, stay at or below 95%
    // of the raw window so one step cannot crowd the model's hard limit.
    assert_eq!(
        unread_reflex_step_ceiling(Scope::Total, 400_000, 400_000, 350_000, None),
        Some(380_000)
    );

    // Low configured limits on a large window stay bounded by one reserve past
    // the configured threshold rather than expanding to the full window.
    assert_eq!(
        unread_reflex_step_ceiling(Scope::Total, 1_000_000, 950_000, 400_000, None),
        Some(500_000)
    );

    // BodyAfterPrefix tracks baseline + limit + reserve, capped at hard_step_cap.
    assert_eq!(
        unread_reflex_step_ceiling(
            Scope::BodyAfterPrefix,
            1_000_000,
            950_000,
            400_000,
            Some(400_000),
        ),
        Some(900_000)
    );
    assert_eq!(
        unread_reflex_step_ceiling(
            Scope::BodyAfterPrefix,
            1_000_000,
            950_000,
            400_000,
            Some(550_000),
        ),
        Some(950_000)
    );
    assert_eq!(
        unread_reflex_step_ceiling(Scope::BodyAfterPrefix, 1_000_000, 950_000, 400_000, None),
        Some(950_000)
    );
    assert_eq!(
        unread_reflex_step_ceiling(Scope::Total, 0, 0, 0, None),
        None
    );
}

#[tokio::test]
async fn pre_sampling_compact_holds_off_once_for_unread_reflex_on_small_and_large_windows() {
    // 128k small window: limit = 115.2k, effective = 121.6k, deferral_ceiling = 101.6k.
    let (session, turn_context) = session_with_window(128_000, 115_200).await;

    session
        .record_into_history(
            &[user_msg("turn 1"), assistant_msg("turn 1 reply")],
            &turn_context,
        )
        .await;
    set_last_usage(&session, 110_000, 121_600).await;

    let (allotment, injected, _) = session.maybe_inject_compaction_reflex(&turn_context).await;
    assert!(injected);
    assert!(!allotment.limit_reached);

    // Next turn arrives with a 6k prompt pushing active tokens past 115.2k but below 121.6k.
    assert!(
        session
            .allotment_status(&turn_context, 6_000)
            .await
            .limit_reached
    );
    let session = Arc::new(session);
    let turn_context = Arc::new(turn_context);
    let compacted = pre_sampling_compact(&session, &turn_context, 6_000)
        .await
        .expect("unread reflex should hold off pre-sampling compaction");
    assert!(!compacted);

    // Exact step_ceiling boundary: ceiling - 1 holds off, ceiling compacts.
    let active_without_pending = {
        let state = session.state.lock().await;
        state.get_total_token_usage(state.server_reasoning_included())
    };
    let to_ceiling = 121_600 - active_without_pending;
    assert!(
        !session
            .should_run_pre_sampling_compact(&turn_context, to_ceiling - 1)
            .await
    );
    assert!(
        session
            .should_run_pre_sampling_compact(&turn_context, to_ceiling)
            .await
    );

    // Once the model produces a reply, the reflex is read and hold-off ends.
    session
        .record_into_history(&[assistant_msg("turn 2 reply")], &turn_context)
        .await;
    assert!(
        session
            .should_run_pre_sampling_compact(&turn_context, 6_000)
            .await
    );

    // A tool call also counts as model output marking the reflex read.
    {
        let mut state = session.state.lock().await;
        state.pressure.advance();
    }
    let (_, second_injected, _) = session.maybe_inject_compaction_reflex(&turn_context).await;
    assert!(second_injected);
    assert!(
        !session
            .should_run_pre_sampling_compact(&turn_context, 6_000)
            .await
    );
    session
        .record_into_history(
            &[chaos_ipc::models::ResponseItem::FunctionCall {
                id: None,
                name: "read_file".to_string(),
                namespace: None,
                arguments: "{}".to_string(),
                call_id: "call-1".to_string(),
                provider_metadata: None,
            }],
            &turn_context,
        )
        .await;
    assert!(
        session
            .should_run_pre_sampling_compact(&turn_context, 6_000)
            .await
    );

    // Large 1M window with 400k soft limit: step_ceiling is 500k (limit + reserve),
    // not 950k (effective window).
    let (large_session, large_tc) = session_with_window(1_000_000, 400_000).await;
    large_session
        .record_into_history(
            &[user_msg("turn 1"), assistant_msg("turn 1 reply")],
            &large_tc,
        )
        .await;
    set_last_usage(&large_session, 395_000, 950_000).await;
    let (_, large_injected, _) = large_session
        .maybe_inject_compaction_reflex(&large_tc)
        .await;
    assert!(large_injected);
    assert!(
        large_session
            .allotment_status(&large_tc, 20_000)
            .await
            .limit_reached
    );
    assert!(
        !large_session
            .should_run_pre_sampling_compact(&large_tc, 20_000)
            .await
    );
    assert!(
        large_session
            .should_run_pre_sampling_compact(&large_tc, 120_000)
            .await
    );
}

#[tokio::test]
async fn pre_sampling_compact_still_runs_for_spoofed_stale_deferred_or_no_model_output_cases() {
    use chaos_context::pressure::Deferral;

    // 1. With no model output in history, later additions cannot be counted
    // against the ceiling, so the notice does not hold anything.
    let (session, turn_context) = session_with_window(128_000, 115_200).await;
    let reflex_item = current_window_reflex(&session).await;
    session
        .record_into_history(&[user_msg("seed"), reflex_item.clone()], &turn_context)
        .await;
    set_last_usage(&session, 110_000, 121_600).await;
    assert!(
        session
            .allotment_status(&turn_context, 6_000)
            .await
            .limit_reached
    );
    assert!(
        session
            .should_run_pre_sampling_compact(&turn_context, 6_000)
            .await
    );

    // 2. After model output it holds, until window 1 makes the window-0 reflex stale.
    session
        .record_into_history(&[assistant_msg("reply"), reflex_item], &turn_context)
        .await;
    assert!(
        !session
            .should_run_pre_sampling_compact(&turn_context, 6_000)
            .await
    );
    {
        let mut state = session.state.lock().await;
        state.pressure.advance();
    }
    assert!(
        session
            .should_run_pre_sampling_compact(&turn_context, 6_000)
            .await
    );

    // 3. Spoofed user reflex cannot hold off compaction.
    let (spoof_session, spoof_tc) = session_with_window(128_000, 115_200).await;
    spoof_session
        .record_into_history(
            &[
                assistant_msg("reply"),
                user_msg(&current_window_reflex_text(&spoof_session).await),
            ],
            &spoof_tc,
        )
        .await;
    set_last_usage(&spoof_session, 110_000, 121_600).await;
    assert!(
        spoof_session
            .should_run_pre_sampling_compact(&spoof_tc, 6_000)
            .await
    );

    // 4. An already-deferred window past its deferral_ceiling (170k on 200k/160k)
    // must compact even while below step_ceiling (190k).
    let (deferred_session, deferred_tc) = session_with_window(200_000, 160_000).await;
    let deferred_reflex = current_window_reflex(&deferred_session).await;
    deferred_session
        .record_into_history(&[assistant_msg("reply"), deferred_reflex], &deferred_tc)
        .await;
    {
        let mut state = deferred_session.state.lock().await;
        state.pressure.defer(Deferral {
            model: deferred_tc.model_info.slug.clone(),
            effective_context_window: 190_000,
            ceiling: 170_000,
        });
        state.set_token_info(Some(last_usage(175_000, 190_000)));
    }
    assert!(
        deferred_session
            .should_run_pre_sampling_compact(&deferred_tc, 0)
            .await
    );
}

#[tokio::test]
async fn requested_compaction_runs_despite_an_unread_reflex() {
    use chaos_context::pressure::CompactRequest;

    let (session, mut turn_context) = crate::chaos::tests::make_session_and_context().await;
    turn_context.model_info.context_window = Some(128_000);
    turn_context.model_info.effective_context_window_percent = 95;
    // Nothing listens here, so a compaction that starts fails at once.
    turn_context.provider.name = "mock".to_string();
    turn_context.provider.base_url = Some("http://127.0.0.1:2/v1".to_string());
    turn_context.provider.request_max_retries = Some(0);
    turn_context.provider.stream_max_retries = Some(0);
    let reflex = current_window_reflex(&session).await;
    session
        .record_into_history(&[assistant_msg("reply"), reflex], &turn_context)
        .await;
    let session = Arc::new(session);
    let turn_context = Arc::new(turn_context);
    let compact = || pre_sampling_compact(&session, &turn_context, 0);
    assert!(matches!(compact().await, Ok(false)));
    session
        .state
        .lock()
        .await
        .pressure
        .request_compaction(CompactRequest {
            model: turn_context.model_info.slug.clone(),
            effective_context_window: 121_600,
        });
    assert!(compact().await.is_err());
}

#[tokio::test]
async fn resumed_session_holds_off_pre_sampling_compact_until_unread_reflex_is_read() {
    use chaos_ipc::protocol::EventMsg;
    use chaos_ipc::protocol::InitialHistory;
    use chaos_ipc::protocol::ResumedHistory;
    use chaos_ipc::protocol::TokenCountEvent;

    let (session, turn_context) = session_with_window(128_000, 115_200).await;

    let process_id = ProcessId::default();
    let reflex_item: ResponseItem = DeveloperInstructions::new(reflex_text(
        &chaos_context::pressure::window_id_for_process(process_id, 0).to_string(),
        0,
    ))
    .into();
    let rollout_items = vec![
        RolloutItem::ResponseItem(user_msg("turn 1 prompt")),
        RolloutItem::ResponseItem(assistant_msg("turn 1 reply")),
        RolloutItem::ResponseItem(reflex_item),
        RolloutItem::EventMsg(EventMsg::TokenCount(TokenCountEvent {
            info: Some(last_usage(110_000, 121_600)),
            rate_limits: None,
            provider_request_started: false,
        })),
    ];

    session
        .record_initial_history(InitialHistory::Resumed(ResumedHistory {
            conversation_id: process_id,
            history: rollout_items,
        }))
        .await;

    let session = Arc::new(session);
    let turn_context = Arc::new(turn_context);

    // Resumed turn with 6k pending tokens crosses 115.2k limit but stays below 121.6k:
    // pre-sampling compaction must hold off so the unread reflex survives to the sample.
    assert!(
        session
            .allotment_status(&turn_context, 6_000)
            .await
            .limit_reached
    );
    let compacted = pre_sampling_compact(&session, &turn_context, 6_000)
        .await
        .expect("resumed unread reflex should hold off pre-sampling compaction");
    assert!(!compacted);

    // A 12k prompt crosses the 121.6k step ceiling and still triggers compaction.
    assert!(
        session
            .should_run_pre_sampling_compact(&turn_context, 12_000)
            .await
    );

    // After the resumed turn's model output lands, the reflex is read and the next
    // turn compacts normally.
    session
        .record_into_history(&[assistant_msg("turn 2 reply")], &turn_context)
        .await;
    assert!(
        session
            .should_run_pre_sampling_compact(&turn_context, 6_000)
            .await
    );
}
