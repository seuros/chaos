use std::sync::Arc;

use chaos_ipc::protocol::TokenUsage;
use chaos_ipc::protocol::TokenUsageInfo;
use tokio::sync::Mutex;

use super::*;

#[test]
fn stale_window_ids_are_rejected() {
    assert!(validate_window_id(Some("old"), "current").is_err());
    assert!(validate_window_id(Some("current"), "current").is_ok());
    assert!(validate_window_id(None, "current").is_ok());
}

#[test]
fn deferral_requires_reflex_and_capacity_but_retries_are_idempotent() {
    let deferral = Deferral {
        model: "model".to_string(),
        effective_context_window: 380_000,
        ceiling: 360_000,
    };
    for (label, control, reflex, used, active, expected) in [
        (
            "before reflex",
            Control::Normal,
            false,
            false,
            320_000,
            None,
        ),
        (
            "fresh request",
            Control::Normal,
            true,
            false,
            320_000,
            Some(false),
        ),
        ("already used", Control::Normal, true, true, 320_000, None),
        (
            "at ceiling",
            Control::Normal,
            true,
            false,
            deferral.ceiling,
            None,
        ),
        (
            "same retry at ceiling",
            Control::Deferred(deferral.clone()),
            true,
            true,
            deferral.ceiling,
            Some(true),
        ),
        (
            "compaction pending",
            Control::CompactRequested(CompactRequest {
                model: "model".to_string(),
                effective_context_window: 380_000,
            }),
            true,
            false,
            320_000,
            None,
        ),
    ] {
        assert_eq!(
            validate_defer_once(&control, reflex, used, active, 350_000, &deferral).ok(),
            expected,
            "{label}"
        );
    }
}

#[test]
fn deferral_is_refused_when_it_would_not_move_compaction_later() {
    // body-after-prefix, 400k limit on a 1M window (950k effective, 900k
    // ceiling): ordinary compaction runs at baseline + 400k, capped at 950k.
    let deferral = Deferral {
        model: "model".to_string(),
        effective_context_window: 950_000,
        ceiling: 900_000,
    };
    for (baseline, ordinary, accepted) in [
        (550_000, 950_000, false),
        (500_000, 900_000, false),
        (499_999, 899_999, true),
    ] {
        let computed = ordinary_compaction_tokens(
            chaos_context::allotment::Scope::BodyAfterPrefix,
            870_000,
            Some(baseline),
            400_000,
            950_000,
        );
        assert_eq!(computed, ordinary, "baseline {baseline}");
        assert_eq!(
            validate_defer_once(&Control::Normal, true, false, 870_000, computed, &deferral)
                .is_ok(),
            accepted,
            "baseline {baseline}"
        );
    }
}

#[tokio::test]
async fn handler_measures_deferral_room_from_the_live_window_baseline() {
    for (baseline, refusal) in [
        (550_000, "no safe extension"),
        // Past validation: stops only because the test session has no journal.
        (499_999, "no durable journal"),
    ] {
        let (session, mut turn) = crate::chaos::make_session_and_context().await;
        turn.model_info.context_window = Some(1_000_000);
        turn.model_info.effective_context_window_percent = 95;
        turn.model_info.auto_compact_token_limit = Some(400_000);
        let config = Arc::make_mut(&mut turn.config);
        config.agent_compaction_control = AgentCompactionControl::Bounded;
        config.model_auto_compact_token_limit_scope =
            chaos_context::allotment::Scope::BodyAfterPrefix;
        let window_id = {
            let mut state = session.state.lock().await;
            state.pressure.set_estimated_baseline(baseline);
            state.pressure.claim_reminder();
            state.set_token_info(Some(TokenUsageInfo {
                total_token_usage: TokenUsage::default(),
                last_token_usage: TokenUsage {
                    total_tokens: 870_000,
                    ..Default::default()
                },
                model_context_window: Some(950_000),
            }));
            state.pressure.window_id().to_string()
        };
        let result = CompactionControlHandler
            .handle(ToolInvocation {
                session: Arc::new(session),
                turn: Arc::new(turn),
                tracker: Arc::new(Mutex::new(
                    crate::turn_diff_tracker::TurnDiffTracker::default(),
                )),
                call_id: "defer".to_string(),
                tool_name: "compaction_control".to_string(),
                tool_namespace: None,
                payload: crate::tools::context::ToolPayload::Function {
                    arguments: serde_json::json!({
                        "action": "defer_once",
                        "window_id": window_id,
                    })
                    .to_string(),
                },
            })
            .await;
        let Err(FunctionCallError::RespondToModel(message)) = result else {
            panic!("baseline {baseline}: expected a refusal");
        };
        assert!(message.contains(refusal), "baseline {baseline}: {message}");
    }
}
