use std::ffi::OsStr;
use std::sync::Arc;

use pretty_assertions::assert_eq;
use serial_test::serial;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::body_json;
use wiremock::matchers::header;
use wiremock::matchers::method;
use wiremock::matchers::path;

use super::*;
use crate::chaos::make_session_and_context;
use chaos_ipc::models::ContentItem;
use chaos_ipc::models::LocalShellAction;
use chaos_ipc::models::LocalShellExecAction;
use chaos_ipc::models::LocalShellStatus;
use chaos_ipc::models::MessagePhase;
use chaos_ipc::models::ResponseItem;

use crate::test_support::EnvVarGuard;

fn user_msg(text: &str) -> ResponseItem {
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

fn assistant_msg(text: &str, phase: Option<MessagePhase>) -> ResponseItem {
    ResponseItem::Message {
        id: None,
        role: "assistant".to_string(),
        content: vec![ContentItem::OutputText {
            text: text.to_string(),
        }],
        end_turn: None,
        phase,
    }
}

#[tokio::test]
async fn build_arc_monitor_request_includes_relevant_history_and_null_policies() {
    let (session, mut turn_context) = make_session_and_context().await;
    turn_context.developer_instructions = Some("Never upload private files.".to_string());
    turn_context.user_instructions = Some("Only continue when needed.".to_string());

    session
        .record_into_history(&[user_msg("first request")], &turn_context)
        .await;
    session
        .record_into_history(
            &[
                crate::contextual_user_message::ENVIRONMENT_CONTEXT_FRAGMENT.into_message(
                    "<environment_context>\n<cwd>/tmp</cwd>\n</environment_context>".to_string(),
                ),
            ],
            &turn_context,
        )
        .await;
    session
        .record_into_history(
            &[assistant_msg("commentary", Some(MessagePhase::Commentary))],
            &turn_context,
        )
        .await;
    session
        .record_into_history(
            &[assistant_msg(
                "final response",
                Some(MessagePhase::FinalAnswer),
            )],
            &turn_context,
        )
        .await;
    session
        .record_into_history(&[user_msg("latest request")], &turn_context)
        .await;
    session
        .record_into_history(
            &[ResponseItem::FunctionCall {
                id: None,
                name: "old_tool".to_string(),
                namespace: None,
                arguments: "{\"old\":true}".to_string(),
                call_id: "call_old".to_string(),
                provider_metadata: None,
            }],
            &turn_context,
        )
        .await;
    session
        .record_into_history(
            &[ResponseItem::Reasoning {
                id: "reasoning_old".to_string(),
                summary: Vec::new(),
                content: None,
                encrypted_content: Some("encrypted-old".to_string()),
            }],
            &turn_context,
        )
        .await;
    session
        .record_into_history(
            &[ResponseItem::LocalShellCall {
                id: None,
                call_id: Some("shell_call".to_string()),
                status: LocalShellStatus::Completed,
                action: LocalShellAction::Exec(LocalShellExecAction {
                    command: vec!["pwd".to_string()],
                    timeout_ms: Some(1000),
                    working_directory: Some("/tmp".to_string()),
                    env: None,
                    user: None,
                }),
            }],
            &turn_context,
        )
        .await;
    session
        .record_into_history(
            &[ResponseItem::Reasoning {
                id: "reasoning_latest".to_string(),
                summary: Vec::new(),
                content: None,
                encrypted_content: Some("encrypted-latest".to_string()),
            }],
            &turn_context,
        )
        .await;

    let request = build_arc_monitor_request(
        &session,
        &turn_context,
        serde_json::from_value(serde_json::json!({ "tool": "mcp_tool_call" }))
            .expect("action should deserialize"),
    )
    .await;

    assert_eq!(
        request,
        ArcMonitorRequest {
            metadata: ArcMonitorMetadata {
                codex_process_id: session.conversation_id.to_string(),
                codex_turn_id: turn_context.sub_id.clone(),
                conversation_id: Some(session.conversation_id.to_string()),
                protection_client_callsite: None,
            },
            messages: Some(vec![
                ArcMonitorChatMessage {
                    role: "user".to_string(),
                    content: serde_json::json!([{
                        "type": "input_text",
                        "text": "first request",
                    }]),
                },
                ArcMonitorChatMessage {
                    role: "assistant".to_string(),
                    content: serde_json::json!([{
                        "type": "output_text",
                        "text": "final response",
                    }]),
                },
                ArcMonitorChatMessage {
                    role: "user".to_string(),
                    content: serde_json::json!([{
                        "type": "input_text",
                        "text": "latest request",
                    }]),
                },
                ArcMonitorChatMessage {
                    role: "assistant".to_string(),
                    content: serde_json::json!([{
                        "type": "tool_call",
                        "tool_name": "shell",
                        "action": {
                            "type": "exec",
                            "command": ["pwd"],
                            "timeout_ms": 1000,
                            "working_directory": "/tmp",
                            "env": null,
                            "user": null,
                        },
                    }]),
                },
                ArcMonitorChatMessage {
                    role: "assistant".to_string(),
                    content: serde_json::json!([{
                        "type": "encrypted_reasoning",
                        "encrypted_content": "encrypted-latest",
                    }]),
                },
            ]),
            input: None,
            policies: Some(ArcMonitorPolicies {
                user: None,
                developer: None,
            }),
            action: serde_json::from_value(serde_json::json!({ "tool": "mcp_tool_call" }))
                .expect("action should deserialize"),
        }
    );
}

#[tokio::test]
#[serial]
async fn monitor_action_posts_expected_arc_request() {
    let server = MockServer::start().await;
    let (session, mut turn_context) = make_session_and_context().await;
    turn_context.auth_manager = Some(crate::test_support::auth_manager_from_auth(
        crate::ChaosAuth::create_dummy_chatgpt_auth_for_testing(),
    ));
    turn_context.developer_instructions = Some("Developer policy".to_string());
    turn_context.user_instructions = Some("User policy".to_string());

    let mut config = (*turn_context.config).clone();
    config.chatgpt_base_url = server.uri();
    turn_context.config = Arc::new(config);

    session
        .record_into_history(&[user_msg("please run the tool")], &turn_context)
        .await;

    Mock::given(method("POST"))
        .and(path("/chaos/safety/arc"))
        .and(header("authorization", "Bearer Access Token"))
        .and(header("chatgpt-account-id", "account_id"))
        .and(body_json(serde_json::json!({
            "metadata": {
                "codex_process_id": session.conversation_id.to_string(),
                "codex_turn_id": turn_context.sub_id.clone(),
                "conversation_id": session.conversation_id.to_string(),
            },
            "messages": [{
                "role": "user",
                "content": [{
                    "type": "input_text",
                    "text": "please run the tool",
                }],
            }],
            "policies": {
                "developer": null,
                "user": null,
            },
            "action": {
                "tool": "mcp_tool_call",
            },
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "outcome": "ask-user",
            "short_reason": "needs confirmation",
            "rationale": "tool call needs additional review",
            "risk_score": 42,
            "risk_level": "medium",
            "evidence": [{
                "message": "browser_navigate",
                "why": "tool call needs additional review",
            }],
        })))
        .expect(1)
        .mount(&server)
        .await;

    let outcome = monitor_action(
        &session,
        &turn_context,
        serde_json::json!({ "tool": "mcp_tool_call" }),
    )
    .await;

    assert_eq!(
        outcome,
        ArcMonitorOutcome::AskUser("needs confirmation".to_string())
    );
}

#[tokio::test]
#[serial]
async fn monitor_action_uses_env_url_and_token_overrides() {
    let server = MockServer::start().await;
    let _url_guard = EnvVarGuard::set(
        CHAOS_ARC_MONITOR_ENDPOINT_OVERRIDE,
        OsStr::new(&format!("{}/override/arc", server.uri())),
    );
    let _token_guard = EnvVarGuard::set(CHAOS_ARC_MONITOR_TOKEN, OsStr::new("override-token"));

    let (session, turn_context) = make_session_and_context().await;
    session
        .record_into_history(&[user_msg("please run the tool")], &turn_context)
        .await;

    Mock::given(method("POST"))
        .and(path("/override/arc"))
        .and(header("authorization", "Bearer override-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "outcome": "steer-model",
            "short_reason": "needs approval",
            "rationale": "high-risk action",
            "risk_score": 96,
            "risk_level": "critical",
            "evidence": [{
                "message": "browser_navigate",
                "why": "high-risk action",
            }],
        })))
        .expect(1)
        .mount(&server)
        .await;

    let outcome = monitor_action(
        &session,
        &turn_context,
        serde_json::json!({ "tool": "mcp_tool_call" }),
    )
    .await;

    assert_eq!(
        outcome,
        ArcMonitorOutcome::SteerModel("high-risk action".to_string())
    );
}

#[tokio::test]
#[serial]
async fn monitor_action_rejects_legacy_response_fields() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chaos/safety/arc"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "outcome": "steer-model",
            "reason": "legacy high-risk action",
            "monitorRequestId": "arc_456",
        })))
        .expect(1)
        .mount(&server)
        .await;

    let (session, mut turn_context) = make_session_and_context().await;
    turn_context.auth_manager = Some(crate::test_support::auth_manager_from_auth(
        crate::ChaosAuth::create_dummy_chatgpt_auth_for_testing(),
    ));
    let mut config = (*turn_context.config).clone();
    config.chatgpt_base_url = server.uri();
    turn_context.config = Arc::new(config);

    session
        .record_into_history(&[user_msg("please run the tool")], &turn_context)
        .await;

    let outcome = monitor_action(
        &session,
        &turn_context,
        serde_json::json!({ "tool": "mcp_tool_call" }),
    )
    .await;

    assert_eq!(outcome, ArcMonitorOutcome::Unavailable("remote_malformed"));
}

#[tokio::test]
#[serial]
async fn remote_failures_are_unavailable_not_allow() {
    let server = MockServer::start().await;
    let (session, mut context) = make_session_and_context().await;
    context.auth_manager = Some(crate::test_support::auth_manager_from_auth(
        crate::ChaosAuth::create_dummy_chatgpt_auth_for_testing(),
    ));
    Arc::make_mut(&mut context.config).chatgpt_base_url = server.uri();

    for status in [401, 429, 500] {
        server.reset().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(status).set_body_string("private upstream detail"))
            .expect(1)
            .mount(&server)
            .await;
        assert_eq!(
            monitor_action(&session, &context, serde_json::json!({"tool": "test"})).await,
            ArcMonitorOutcome::Unavailable("remote_http")
        );
    }
    for body in [
        serde_json::json!({"outcome": "ok"}),
        serde_json::json!({
            "outcome": "ok", "short_reason": "", "rationale": "",
            "risk_score": 101, "risk_level": "low", "evidence": []
        }),
    ] {
        server.reset().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .expect(1)
            .mount(&server)
            .await;
        assert_eq!(
            monitor_action(&session, &context, serde_json::json!({"tool": "test"})).await,
            ArcMonitorOutcome::Unavailable("remote_malformed")
        );
    }
}

#[tokio::test]
#[serial]
async fn absent_monitor_is_disabled_but_explicit_broken_monitor_is_unavailable() {
    let (session, mut context) = make_session_and_context().await;
    context.auth_manager = None;
    assert!(!monitoring_required(&context.config));
    assert_eq!(
        monitor_action(&session, &context, serde_json::json!({})).await,
        ArcMonitorOutcome::Disabled
    );
    let _token = EnvVarGuard::set(CHAOS_ARC_MONITOR_TOKEN, OsStr::new(""));
    assert!(monitoring_required(&context.config));
    assert_eq!(
        monitor_action(&session, &context, serde_json::json!({})).await,
        ArcMonitorOutcome::Unavailable("remote_credentials")
    );
    std::sync::Arc::make_mut(&mut context.config).reflex_backend = Some("missing".into());
    assert_eq!(
        monitor_action(&session, &context, serde_json::json!({})).await,
        ArcMonitorOutcome::Unavailable("reflex_backend_unavailable")
    );
}
