use super::super::*;
use anyhow::Result;
use chaos_test_fixtures::TEST_MODEL;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::path::PathBuf;

#[test]
fn mcp_list_tools_response_round_trips_runtime_statuses() -> Result<()> {
    let value = json!({
        "tools": {},
        "resources": {},
        "resource_templates": {},
        "auth_statuses": {},
        "server_versions": {"ready": "1.2.3", "tools_only": "0.4.0"},
        "server_capabilities": {
            "ready": {"tools": {}, "resources": {"subscribe": false}},
            "tools_only": {"tools": {}}
        },
        "server_statuses": {
            "ready": {"state": "ready"},
            "starting": {"state": "starting"},
            "failed": {"state": "failed", "error": "executable not found"},
            "cancelled": {"state": "cancelled"}
        },
        "servers": {
            "ready": {"transport": "http", "url": "https://ready.example/mcp", "enabled": true},
            "tools_only": {"transport": "stdio", "enabled": false}
        }
    });
    let event: McpListToolsResponseEvent = serde_json::from_value(value.clone())?;
    assert_eq!(serde_json::to_value(event)?, value);

    assert!(
        serde_json::from_value::<McpListToolsResponseEvent>(json!({
            "tools": {},
            "resources": {},
            "resource_templates": {},
            "auth_statuses": {}
        }))
        .is_err()
    );
    Ok(())
}

#[test]
fn list_models_response_round_trips_with_submission_correlation() -> Result<()> {
    let event = Event {
        id: "catalog-request".into(),
        msg: EventMsg::ListModelsResponse(ListModelsResponseEvent { models: Vec::new() }),
    };
    let value = serde_json::to_value(&event)?;
    assert_eq!(
        value,
        json!({
            "id": "catalog-request",
            "msg": {"type": "list_models_response", "models": []}
        })
    );
    let decoded: Event = serde_json::from_value(value.clone())?;
    assert_eq!(serde_json::to_value(decoded)?, value);
    assert_eq!(
        serde_json::from_value::<Op>(json!({"type": "list_models"}))?,
        Op::ListModels
    );
    Ok(())
}

#[test]
fn set_clamped_requires_backend_and_round_trips_selections() -> Result<()> {
    use crate::config_types::ClampBackend;

    let legacy = json!({"type": "set_clamped", "enabled": true});
    assert!(serde_json::from_value::<Op>(legacy).is_err());

    for (backend, name) in [
        (ClampBackend::ClaudeCode, "claude-code"),
        (ClampBackend::Antigravity, "antigravity"),
    ] {
        let op = Op::SetClamped {
            enabled: true,
            backend,
        };
        let value = serde_json::to_value(&op)?;
        assert_eq!(value["backend"], name);
        assert_eq!(serde_json::from_value::<Op>(value)?, op);
    }
    Ok(())
}

#[test]
fn session_meta_requires_source_and_explicit_instruction_selection() -> Result<()> {
    let imported = serde_json::to_value(RolloutItem::SessionMeta(SessionMetaLine {
        meta: SessionMeta {
            source: SessionSource::Imported,
            ..SessionMeta::default()
        },
        git: None,
    }))?;
    let item: RolloutItem = serde_json::from_value(imported.clone())?;
    let history = InitialHistory::Forked(vec![item]);
    assert_eq!(history.base_instructions(), None);
    assert_eq!(history.get_protected_context(), None);
    for field in ["source", "base_instructions"] {
        let mut incomplete = imported.clone();
        incomplete["payload"]
            .as_object_mut()
            .expect("meta")
            .remove(field);
        assert!(serde_json::from_value::<RolloutItem>(incomplete).is_err());
    }
    Ok(())
}

#[test]
fn session_meta_uses_registration_visibility_rules() -> Result<()> {
    for (visibility, deferred) in [
        (json!({"exposeToContext": false}), None),
        (
            json!({"exposeToContext": false, "deferLoading": false}),
            None,
        ),
        (json!({"deferLoading": true}), Some(true)),
        (json!({"deferLoading": null}), None),
        (json!({}), Some(false)),
    ] {
        let mut tool = json!({
            "name": "lookup",
            "description": "Look up a ticket",
            "inputSchema": {"type": "object"},
        });
        tool.as_object_mut()
            .expect("tool object")
            .extend(visibility.as_object().expect("visibility object").clone());
        let mut value = serde_json::to_value(SessionMeta::default())?;
        value["dynamic_tools"] = json!([tool]);
        let Some(deferred) = deferred else {
            assert!(serde_json::from_value::<SessionMeta>(value).is_err());
            continue;
        };
        let meta: SessionMeta = serde_json::from_value(value)?;
        let tools = meta.dynamic_tools.as_ref().expect("persisted tools");
        assert_eq!(tools[0].defer_loading, deferred);
        let serialized = serde_json::to_value(meta)?;
        assert_eq!(serialized["dynamic_tools"][0]["deferLoading"], deferred);
        assert!(
            serialized["dynamic_tools"][0]
                .get("exposeToContext")
                .is_none()
        );
    }
    for tools in [None, Some(serde_json::Value::Null), Some(json!([]))] {
        let mut value = serde_json::to_value(SessionMeta::default())?;
        if let Some(tools) = tools {
            value["dynamic_tools"] = tools;
        }
        let meta: SessionMeta = serde_json::from_value(value)?;
        assert!(meta.dynamic_tools.as_ref().is_none_or(Vec::is_empty));
    }
    Ok(())
}

#[test]
fn rollout_item_rejects_retired_undo_events() {
    for event_type in ["undo_started", "undo_completed"] {
        let item = serde_json::from_value::<RolloutItem>(json!({
            "type": "event_msg",
            "payload": {
                "type": event_type,
                "success": true,
                "message": null
            }
        }));
        assert!(item.is_err());
    }
}

#[test]
fn unknown_response_item_decodes_as_other() -> Result<()> {
    let snapshot: RolloutItem = serde_json::from_value(json!({
        "type": "response_item",
        "payload": {
            "type": "ghost_snapshot",
            "ghost_commit": {
                "id": "deadbeef",
                "parent": null,
                "preexisting_untracked_files": [],
                "preexisting_untracked_dirs": []
            }
        }
    }))?;
    std::assert_matches!(
        snapshot,
        RolloutItem::ResponseItem(crate::models::ResponseItem::Other)
    );

    Ok(())
}

#[test]
fn rollout_item_rejects_unknown_events() {
    let result = serde_json::from_value::<RolloutItem>(json!({
        "type": "event_msg",
        "payload": {
            "type": "not_a_real_event"
        }
    }));
    assert!(result.is_err());
}

#[test]
fn rollback_failed_error_does_not_affect_turn_status() {
    let event = ErrorEvent {
        message: "rollback failed".into(),
        chaos_error_info: Some(ChaosErrorInfo::ProcessRollbackFailed),
    };
    assert!(!event.affects_turn_status());
}

#[test]
fn generic_error_affects_turn_status() {
    let event = ErrorEvent {
        message: "generic".into(),
        chaos_error_info: Some(ChaosErrorInfo::Other),
    };
    assert!(event.affects_turn_status());
}

#[test]
fn user_input_answer_requires_call_id() {
    let mut answer = json!({
        "type": "user_input_answer", "id": "turn", "response": {"answers": {}}
    });
    assert!(serde_json::from_value::<Op>(answer.clone()).is_err());
    answer["call_id"] = json!("call");
    assert!(serde_json::from_value::<Op>(answer).is_ok());
}

#[test]
fn retired_user_input_operation_is_rejected() {
    assert!(serde_json::from_value::<Op>(json!({ "type": "user_input", "items": [] })).is_err());
}

#[test]
fn user_turn_round_trips_final_output_json_schema() -> Result<()> {
    let schema = json!({
        "type": "object",
        "properties": {
            "answer": { "type": "string" }
        },
        "required": ["answer"],
        "additionalProperties": false
    });
    let op = Op::UserTurn {
        items: Vec::new(),
        cwd: PathBuf::from("/tmp/work"),
        approval_policy: ApprovalPolicy::Headless,
        vfs_policy: VfsPolicy::unrestricted(),
        socket_policy: SocketPolicy::Enabled,
        model: TEST_MODEL.to_string(),
        effort: None,
        summary: None,
        service_tier: None,
        final_output_json_schema: Some(schema.clone()),
        collaboration_mode: None,
        personality: None,
    };

    let json_op = serde_json::to_value(&op)?;
    assert_eq!(json_op["type"], "user_turn");
    assert_eq!(json_op["final_output_json_schema"], schema);
    assert_eq!(serde_json::from_value::<Op>(json_op)?, op);

    Ok(())
}

#[test]
fn user_input_text_serializes_empty_text_elements() -> Result<()> {
    let input = UserInput::Text {
        text: "hello".to_string(),
        text_elements: Vec::new(),
    };

    let json_input = serde_json::to_value(input)?;
    assert_eq!(
        json_input,
        json!({
            "type": "text",
            "text": "hello",
            "text_elements": [],
        })
    );

    Ok(())
}

#[test]
fn user_message_event_serializes_empty_metadata_vectors() -> Result<()> {
    let event = UserMessageEvent {
        message: "hello".to_string(),
        images: None,
        local_images: Vec::new(),
        text_elements: Vec::new(),
    };

    let json_event = serde_json::to_value(event)?;
    assert_eq!(
        json_event,
        json!({
            "message": "hello",
            "local_images": [],
            "text_elements": [],
        })
    );

    Ok(())
}

#[test]
fn turn_aborted_event_requires_turn_id() {
    let event = serde_json::from_value::<EventMsg>(json!({
        "type": "turn_aborted",
        "reason": "interrupted",
    }));
    assert!(event.is_err());
}

#[test]
fn turn_progress_event_serializes_as_approximate_progress() -> Result<()> {
    let event = EventMsg::TurnProgress(TurnProgressEvent {
        turn_id: "turn-1".to_string(),
        approx_reasoning_tokens: 1200,
        approx_output_tokens: 300,
        approx_total_tokens: 1500,
    });

    assert_eq!(
        serde_json::to_value(event)?,
        json!({
            "type": "turn_progress",
            "turn_id": "turn-1",
            "approx_reasoning_tokens": 1200,
            "approx_output_tokens": 300,
            "approx_total_tokens": 1500,
        })
    );

    Ok(())
}

#[test]
fn session_mode_changed_event_serializes_display_safe_mode_state() -> Result<()> {
    let session_id = ProcessId::new();
    let event = EventMsg::SessionModeChanged(SessionModeChangedEvent {
        session_id,
        mode_id: "research".to_string(),
        mode_title: "Research".to_string(),
        mode_kind: crate::config_types::ModeKind::Default,
        model: TEST_MODEL.to_string(),
        reasoning_effort: Some(crate::openai_models::ReasoningEffort::High),
    });

    assert_eq!(
        serde_json::to_value(event)?,
        json!({
            "type": "session_mode_changed",
            "session_id": session_id,
            "mode_id": "research",
            "mode_title": "Research",
            "mode_kind": "default",
            "model": TEST_MODEL,
            "reasoning_effort": "high",
        })
    );

    Ok(())
}

#[test]
fn turn_context_item_deserializes_without_network() -> Result<()> {
    let item: TurnContextItem = serde_json::from_value(json!({
        "cwd": "/tmp",
        "approval_policy": "headless",
        "vfs_policy": { "kind": "unrestricted" },
        "socket_policy": "restricted",
        "model": TEST_MODEL,
        "model_provider": "openai",
        "summary": "auto",
    }))?;

    assert_eq!(item.trace_id, None);
    assert_eq!(item.network, None);
    Ok(())
}

#[test]
fn turn_context_item_serializes_network_when_present() -> Result<()> {
    let item = TurnContextItem {
        model_provider: "openai".into(),
        turn_id: None,
        trace_id: None,
        cwd: PathBuf::from("/tmp"),
        current_date: None,
        timezone: None,
        approval_policy: ApprovalPolicy::Headless,
        vfs_policy: VfsPolicy::unrestricted(),
        socket_policy: SocketPolicy::Restricted,
        network: Some(TurnContextNetworkItem {
            allowed_domains: vec!["api.example.com".to_string()],
            denied_domains: vec!["blocked.example.com".to_string()],
        }),
        model: TEST_MODEL.to_string(),
        personality: None,
        collaboration_mode: None,
        effort: None,
        summary: ReasoningSummaryConfig::Auto,
        user_instructions: None,
        developer_instructions: None,
        final_output_json_schema: None,
        truncation_policy: None,
    };

    let value = serde_json::to_value(item)?;
    assert_eq!(value["model_provider"], "openai");
    let roundtrip: TurnContextItem = serde_json::from_value(value.clone())?;
    assert_eq!(roundtrip.model_provider, "openai");
    let mut missing_provider = value.clone();
    missing_provider
        .as_object_mut()
        .unwrap()
        .remove("model_provider");
    assert!(serde_json::from_value::<TurnContextItem>(missing_provider).is_err());
    assert_eq!(
        value["network"],
        json!({
            "allowed_domains": ["api.example.com"],
            "denied_domains": ["blocked.example.com"],
        })
    );
    Ok(())
}

/// Serialize Event to verify that its JSON representation has the expected
/// amount of nesting.
#[test]
fn serialize_event() -> Result<()> {
    let conversation_id = ProcessId::from_string("67e55044-10b1-426f-9247-bb680e5fe0c8")?;
    let vfs_policy = VfsPolicy::from(&SandboxPolicy::new_read_only_policy());
    let event = Event {
        id: "1234".to_string(),
        msg: EventMsg::SessionConfigured(SessionConfiguredEvent {
            session_id: conversation_id,
            forked_from_id: None,
            process_name: None,
            model: "chaos-mini-latest".to_string(),
            model_provider_id: "openai".to_string(),
            service_tier: None,
            approval_policy: ApprovalPolicy::Headless,
            approvals_reviewer: ApprovalsReviewer::User,
            vfs_policy: vfs_policy.clone(),
            socket_policy: SocketPolicy::Restricted,
            cwd: PathBuf::from("/home/user/project"),
            reasoning_effort: Some(ReasoningEffortConfig::default()),
            history_log_id: 0,
            history_entry_count: 0,
            initial_messages: None,
            network_proxy: None,
        }),
    };

    let expected = json!({
        "id": "1234",
        "msg": {
            "type": "session_configured",
            "session_id": "67e55044-10b1-426f-9247-bb680e5fe0c8",
            "model": "chaos-mini-latest",
            "model_provider_id": "openai",
            "approval_policy": "headless",
            "approvals_reviewer": "user",
            "vfs_policy": serde_json::to_value(vfs_policy)?,
            "socket_policy": "restricted",
            "cwd": "/home/user/project",
            "reasoning_effort": "medium",
            "history_log_id": 0,
            "history_entry_count": 0,
        }
    });
    assert_eq!(expected, serde_json::to_value(&event)?);
    Ok(())
}

#[test]
fn vec_u8_as_base64_serialization_and_deserialization() -> Result<()> {
    let event = ExecCommandOutputDeltaEvent {
        call_id: "call21".to_string(),
        stream: ExecOutputStream::Stdout,
        chunk: vec![1, 2, 3, 4, 5],
    };
    let serialized = serde_json::to_string(&event)?;
    assert_eq!(
        r#"{"call_id":"call21","stream":"stdout","chunk":"AQIDBAU="}"#,
        serialized,
    );

    let deserialized: ExecCommandOutputDeltaEvent = serde_json::from_str(&serialized)?;
    assert_eq!(deserialized, event);
    Ok(())
}

#[test]
fn serialize_mcp_startup_update_event() -> Result<()> {
    let event = Event {
        id: "init".to_string(),
        msg: EventMsg::McpStartupUpdate(McpStartupUpdateEvent {
            server: "srv".to_string(),
            status: McpStartupStatus::Failed {
                error: "boom".to_string(),
            },
        }),
    };

    let value = serde_json::to_value(&event)?;
    assert_eq!(value["msg"]["type"], "mcp_startup_update");
    assert_eq!(value["msg"]["server"], "srv");
    assert_eq!(value["msg"]["status"]["state"], "failed");
    assert_eq!(value["msg"]["status"]["error"], "boom");
    Ok(())
}

#[test]
fn serialize_mcp_startup_complete_event() -> Result<()> {
    let event = Event {
        id: "init".to_string(),
        msg: EventMsg::McpStartupComplete(McpStartupCompleteEvent {
            ready: vec!["a".to_string()],
            failed: vec![McpStartupFailure {
                server: "b".to_string(),
                error: "bad".to_string(),
            }],
            cancelled: vec!["c".to_string()],
        }),
    };

    let value = serde_json::to_value(&event)?;
    assert_eq!(value["msg"]["type"], "mcp_startup_complete");
    assert_eq!(value["msg"]["ready"][0], "a");
    assert_eq!(value["msg"]["failed"][0]["server"], "b");
    assert_eq!(value["msg"]["failed"][0]["error"], "bad");
    assert_eq!(value["msg"]["cancelled"][0], "c");
    Ok(())
}

#[test]
fn token_usage_info_new_or_append_updates_or_preserves_context_window() {
    let initial = Some(TokenUsageInfo {
        total_token_usage: TokenUsage::default(),
        last_token_usage: TokenUsage::default(),
        model_context_window: Some(258_400),
    });
    let last = Some(TokenUsage {
        input_tokens: 10,
        cache_creation_input_tokens: 0,
        cache_read_input_tokens: 0,
        output_tokens: 0,
        reasoning_output_tokens: 0,
        total_tokens: 10,
        provider_request_count: 0,
    });

    for (incoming, expected) in [(Some(128_000), 128_000), (None, 258_400)] {
        let info = TokenUsageInfo::new_or_append(&initial, &last, incoming)
            .expect("new_or_append should return info");
        assert_eq!(info.model_context_window, Some(expected));
    }
}

#[test]
fn token_usage_add_assign_sums_cache_creation_and_provider_requests() {
    let mut total = TokenUsage {
        input_tokens: 100,
        cache_creation_input_tokens: 20,
        cache_read_input_tokens: 30,
        output_tokens: 10,
        reasoning_output_tokens: 2,
        total_tokens: 110,
        provider_request_count: 1,
    };
    total.add_assign(&TokenUsage {
        input_tokens: 200,
        cache_creation_input_tokens: 40,
        cache_read_input_tokens: 50,
        output_tokens: 20,
        reasoning_output_tokens: 3,
        total_tokens: 220,
        provider_request_count: 2,
    });

    assert_eq!(
        total,
        TokenUsage {
            input_tokens: 300,
            cache_creation_input_tokens: 60,
            cache_read_input_tokens: 80,
            output_tokens: 30,
            reasoning_output_tokens: 5,
            total_tokens: 330,
            provider_request_count: 3,
        }
    );
    assert_eq!(total.cache_read_input(), 80);
    assert_eq!(total.uncached_input(), 160);
}

#[test]
fn token_usage_difference_since_handles_process_resume_and_counter_resets() {
    let baseline = TokenUsage {
        input_tokens: 1_000,
        cache_creation_input_tokens: 200,
        cache_read_input_tokens: 700,
        output_tokens: 100,
        reasoning_output_tokens: 10,
        total_tokens: 1_100,
        provider_request_count: 4,
    };
    let cumulative = TokenUsage {
        input_tokens: 1_100,
        cache_creation_input_tokens: 220,
        cache_read_input_tokens: 770,
        output_tokens: 110,
        reasoning_output_tokens: 12,
        total_tokens: 1_210,
        provider_request_count: 5,
    };

    assert_eq!(
        cumulative.difference_since(&baseline),
        TokenUsage {
            input_tokens: 100,
            cache_creation_input_tokens: 20,
            cache_read_input_tokens: 70,
            output_tokens: 10,
            reasoning_output_tokens: 2,
            total_tokens: 110,
            provider_request_count: 1,
        }
    );

    let reset = TokenUsage {
        input_tokens: 50,
        cache_creation_input_tokens: 10,
        cache_read_input_tokens: 30,
        output_tokens: 5,
        reasoning_output_tokens: 0,
        total_tokens: 55,
        provider_request_count: 1,
    };
    assert_eq!(reset.difference_since(&baseline), reset);
}

#[test]
fn token_usage_requires_cache_and_request_accounting() -> Result<()> {
    let usage = TokenUsage {
        input_tokens: 100,
        cache_creation_input_tokens: 20,
        cache_read_input_tokens: 30,
        output_tokens: 10,
        reasoning_output_tokens: 2,
        total_tokens: 110,
        provider_request_count: 3,
    };
    let value = serde_json::to_value(&usage)?;
    assert_eq!(value["cache_creation_input_tokens"], 20);
    assert_eq!(value["cache_read_input_tokens"], 30);
    assert_eq!(value["provider_request_count"], 3);

    assert!(
        serde_json::from_value::<TokenUsage>(json!({
            "input_tokens": 100,
            "cache_read_input_tokens": 30,
            "output_tokens": 10,
            "reasoning_output_tokens": 2,
            "total_tokens": 110
        }))
        .is_err()
    );
    Ok(())
}

#[test]
fn record_provider_request_preserves_last_usage_context_semantics() {
    let last = TokenUsage {
        input_tokens: 100,
        total_tokens: 110,
        ..TokenUsage::default()
    };
    let mut info = TokenUsageInfo {
        total_token_usage: last.clone(),
        last_token_usage: last.clone(),
        model_context_window: Some(128_000),
    };

    let request_count = info.record_provider_request();

    assert_eq!(request_count, 1);
    assert_eq!(info.total_token_usage.provider_request_count, 1);
    assert_eq!(info.last_token_usage, last);
}

#[test]
fn fill_to_context_window_preserves_process_usage_counters() {
    let cumulative = TokenUsage {
        input_tokens: 1_000,
        cache_creation_input_tokens: 200,
        cache_read_input_tokens: 700,
        output_tokens: 100,
        reasoning_output_tokens: 10,
        total_tokens: 1_100,
        provider_request_count: 4,
    };
    let mut info = TokenUsageInfo {
        total_token_usage: cumulative.clone(),
        last_token_usage: TokenUsage::default(),
        model_context_window: Some(128_000),
    };

    for window in [200_000, 1_000, 1_000] {
        info.fill_to_context_window(window);
        assert_eq!(info.total_token_usage, cumulative);
        assert_eq!(info.last_token_usage.total_tokens, window);
        assert_eq!(info.model_context_window, Some(window));
    }
}

#[test]
fn rollout_item_rejects_legacy_turn_context() {
    let legacy = json!({
        "type": "turn_context",
        "payload": {
            "turn_id": "019d7240",
            "cwd": "/home/seuros/Projects/reference/codex",
            "current_date": "2026-04-09",
            "timezone": "Africa/Casablanca",
            "approval_policy": "interactive",
            "sandbox_policy": {
                "type": "workspace-write",
                "network_access": false,
                "exclude_tmpdir_env_var": false,
                "exclude_slash_tmp": false
            },
            "model": TEST_MODEL,
            "model_provider": "openai",
            "summary": "concise"
        }
    });
    assert!(serde_json::from_value::<RolloutItem>(legacy).is_err());
}

fn assert_requires_canonical_policies<T>(canonical: &serde_json::Value)
where
    T: serde::de::DeserializeOwned,
{
    for field in ["vfs_policy", "socket_policy"] {
        let mut incomplete = canonical.clone();
        incomplete.as_object_mut().unwrap().remove(field);
        assert!(serde_json::from_value::<T>(incomplete).is_err());
    }
}

#[test]
fn turn_context_item_requires_canonical_sandbox_policies() -> Result<()> {
    let legacy = json!({
        "turn_id": "3",
        "cwd": "/tmp/work",
        "approval_policy": "supervised",
        "sandbox_policy": { "type": "read-only" },
        "model": TEST_MODEL,
        "model_provider": "openai",
        "summary": "concise"
    });

    assert!(serde_json::from_value::<TurnContextItem>(legacy).is_err());
    let intermediate = json!({
        "turn_id": "4",
        "cwd": "/tmp/work",
        "approval_policy": "headless",
        "file_system_sandbox_policy": { "kind": "unrestricted", "entries": [] },
        "network_sandbox_policy": "enabled",
        "model": TEST_MODEL,
        "model_provider": "openai",
        "summary": "concise"
    });
    assert!(serde_json::from_value::<TurnContextItem>(intermediate).is_err());

    let canonical = json!({
        "cwd": "/tmp/work",
        "approval_policy": "headless",
        "vfs_policy": { "kind": "unrestricted", "entries": [] },
        "socket_policy": "enabled",
        "model": TEST_MODEL,
        "model_provider": "openai",
        "summary": "concise"
    });
    let item: TurnContextItem = serde_json::from_value(canonical.clone())?;
    assert_eq!(item.socket_policy, SocketPolicy::Enabled);
    assert_eq!(item.vfs_policy.kind, VfsPolicyKind::Unrestricted);
    let round_trip: TurnContextItem = serde_json::from_value(serde_json::to_value(item)?)?;
    assert_eq!(round_trip.socket_policy, SocketPolicy::Enabled);

    assert_requires_canonical_policies::<TurnContextItem>(&canonical);

    Ok(())
}

#[test]
fn session_configured_requires_canonical_sandbox_policies() -> Result<()> {
    let canonical = json!({
        "session_id": ProcessId::new(),
        "model": TEST_MODEL,
        "model_provider_id": "openai",
        "approval_policy": "headless",
        "vfs_policy": { "kind": "unrestricted", "entries": [] },
        "socket_policy": "enabled",
        "cwd": "/tmp/work",
        "history_log_id": 0,
        "history_entry_count": 0
    });
    let event: SessionConfiguredEvent = serde_json::from_value(canonical.clone())?;
    let round_trip: SessionConfiguredEvent = serde_json::from_value(serde_json::to_value(event)?)?;
    assert_eq!(round_trip.socket_policy, SocketPolicy::Enabled);

    assert_requires_canonical_policies::<SessionConfiguredEvent>(&canonical);
    for old_fields in [
        json!({"sandbox_policy": {"type": "read-only"}}),
        json!({
            "file_system_sandbox_policy": {"kind": "unrestricted", "entries": []},
            "network_sandbox_policy": "enabled"
        }),
    ] {
        let mut old = canonical.clone();
        let object = old.as_object_mut().unwrap();
        object.remove("vfs_policy");
        object.remove("socket_policy");
        object.extend(old_fields.as_object().unwrap().clone());
        assert!(serde_json::from_value::<SessionConfiguredEvent>(old).is_err());
    }
    Ok(())
}

#[test]
fn compaction_requires_replacement_history() -> Result<()> {
    for payload in [
        json!({"message": "summary"}),
        json!({"message": "summary", "replacement_history": null}),
    ] {
        assert!(
            serde_json::from_value::<RolloutItem>(json!({
                "type": "compacted",
                "payload": payload
            }))
            .is_err()
        );
    }
    let item: CompactedItem = serde_json::from_value(json!({
        "message": "summary",
        "replacement_history": []
    }))?;
    assert!(item.replacement_history.is_empty());
    assert_eq!(
        serde_json::to_value(item)?["replacement_history"],
        json!([])
    );
    Ok(())
}
