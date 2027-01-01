use super::*;
use chaos_ipc::protocol::SubAgentSource;

#[tokio::test]
async fn initial_context_scopes_minion_instructions_to_minions() {
    let (session, mut turn_context) = make_session_and_context().await;
    Arc::make_mut(&mut turn_context.config).minion_instructions =
        Some("CHILD_ONLY_BOUNDARY".to_string());
    turn_context.developer_instructions = Some("SESSION_DEVELOPER_BOUNDARY".to_string());
    let mut cases = vec![
        (SessionSource::Cli, false),
        (SessionSource::VSCode, false),
        (SessionSource::Exec, false),
        (SessionSource::Mcp, false),
        (SessionSource::Api, false),
        (SessionSource::Unknown, false),
        (SessionSource::SubAgent(SubAgentSource::Review), false),
        (SessionSource::SubAgent(SubAgentSource::Compact), false),
        (
            SessionSource::SubAgent(SubAgentSource::MemoryConsolidation),
            false,
        ),
        (
            SessionSource::SubAgent(SubAgentSource::Other("internal".into())),
            false,
        ),
    ];
    for (depth, role, included) in [
        (1, None, true),
        (2, Some("scout".to_string()), true),
        (
            1,
            Some(crate::minions::internal_agent_role("review", "test")),
            false,
        ),
    ] {
        cases.push((
            SessionSource::SubAgent(SubAgentSource::ProcessSpawn {
                parent_process_id: ProcessId::default(),
                depth,
                agent_nickname: None,
                agent_role: role,
            }),
            included,
        ));
    }
    for (source, included) in cases {
        turn_context.session_source = source.clone();
        let context = session.build_initial_context(&turn_context).await;
        let rendered = serde_json::to_string(&context).expect("serialize initial context");
        assert_eq!(
            rendered.matches("CHILD_ONLY_BOUNDARY").count(),
            usize::from(included),
            "wrong child instruction scope for {source:?}",
        );
        assert_eq!(
            rendered.matches("SESSION_DEVELOPER_BOUNDARY").count(),
            1,
            "general developer instructions must remain available for {source:?}",
        );
    }

    Arc::make_mut(&mut turn_context.config).minion_instructions = None;
    turn_context.session_source = SessionSource::SubAgent(SubAgentSource::ProcessSpawn {
        parent_process_id: ProcessId::default(),
        depth: 1,
        agent_nickname: None,
        agent_role: None,
    });
    let rendered = serde_json::to_string(&session.build_initial_context(&turn_context).await)
        .expect("serialize default child context");
    assert!(!rendered.contains("CHILD_ONLY_BOUNDARY"));
    assert!(rendered.contains("<supervision>"));
}

#[tokio::test]
async fn start_managed_network_proxy_applies_execpolicy_network_rules() -> anyhow::Result<()> {
    let spec = crate::config::NetworkProxySpec::from_config_and_constraints(
        NetworkProxyConfig::default(),
        None,
        &VfsPolicy::from(&SandboxPolicy::new_workspace_write_policy()),
    )?;
    let mut exec_policy = Policy::empty();
    exec_policy.add_network_rule(
        "example.com",
        NetworkRuleProtocol::Https,
        Decision::Allow,
        None,
    )?;

    let (started_proxy, _) = Session::start_managed_network_proxy(
        &spec,
        &exec_policy,
        &VfsPolicy::from(&SandboxPolicy::new_workspace_write_policy()),
        None,
        None,
        false,
        crate::config::NetworkProxyAuditMetadata::default(),
    )
    .await?;

    let current_cfg = started_proxy.proxy().current_cfg().await?;
    assert_eq!(
        current_cfg.network.allowed_domains,
        vec!["example.com".to_string()]
    );
    Ok(())
}

#[tokio::test]
async fn start_managed_network_proxy_ignores_invalid_execpolicy_network_rules() -> anyhow::Result<()>
{
    let spec = crate::config::NetworkProxySpec::from_config_and_constraints(
        NetworkProxyConfig::default(),
        Some(NetworkConstraints {
            allowed_domains: Some(vec!["managed.example.com".to_string()]),
            managed_allowed_domains_only: Some(true),
            ..Default::default()
        }),
        &VfsPolicy::from(&SandboxPolicy::new_workspace_write_policy()),
    )?;
    let mut exec_policy = Policy::empty();
    exec_policy.add_network_rule(
        "example.com",
        NetworkRuleProtocol::Https,
        Decision::Allow,
        None,
    )?;

    let (started_proxy, _) = Session::start_managed_network_proxy(
        &spec,
        &exec_policy,
        &VfsPolicy::from(&SandboxPolicy::new_workspace_write_policy()),
        None,
        None,
        false,
        crate::config::NetworkProxyAuditMetadata::default(),
    )
    .await?;

    let current_cfg = started_proxy.proxy().current_cfg().await?;
    assert_eq!(
        current_cfg.network.allowed_domains,
        vec!["managed.example.com".to_string()]
    );
    Ok(())
}

#[tokio::test]
async fn get_base_instructions_no_user_content() {
    let test_slugs = ["eliza", "ada", "legion", "ordis"];
    let models_response = crate::test_support::test_models_response(&test_slugs);
    let model_info_for_slug = |slug: &str, config: &Config| {
        let model = models_response
            .models
            .iter()
            .find(|candidate| candidate.slug == slug)
            .cloned()
            .unwrap_or_else(|| panic!("model slug {slug} is missing from test models"));
        model_info::with_config_overrides(model, config)
    };
    let test_cases = test_slugs
        .iter()
        .map(|slug| InstructionsTestCase { slug })
        .collect::<Vec<_>>();

    let (session, _turn_context) = make_session_and_context().await;
    let config = test_config();

    for test_case in test_cases {
        let model_info = model_info_for_slug(test_case.slug, &config);

        {
            let mut state = session.state.lock().await;
            state.session_configuration.base_instructions = model_info.base_instructions.clone();
        }

        let base_instructions = session.get_base_instructions().await;
        assert_eq!(base_instructions.text, model_info.base_instructions);
    }
}

#[tokio::test]
async fn reconstruct_history_matches_live_compactions() {
    let (session, turn_context) = make_session_and_context().await;
    let (rollout_items, expected) = sample_rollout(&session, &turn_context).await;

    let reconstruction_turn = session.new_default_turn().await;
    let reconstructed = session
        .reconstruct_history_from_rollout(reconstruction_turn.as_ref(), &rollout_items)
        .await;

    assert_eq!(expected, reconstructed.history);
}

#[tokio::test]
async fn reconstruct_history_uses_replacement_history_verbatim() {
    let (session, turn_context) = make_session_and_context().await;
    let summary_item = ResponseItem::Message {
        id: None,
        role: "user".to_string(),
        content: vec![ContentItem::InputText {
            text: "summary".to_string(),
        }],
        end_turn: None,
        phase: None,
    };
    let replacement_history = vec![
        summary_item.clone(),
        ResponseItem::Message {
            id: None,
            role: "system".to_string(),
            content: vec![ContentItem::InputText {
                text: "stale system instructions".to_string(),
            }],
            end_turn: None,
            phase: None,
        },
    ];
    let rollout_items = vec![RolloutItem::Compacted(CompactedItem {
        message: String::new(),
        replacement_history: replacement_history.clone(),
    })];

    let reconstructed = session
        .reconstruct_history_from_rollout(&turn_context, &rollout_items)
        .await;

    assert_eq!(reconstructed.history, replacement_history);
}

#[tokio::test]
async fn record_initial_history_reconstructs_resumed_transcript() {
    let (session, turn_context) = make_session_and_context().await;
    let (rollout_items, expected) = sample_rollout(&session, &turn_context).await;

    session
        .record_initial_history(InitialHistory::Resumed(ResumedHistory {
            conversation_id: ProcessId::default(),
            history: rollout_items,
        }))
        .await;

    let history = session.state.lock().await.clone_history();
    assert_eq!(expected, history.raw_items());
}

#[tokio::test]
async fn record_initial_history_new_defers_initial_context_until_first_turn() {
    let (session, _turn_context) = make_session_and_context().await;

    session.record_initial_history(InitialHistory::New).await;

    let history = session.clone_history().await;
    assert_eq!(history.raw_items().to_vec(), Vec::<ResponseItem>::new());
    assert!(session.reference_context_item().await.is_none());
    assert_eq!(session.previous_turn_settings().await, None);
}

#[tokio::test]
async fn resumed_history_injects_initial_context_on_first_context_update_only() {
    let (session, turn_context) = make_session_and_context().await;
    let (rollout_items, mut expected) = sample_rollout(&session, &turn_context).await;

    session
        .record_initial_history(InitialHistory::Resumed(ResumedHistory {
            conversation_id: ProcessId::default(),
            history: rollout_items,
        }))
        .await;

    let history_before_seed = session.state.lock().await.clone_history();
    assert_eq!(expected, history_before_seed.raw_items());

    session
        .record_context_updates_and_set_reference_context_item(&turn_context)
        .await;
    expected.extend(session.build_initial_context(&turn_context).await);
    let history_after_seed = session.clone_history().await;
    assert_eq!(expected, history_after_seed.raw_items());

    session
        .record_context_updates_and_set_reference_context_item(&turn_context)
        .await;
    let history_after_second_seed = session.clone_history().await;
    assert_eq!(
        history_after_seed.raw_items(),
        history_after_second_seed.raw_items()
    );
}

#[tokio::test]
async fn resumed_history_restores_process_cumulative_usage_and_continues_accumulating() {
    let (session, turn_context) = make_session_and_context().await;
    let (mut rollout_items, _expected) = sample_rollout(&session, &turn_context).await;

    let info1 = TokenUsageInfo {
        total_token_usage: TokenUsage {
            input_tokens: 10,
            cache_creation_input_tokens: 2,
            cache_read_input_tokens: 0,
            output_tokens: 20,
            reasoning_output_tokens: 0,
            total_tokens: 30,
            provider_request_count: 1,
        },
        last_token_usage: TokenUsage {
            input_tokens: 3,
            cache_creation_input_tokens: 1,
            cache_read_input_tokens: 0,
            output_tokens: 4,
            reasoning_output_tokens: 0,
            total_tokens: 7,
            provider_request_count: 1,
        },
        model_context_window: Some(1_000),
    };
    let info2 = TokenUsageInfo {
        total_token_usage: TokenUsage {
            input_tokens: 100,
            cache_creation_input_tokens: 20,
            cache_read_input_tokens: 50,
            output_tokens: 200,
            reasoning_output_tokens: 25,
            total_tokens: 375,
            provider_request_count: 4,
        },
        last_token_usage: TokenUsage {
            input_tokens: 10,
            cache_creation_input_tokens: 3,
            cache_read_input_tokens: 0,
            output_tokens: 20,
            reasoning_output_tokens: 5,
            total_tokens: 35,
            provider_request_count: 1,
        },
        model_context_window: Some(2_000),
    };

    rollout_items.push(RolloutItem::EventMsg(EventMsg::TokenCount(
        TokenCountEvent {
            info: Some(info1),
            rate_limits: None,
            provider_request_started: false,
        },
    )));
    rollout_items.push(RolloutItem::EventMsg(EventMsg::TokenCount(
        TokenCountEvent {
            info: None,
            rate_limits: None,
            provider_request_started: false,
        },
    )));
    rollout_items.push(RolloutItem::EventMsg(EventMsg::TokenCount(
        TokenCountEvent {
            info: Some(info2.clone()),
            rate_limits: None,
            provider_request_started: false,
        },
    )));
    rollout_items.push(RolloutItem::EventMsg(EventMsg::TokenCount(
        TokenCountEvent {
            info: None,
            rate_limits: None,
            provider_request_started: false,
        },
    )));

    session
        .record_initial_history(InitialHistory::Resumed(ResumedHistory {
            conversation_id: ProcessId::default(),
            history: rollout_items,
        }))
        .await;

    let actual = session.state.lock().await.token_info();
    assert_eq!(actual, Some(info2.clone()));

    let _model_request = session.record_provider_request_started(&turn_context).await;
    session
        .update_token_usage_info(
            &turn_context,
            Some(&TokenUsage {
                input_tokens: 25,
                cache_creation_input_tokens: 5,
                cache_read_input_tokens: 15,
                output_tokens: 7,
                reasoning_output_tokens: 2,
                total_tokens: 32,
                provider_request_count: 0,
            }),
        )
        .await;

    let after_resumed_turn = session
        .state
        .lock()
        .await
        .token_info()
        .expect("resumed token info");
    assert_eq!(after_resumed_turn.total_token_usage.input_tokens, 125);
    assert_eq!(
        after_resumed_turn
            .total_token_usage
            .cache_creation_input_tokens,
        25
    );
    assert_eq!(
        after_resumed_turn.total_token_usage.cache_read_input_tokens,
        65
    );
    assert_eq!(after_resumed_turn.total_token_usage.output_tokens, 207);
    assert_eq!(
        after_resumed_turn.total_token_usage.reasoning_output_tokens,
        27
    );
    assert_eq!(after_resumed_turn.total_token_usage.total_tokens, 407);
    assert_eq!(
        after_resumed_turn.total_token_usage.provider_request_count,
        5
    );
}

#[tokio::test]
async fn recompute_token_usage_uses_session_base_instructions() {
    let (session, turn_context) = make_session_and_context().await;

    let override_instructions = "SESSION_OVERRIDE_INSTRUCTIONS_ONLY".repeat(120);
    {
        let mut state = session.state.lock().await;
        state.session_configuration.base_instructions = override_instructions.clone();
    }

    let item = user_message("hello");
    session
        .record_into_history(std::slice::from_ref(&item), &turn_context)
        .await;

    let history = session.clone_history().await;
    let session_base_instructions = BaseInstructions {
        text: override_instructions,
    };
    let expected_tokens = history
        .estimate_token_count_with_base_instructions(&session_base_instructions)
        .expect("estimate with session base instructions");
    let model_estimated_tokens = history
        .estimate_token_count(&turn_context)
        .expect("estimate with model instructions");
    assert_ne!(expected_tokens, model_estimated_tokens);

    session.recompute_token_usage(&turn_context).await;

    let actual_tokens = session
        .state
        .lock()
        .await
        .token_info()
        .expect("token info")
        .last_token_usage
        .total_tokens;
    assert_eq!(actual_tokens, expected_tokens.max(0));
}

#[tokio::test]
async fn recompute_token_usage_updates_model_context_window() {
    let (session, mut turn_context) = make_session_and_context().await;

    {
        let mut state = session.state.lock().await;
        state.set_token_info(Some(TokenUsageInfo {
            total_token_usage: TokenUsage::default(),
            last_token_usage: TokenUsage::default(),
            model_context_window: Some(258_400),
        }));
    }

    turn_context.model_info.context_window = Some(128_000);
    turn_context.model_info.effective_context_window_percent = 100;

    session.recompute_token_usage(&turn_context).await;

    let actual = session.state.lock().await.token_info().expect("token info");
    assert_eq!(actual.model_context_window, Some(128_000));
}

#[tokio::test]
async fn compaction_reflex_is_model_visible_once_per_pressure_window() {
    let (session, mut turn_context) = make_session_and_context().await;
    turn_context.model_info.context_window = Some(400_000);
    turn_context.model_info.auto_compact_token_limit = Some(350_000);
    turn_context.model_info.effective_context_window_percent = 100;
    {
        let mut state = session.state.lock().await;
        state.set_token_info(Some(TokenUsageInfo {
            total_token_usage: TokenUsage::default(),
            last_token_usage: TokenUsage {
                total_tokens: 300_000,
                ..Default::default()
            },
            model_context_window: Some(400_000),
        }));
    }

    let (_, first_injected, first_follow_up_allowed) =
        session.maybe_inject_compaction_reflex(&turn_context).await;
    let (_, second_injected, _) = session.maybe_inject_compaction_reflex(&turn_context).await;

    assert!(first_injected);
    assert!(first_follow_up_allowed);
    assert!(!second_injected);
    let history = session.clone_history().await;
    let prompt_items = history.for_prompt(&turn_context.model_info.input_modalities);
    let reflex_count = prompt_items
        .iter()
        .filter(|item| match item {
            ResponseItem::Message { role, content, .. } if role == "system" => {
                content.iter().any(|content| {
                    matches!(
                        content,
                        ContentItem::InputText { text }
                            if text.starts_with("<compaction_reflex ")
                    )
                })
            }
            _ => false,
        })
        .count();
    assert_eq!(reflex_count, 1);
    // Control is disabled by default, so the notice must not name any.
    assert!(!format!("{prompt_items:?}").contains("compaction_control"));

    {
        let mut state = session.state.lock().await;
        state.pressure.advance();
    }
    let (_, next_window_injected, _) = session.maybe_inject_compaction_reflex(&turn_context).await;
    assert!(next_window_injected);

    {
        let mut state = session.state.lock().await;
        state.pressure.advance();
        state.set_token_info(Some(TokenUsageInfo {
            total_token_usage: TokenUsage::default(),
            last_token_usage: TokenUsage {
                total_tokens: 400_000,
                ..Default::default()
            },
            model_context_window: Some(400_000),
        }));
    }
    let (_, hard_limit_injected, hard_limit_follow_up_allowed) =
        session.maybe_inject_compaction_reflex(&turn_context).await;
    assert!(!hard_limit_injected);
    assert!(!hard_limit_follow_up_allowed);
}

#[tokio::test]
async fn compaction_reflex_fires_on_small_windows_and_gates_defer_once_on_headroom() {
    let (session, mut turn_context) = make_session_and_context().await;
    Arc::make_mut(&mut turn_context.config).agent_compaction_control =
        crate::config::AgentCompactionControl::Bounded;
    turn_context.model_info.auto_compact_token_limit = Some(400_000);
    turn_context.model_info.effective_context_window_percent = 95;

    // A baseline selects body-after-prefix; `spent` is a deferral already used
    // in this window whose control no longer applies.
    for (
        idx,
        (raw_window, active_tokens, prefix_baseline, spent, expect_defer_offer, expect_follow_up),
    ) in [
        (128_000_i64, 110_000_i64, None, false, false, false),
        (200_000, 175_000, None, false, false, false),
        (256_000, 225_000, None, false, false, false),
        (400_000, 350_000, None, false, false, true),
        (1_000_000, 320_000, None, false, true, true),
        (1_000_000, 320_000, None, true, false, true),
        (1_000_000, 870_000, Some(550_000_i64), false, false, true),
        (1_000_000, 870_000, Some(499_999), false, true, true),
    ]
    .into_iter()
    .enumerate()
    {
        turn_context.model_info.context_window = Some(raw_window);
        let effective_window = turn_context.model_context_window();
        Arc::make_mut(&mut turn_context.config).model_auto_compact_token_limit_scope =
            if prefix_baseline.is_some() {
                chaos_context::allotment::Scope::BodyAfterPrefix
            } else {
                chaos_context::allotment::Scope::Total
            };
        {
            let mut state = session.state.lock().await;
            if idx > 0 {
                state.pressure.advance();
            }
            if let Some(baseline) = prefix_baseline {
                state.pressure.set_estimated_baseline(baseline);
            }
            if spent {
                state.pressure.mark_deferral_used();
            }
            state.set_token_info(Some(TokenUsageInfo {
                total_token_usage: TokenUsage::default(),
                last_token_usage: TokenUsage {
                    total_tokens: active_tokens,
                    ..Default::default()
                },
                model_context_window: effective_window,
            }));
        }

        let (_, injected, follow_up_allowed) =
            session.maybe_inject_compaction_reflex(&turn_context).await;
        assert!(
            injected,
            "reflex should fire at {active_tokens} tokens on a {raw_window} window"
        );
        assert_eq!(
            follow_up_allowed, expect_follow_up,
            "unexpected follow_up_allowed for {raw_window}"
        );

        let history = session.clone_history().await;
        let prompt_items = history.for_prompt(&turn_context.model_info.input_modalities);
        let latest_reflex = prompt_items
            .iter()
            .rev()
            .find_map(|item| match item {
                ResponseItem::Message { role, content, .. } if role == "system" => {
                    content.iter().find_map(|content| match content {
                        ContentItem::InputText { text }
                            if text.starts_with("<compaction_reflex ") =>
                        {
                            Some(text.as_str())
                        }
                        _ => None,
                    })
                }
                _ => None,
            })
            .expect("injected compaction_reflex message");
        assert!(
            latest_reflex.contains(&format!("window_number=\"{idx}\"")),
            "expected reflex for window_number={idx} on {raw_window}"
        );
        assert_eq!(
            latest_reflex.contains("defer_once"),
            expect_defer_offer,
            "defer_once offer mismatch for {raw_window}"
        );
        assert!(
            latest_reflex.contains("compact_now"),
            "compact_now is accepted on every window, including {raw_window}"
        );
    }
}

#[tokio::test]
async fn record_initial_history_reconstructs_forked_transcript() {
    let (session, turn_context) = make_session_and_context().await;
    let (rollout_items, mut expected) = sample_rollout(&session, &turn_context).await;

    session
        .record_initial_history(InitialHistory::Forked(rollout_items))
        .await;

    let reconstruction_turn = session.new_default_turn().await;
    expected.extend(
        session
            .build_initial_context(reconstruction_turn.as_ref())
            .await,
    );
    let history = session.state.lock().await.clone_history();
    assert_eq!(expected, history.raw_items());
}

#[tokio::test]
async fn record_initial_history_forked_hydrates_previous_turn_settings() {
    let (session, turn_context) = make_session_and_context().await;
    let previous_model = "forked-rollout-model";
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
    let turn_id = previous_context_item
        .turn_id
        .clone()
        .expect("turn context should have turn_id");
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
                message: "forked seed".to_string(),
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
        .record_initial_history(InitialHistory::Forked(rollout_items))
        .await;

    assert_eq!(
        session.previous_turn_settings().await,
        Some(PreviousTurnSettings {
            model: previous_model.to_string(),
        })
    );
}

#[tokio::test]
async fn process_rollback_clears_history_when_num_turns_exceeds_existing_turns() {
    let (sess, tc, rx) = make_session_and_context_with_rx().await;
    attach_rollout_recorder(&sess).await;

    let initial_context = sess.build_initial_context(tc.as_ref()).await;
    let turn_1 = vec![user_message("turn 1 user")];
    let mut full_history = Vec::new();
    full_history.extend(initial_context.clone());
    full_history.extend(turn_1);
    sess.replace_history(full_history.clone(), Some(tc.to_turn_context_item()))
        .await;
    let rollout_items: Vec<RolloutItem> = full_history
        .into_iter()
        .map(RolloutItem::ResponseItem)
        .collect();
    sess.persist_rollout_items(&rollout_items).await;

    handlers::process_rollback(&sess, "sub-1".to_string(), 99).await;

    let rollback_event = wait_for_process_rolled_back(&rx).await;
    assert_eq!(rollback_event.num_turns, 99);

    let history = sess.clone_history().await;
    assert_eq!(initial_context, history.raw_items());
}

#[tokio::test]
async fn process_rollback_fails_without_persisted_session_history() {
    let (sess, tc, rx) = make_session_and_context_with_rx().await;

    let initial_context = sess.build_initial_context(tc.as_ref()).await;
    sess.record_into_history(&initial_context, tc.as_ref())
        .await;

    handlers::process_rollback(&sess, "sub-1".to_string(), 1).await;

    let error_event = wait_for_process_rollback_failed(&rx).await;
    assert_eq!(
        error_event.message,
        "thread rollback requires persisted session history"
    );
    assert_eq!(
        error_event.chaos_error_info,
        Some(ChaosErrorInfo::ProcessRollbackFailed)
    );
    assert_eq!(sess.clone_history().await.raw_items(), initial_context);
}

#[tokio::test]
async fn process_rollback_recomputes_previous_turn_settings_and_reference_context_from_replay() {
    let (sess, tc, rx) = make_session_and_context_with_rx().await;
    attach_rollout_recorder(&sess).await;

    let first_context_item = tc.to_turn_context_item();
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

    sess.persist_rollout_items(&[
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
        RolloutItem::EventMsg(EventMsg::TurnComplete(TurnCompleteEvent {
            turn_id: first_turn_id,
            last_agent_message: None,
        })),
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
        RolloutItem::EventMsg(EventMsg::TurnComplete(TurnCompleteEvent {
            turn_id: rolled_back_turn_id,
            last_agent_message: None,
        })),
    ])
    .await;
    sess.replace_history(
        vec![assistant_message("stale history")],
        Some(first_context_item.clone()),
    )
    .await;
    sess.set_previous_turn_settings(Some(PreviousTurnSettings {
        model: "stale-model".to_string(),
    }))
    .await;

    handlers::process_rollback(&sess, "sub-1".to_string(), 1).await;
    let rollback_event = wait_for_process_rolled_back(&rx).await;
    assert_eq!(rollback_event.num_turns, 1);

    assert_eq!(
        sess.clone_history().await.raw_items(),
        vec![turn_one_user, turn_one_assistant]
    );
    assert_eq!(
        sess.previous_turn_settings().await,
        Some(PreviousTurnSettings {
            model: tc.model_info.slug.clone(),
        })
    );
    assert_eq!(
        serde_json::to_value(sess.reference_context_item().await)
            .expect("serialize replay reference context item"),
        serde_json::to_value(Some(first_context_item))
            .expect("serialize expected reference context item")
    );
}

#[tokio::test]
async fn process_rollback_restores_cleared_reference_context_item_after_compaction() {
    let (sess, tc, rx) = make_session_and_context_with_rx().await;
    attach_rollout_recorder(&sess).await;

    let first_context_item = tc.to_turn_context_item();
    let first_turn_id = first_context_item
        .turn_id
        .clone()
        .expect("turn context should have turn_id");
    let compact_turn_id = "compact-turn".to_string();
    let rolled_back_turn_id = "rolled-back-turn".to_string();
    let compacted_history = vec![
        user_message("turn 1 user"),
        user_message("summary after compaction"),
    ];

    sess.persist_rollout_items(&[
        RolloutItem::EventMsg(EventMsg::TurnStarted(
            chaos_ipc::protocol::TurnStartedEvent {
                turn_id: first_turn_id.clone(),
                model_context_window: Some(128_000),
                collaboration_mode_kind: ModeKind::Default,
            },
        )),
        RolloutItem::EventMsg(EventMsg::UserMessage(UserMessageEvent {
            message: "turn 1 user".to_string(),
            images: None,
            local_images: Vec::new(),
            text_elements: Vec::new(),
        })),
        RolloutItem::TurnContext(first_context_item.clone()),
        RolloutItem::ResponseItem(user_message("turn 1 user")),
        RolloutItem::ResponseItem(assistant_message("turn 1 assistant")),
        RolloutItem::EventMsg(EventMsg::TurnComplete(TurnCompleteEvent {
            turn_id: first_turn_id,
            last_agent_message: None,
        })),
        RolloutItem::EventMsg(EventMsg::TurnStarted(
            chaos_ipc::protocol::TurnStartedEvent {
                turn_id: compact_turn_id.clone(),
                model_context_window: Some(128_000),
                collaboration_mode_kind: ModeKind::Default,
            },
        )),
        RolloutItem::Compacted(CompactedItem {
            message: "summary after compaction".to_string(),
            replacement_history: compacted_history.clone(),
        }),
        RolloutItem::EventMsg(EventMsg::TurnComplete(TurnCompleteEvent {
            turn_id: compact_turn_id,
            last_agent_message: None,
        })),
        RolloutItem::EventMsg(EventMsg::TurnStarted(
            chaos_ipc::protocol::TurnStartedEvent {
                turn_id: rolled_back_turn_id.clone(),
                model_context_window: Some(128_000),
                collaboration_mode_kind: ModeKind::Default,
            },
        )),
        RolloutItem::EventMsg(EventMsg::UserMessage(UserMessageEvent {
            message: "turn 2 user".to_string(),
            images: None,
            local_images: Vec::new(),
            text_elements: Vec::new(),
        })),
        RolloutItem::TurnContext(TurnContextItem {
            turn_id: Some(rolled_back_turn_id.clone()),
            model: "rolled-back-model".to_string(),
            ..first_context_item.clone()
        }),
        RolloutItem::ResponseItem(user_message("turn 2 user")),
        RolloutItem::ResponseItem(assistant_message("turn 2 assistant")),
        RolloutItem::EventMsg(EventMsg::TurnComplete(TurnCompleteEvent {
            turn_id: rolled_back_turn_id,
            last_agent_message: None,
        })),
    ])
    .await;
    sess.replace_history(
        vec![assistant_message("stale history")],
        Some(first_context_item),
    )
    .await;

    handlers::process_rollback(&sess, "sub-1".to_string(), 1).await;
    let rollback_event = wait_for_process_rolled_back(&rx).await;
    assert_eq!(rollback_event.num_turns, 1);

    assert_eq!(sess.clone_history().await.raw_items(), compacted_history);
    assert!(sess.reference_context_item().await.is_none());
}

#[tokio::test]
async fn process_rollback_fails_when_turn_in_progress() {
    let (sess, tc, rx) = make_session_and_context_with_rx().await;

    let initial_context = sess.build_initial_context(tc.as_ref()).await;
    sess.record_into_history(&initial_context, tc.as_ref())
        .await;

    *sess.active_turn.lock().await = Some(crate::state::ActiveTurn::default());
    handlers::process_rollback(&sess, "sub-1".to_string(), 1).await;

    let error_event = wait_for_process_rollback_failed(&rx).await;
    assert_eq!(
        error_event.chaos_error_info,
        Some(ChaosErrorInfo::ProcessRollbackFailed)
    );

    let history = sess.clone_history().await;
    assert_eq!(initial_context, history.raw_items());
}

#[tokio::test]
async fn process_rollback_fails_when_num_turns_is_zero() {
    let (sess, tc, rx) = make_session_and_context_with_rx().await;

    let initial_context = sess.build_initial_context(tc.as_ref()).await;
    sess.record_into_history(&initial_context, tc.as_ref())
        .await;

    handlers::process_rollback(&sess, "sub-1".to_string(), 0).await;

    let error_event = wait_for_process_rollback_failed(&rx).await;
    assert_eq!(error_event.message, "num_turns must be >= 1");
    assert_eq!(
        error_event.chaos_error_info,
        Some(ChaosErrorInfo::ProcessRollbackFailed)
    );

    let history = sess.clone_history().await;
    assert_eq!(initial_context, history.raw_items());
}

#[tokio::test]
async fn set_rate_limits_retains_previous_credits() {
    let chaos_home = tempfile::tempdir().expect("create temp dir");
    let config = build_test_config(chaos_home.path()).await;
    let config = Arc::new(config);
    let model = ModelsManager::get_model_offline_for_tests(config.model.as_deref());
    let model_info = ModelsManager::construct_model_info_offline_for_tests(model.as_str(), &config);
    let reasoning_effort = config.model_reasoning_effort;
    let collaboration_mode = CollaborationMode {
        mode: ModeKind::Default,
        settings: Settings {
            model,
            reasoning_effort,
            developer_instructions: None,
        },
    };
    let mode_registry = Arc::new(
        crate::modes::ModeRegistry::load(
            &config.chaos_home,
            crate::collaboration_modes::CollaborationModesConfig::default(),
        )
        .await
        .expect("load test mode registry"),
    );
    let mode_policy = crate::modes::ModePolicy::root(&mode_registry);
    let collaboration_mode = mode_registry
        .apply_mode(&mode_policy.active_mode, &collaboration_mode)
        .expect("apply test mode");
    let session_configuration = SessionConfiguration {
        provider: config.model_provider.clone(),
        collaboration_mode,
        mode_registry,
        mode_policy,
        mode_base_reasoning_effort: config.model_reasoning_effort,
        model_reasoning_summary: config.model_reasoning_summary,
        developer_instructions: config.developer_instructions.clone(),
        user_instructions: config.user_instructions.clone(),
        service_tier: None,
        personality: config.personality,
        base_instructions: config
            .base_instructions
            .clone()
            .unwrap_or_else(|| model_info.get_model_instructions(config.personality)),
        compact_prompt: config.compact_prompt.clone(),
        approval_policy: config.permissions.approval_policy.clone(),
        approvals_reviewer: config.approvals_reviewer,
        vfs_policy: config.permissions.vfs_policy.clone(),
        socket_policy: config.permissions.socket_policy,

        cwd: config.cwd.clone(),
        chaos_home: config.chaos_home.clone(),
        process_name: None,
        original_config_do_not_use: Arc::clone(&config),
        reloaded_models: None,
        metrics_service_name: None,
        app_server_client_name: None,
        session_source: SessionSource::Exec,
        dynamic_tools: Vec::new(),
        persist_extended_history: false,
        inherited_shell_environment: None,
        protected_context: None,
        protected_context_warnings: Vec::new(),
    };

    let mut state = SessionState::new(session_configuration);
    let initial = RateLimitSnapshot {
        limit_id: None,
        limit_name: None,
        primary: Some(RateLimitWindow {
            used_percent: 10.0,
            window_minutes: Some(15),
            resets_at: Some(1_700),
        }),
        secondary: None,
        credits: Some(CreditsSnapshot {
            has_credits: true,
            unlimited: false,
            balance: Some("10.00".to_string()),
        }),
        plan_type: Some(chaos_ipc::account::PlanType::Plus),
    };
    state.set_rate_limits("test-provider", initial.clone());

    let update = RateLimitSnapshot {
        limit_id: Some("chaos_other".to_string()),
        limit_name: Some("chaos_other".to_string()),
        primary: Some(RateLimitWindow {
            used_percent: 40.0,
            window_minutes: Some(30),
            resets_at: Some(1_800),
        }),
        secondary: Some(RateLimitWindow {
            used_percent: 5.0,
            window_minutes: Some(60),
            resets_at: Some(1_900),
        }),
        credits: None,
        plan_type: None,
    };
    state.set_rate_limits("test-provider", update.clone());

    assert_eq!(
        state.latest_rate_limits,
        Some(RateLimitSnapshot {
            limit_id: Some("chaos_other".to_string()),
            limit_name: Some("chaos_other".to_string()),
            primary: update.primary.clone(),
            secondary: update.secondary,
            credits: initial.credits,
            plan_type: initial.plan_type,
        })
    );
}

#[tokio::test]
async fn protected_context_is_restored_once_after_each_compaction() {
    use chaos_context::distill::build_compacted_history;
    use chaos_context::distill::insert_initial_context_before_last_real_user_or_summary;

    let (session, turn_context) = make_session_and_context().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let soul = dir.path().join("soul.md");
    std::fs::write(&soul, "PROTECTED_V1").expect("write soul");
    let mut config = (*turn_context.config).clone();
    config.protected_context_files = vec![soul.clone()];
    config.protected_context_max_bytes = 1024;
    let (snapshot, warnings) = crate::protected_context::load(&config)
        .await
        .expect("load snapshot");
    assert!(warnings.is_empty(), "{warnings:?}");
    session
        .state
        .lock()
        .await
        .session_configuration
        .protected_context = snapshot;
    // The file changes after the snapshot; nothing rebuilt later may see it.
    std::fs::write(&soul, "PROTECTED_V2").expect("rewrite soul");

    let count = |items: &[ResponseItem], marker: &str| {
        serde_json::to_string(items)
            .expect("serialize history")
            .matches(marker)
            .count()
    };
    let initial = session.build_initial_context(&turn_context).await;
    assert_eq!(count(&initial, "PROTECTED_V1"), 1);
    let rendered = serde_json::to_string(&initial).expect("serialize");
    let developer = rendered
        .find("PROTECTED_V1")
        .expect("protected text is present");
    let environment = rendered
        .find("<environment_context>")
        .expect("environment context is present");
    assert!(
        developer < environment,
        "the protected section precedes the environment context"
    );

    let mut history = initial;
    history.push(user_message("first request"));
    for round in 0..2 {
        let user_messages = crate::distill::collect_user_messages(&history);
        let compacted = build_compacted_history(Vec::new(), &user_messages, "summary");
        assert_eq!(
            count(&compacted, "PROTECTED_V1"),
            0,
            "the summary history alone drops developer context (round {round})"
        );
        history = insert_initial_context_before_last_real_user_or_summary(
            compacted,
            session.build_initial_context(&turn_context).await,
        );
        assert_eq!(count(&history, "PROTECTED_V1"), 1, "round {round}");
        assert_eq!(count(&history, "PROTECTED_V2"), 0, "round {round}");
    }
}
