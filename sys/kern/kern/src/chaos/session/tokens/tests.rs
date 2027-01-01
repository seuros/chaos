use super::*;
use chaos_context::allotment::Scope;

#[test]
fn observed_400k_window_keeps_distillation_reserve() {
    assert_eq!(
        deferral_ceiling_for_windows(400_000, 380_000),
        Some(360_000)
    );
}

#[test]
fn raw_window_safety_fraction_can_be_the_binding_ceiling() {
    assert_eq!(
        deferral_ceiling_for_windows(300_000, 295_000),
        Some(270_000)
    );
}

#[test]
fn deferral_ceiling_is_one_reserve_past_a_low_compaction_limit() {
    // 1M window, 400k limit: reserve = min(950k - 400k, 400k / 4) = 100k, so a
    // deferral may reach 500k, not the 900k window-derived ceiling.
    assert_eq!(
        deferral_ceiling_for_limits(1_000_000, 950_000, Some(400_000), Scope::Total),
        Some(500_000)
    );
}

#[test]
fn deferral_ceiling_keeps_the_window_ceiling_under_body_after_prefix() {
    // Under `body-after-prefix` the 400k limit is relative to a window
    // baseline that is not persisted across processes, so the ceiling stays
    // the window-derived one rather than a value that could not be
    // re-derived on resume.
    assert_eq!(
        deferral_ceiling_for_limits(1_000_000, 950_000, Some(400_000), Scope::BodyAfterPrefix),
        Some(900_000)
    );
}

#[test]
fn deferral_ceiling_keeps_the_window_bound_when_the_limit_is_near_it() {
    // Observed ChatGPT preset: 400k window, 350k limit.
    assert_eq!(
        deferral_ceiling_for_limits(400_000, 380_000, Some(350_000), Scope::Total),
        Some(360_000)
    );
    // Catalog default: an 80% limit under a 95% effective window.
    assert_eq!(
        deferral_ceiling_for_limits(200_000, 190_000, Some(160_000), Scope::Total),
        Some(170_000)
    );
}

#[test]
fn deferral_ceiling_without_a_compaction_limit_is_the_window_ceiling() {
    assert_eq!(
        deferral_ceiling_for_limits(400_000, 380_000, None, Scope::Total),
        Some(360_000)
    );
}

#[test]
fn compaction_reflex_uses_the_soft_to_hard_limit_gap() {
    assert_eq!(compaction_reflex_reserve(400_000, 350_000), 50_000);
    assert!(!compaction_reflex_due(50_001, 400_000, 350_000));
    assert!(compaction_reflex_due(50_000, 400_000, 350_000));
}

#[test]
fn compaction_reflex_keeps_a_minimum_reserve() {
    assert_eq!(compaction_reflex_reserve(100, 100), 1);
    assert!(compaction_reflex_due(1, 100, 100));
}

#[test]
fn compaction_reflex_does_not_fire_immediately_for_a_low_soft_limit() {
    assert_eq!(compaction_reflex_reserve(400_000, 100_000), 25_000);
    assert!(!compaction_reflex_due(100_000, 400_000, 100_000));
    assert!(compaction_reflex_due(25_000, 400_000, 100_000));
}

#[test]
fn compaction_reflex_follow_up_stays_below_the_fixed_ceiling() {
    assert!(compaction_reflex_follow_up_allowed(359_999, 360_000));
    assert!(!compaction_reflex_follow_up_allowed(360_000, 360_000));
    assert!(!compaction_reflex_follow_up_allowed(400_000, 360_000));
}

#[test]
fn compaction_reflex_addresses_the_agent_and_preserves_choice() {
    let instructions = compaction_reflex_instructions(
        "window-1",
        2,
        300_000,
        50_000,
        350_000,
        400_000,
        CompactionControlOffer::DeferOrCompact,
        None,
    );

    assert!(instructions.contains("for you, the continuing agent"));
    assert!(instructions.contains("Use your normal tools now"));
    assert!(instructions.contains("Do not manufacture memories"));
    assert!(instructions.contains("window_id=\"window-1\""));
    assert!(instructions.contains("window_number=\"2\""));
    assert!(instructions.contains("compaction_control"));
    assert!(instructions.contains("defer_once"));
}

#[test]
fn compaction_reflex_can_include_title_review_guidance() {
    let instructions = compaction_reflex_instructions(
        "window-1",
        2,
        300_000,
        50_000,
        350_000,
        400_000,
        CompactionControlOffer::DeferOrCompact,
        Some("<session_title_reflex>review title</session_title_reflex>"),
    );

    assert!(instructions.contains("<session_title_reflex>review title</session_title_reflex>"));
}

#[test]
fn small_and_large_windows_deliver_reflex_and_gate_deferral_accurately() {
    // Pins the table in seuros/chaos#256: Scope::Total, configured limit = 400k
    // (clamped to 90% raw by ModelInfo::auto_compact_token_limit), effective = 95% raw.
    for (raw_window, active_in_band, expected_due_from, expected_ceiling, expected_deferral) in [
        (128_000_i64, 110_000_i64, 108_800_i64, 101_600_i64, false),
        (200_000, 175_000, 170_000, 170_000, false),
        (256_000, 225_000, 217_600, 223_200, false),
        (400_000, 350_000, 340_000, 360_000, false),
        (420_000, 365_000, 357_000, 378_000, false),
        (450_000, 380_000, 372_500, 405_000, true),
        (1_000_000, 320_000, 300_000, 500_000, true),
    ] {
        let effective_window = (raw_window * 95) / 100;
        let limit = ((raw_window * 9) / 10).min(400_000);
        let reserve = compaction_reflex_reserve(effective_window, limit);
        assert_eq!(
            limit - reserve,
            expected_due_from,
            "due threshold for {raw_window}"
        );
        let ceiling =
            deferral_ceiling_for_limits(raw_window, effective_window, Some(limit), Scope::Total);
        assert_eq!(ceiling, Some(expected_ceiling), "ceiling for {raw_window}");

        let allotment = chaos_context::allotment::status(
            Scope::Total,
            active_in_band,
            None,
            chaos_context::allotment::Limits {
                auto_distill_token_limit: Some(limit),
                context_window: Some(effective_window),
                deferral_ceiling: ceiling,
            },
            false,
        );
        let remaining = allotment
            .tokens_until_distillation
            .expect("tokens_until_distillation");
        assert!(
            compaction_reflex_due(remaining, effective_window, limit),
            "reflex should be due at {active_in_band} on {raw_window}"
        );
        assert!(
            compaction_reflex_can_deliver(allotment.limit_reached, active_in_band, ceiling),
            "reflex should be deliverable across the full reserve band on {raw_window}"
        );
        assert_eq!(
            compaction_deferral_extends(
                expected_ceiling,
                ordinary_compaction_tokens(
                    Scope::Total,
                    active_in_band,
                    None,
                    limit,
                    effective_window,
                ),
            ),
            expected_deferral,
            "defer_once availability for {raw_window}"
        );
    }

    // Catalog 80% default on a 200k window (160k limit, 190k effective, 170k ceiling)
    // still has +10k safe deferral headroom and grants one post-threshold follow-up below 170k.
    let ceiling_200k_default =
        deferral_ceiling_for_limits(200_000, 190_000, Some(160_000), Scope::Total);
    assert_eq!(ceiling_200k_default, Some(170_000));
    for active_tokens in [150_000, 165_000] {
        assert!(compaction_deferral_extends(
            170_000,
            ordinary_compaction_tokens(Scope::Total, active_tokens, None, 160_000, 190_000),
        ));
    }
    assert!(compaction_reflex_can_deliver(
        true,
        165_000,
        ceiling_200k_default,
    ));
    assert!(!compaction_reflex_can_deliver(true, 182_000, Some(170_000),));
}

#[test]
fn compaction_reflex_names_only_the_controls_that_would_be_accepted() {
    for (offer, compact_now) in [
        (CompactionControlOffer::None, false),
        (CompactionControlOffer::CompactNow, true),
    ] {
        let instructions = compaction_reflex_instructions(
            "window-1", 0, 175_000, 5_000, 180_000, 190_000, offer, None,
        );

        assert!(instructions.contains("Automatic context compaction is approaching."));
        assert!(!instructions.contains("defer_once"), "{offer:?}");
        assert_eq!(
            instructions.contains("compact_now"),
            compact_now,
            "{offer:?}"
        );
    }
}

#[test]
fn history_has_compaction_reflex_matches_only_system_notice_for_exact_window() {
    let reflex_text = compaction_reflex_instructions(
        "window-a",
        3,
        320_000,
        80_000,
        400_000,
        950_000,
        CompactionControlOffer::DeferOrCompact,
        None,
    );
    let system_reflex: ResponseItem = DeveloperInstructions::new(reflex_text.clone()).into();
    assert!(history_has_compaction_reflex(
        std::slice::from_ref(&system_reflex),
        "window-a",
        3,
    ));
    assert!(!history_has_compaction_reflex(
        std::slice::from_ref(&system_reflex),
        "window-b",
        3,
    ));
    assert!(!history_has_compaction_reflex(
        std::slice::from_ref(&system_reflex),
        "window-a",
        4,
    ));

    for non_system_role in ["user", "assistant"] {
        let spoofed = ResponseItem::Message {
            id: None,
            role: non_system_role.to_string(),
            content: vec![ContentItem::InputText {
                text: reflex_text.clone(),
            }],
            end_turn: None,
            phase: None,
        };
        assert!(
            !history_has_compaction_reflex(&[spoofed], "window-a", 3),
            "role {non_system_role} must not claim a compaction reflex",
        );
    }

    let truncated: ResponseItem = DeveloperInstructions::new(
        "<compaction_reflex window_id=\"window-a\" window_number=\"3\">\nunclosed",
    )
    .into();
    assert!(!history_has_compaction_reflex(&[truncated], "window-a", 3));
}
