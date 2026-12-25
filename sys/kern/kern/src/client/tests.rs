use super::AuthRequestTelemetryContext;
mod clamp_worker;
mod provider_binding;
use super::ClampLocalToolKind;
use super::ClampToolRouting;
use super::ModelClient;
use super::PendingUnauthorizedRetry;
use super::UnauthorizedRecoveryExecution;
use super::clamp_permission_mode;
use super::clamp_tool_routing;
use super::render_clamp_full_prompt;
use chaos_ipc::ProcessId;
use chaos_ipc::models::ContentItem;
use chaos_ipc::models::FunctionCallOutputPayload;
use chaos_ipc::models::ResponseItem;
use chaos_ipc::protocol::ApprovalPolicy;
use chaos_ipc::protocol::SessionSource;
use chaos_ipc::protocol::SubAgentSource;
use chaos_parrot::anthropic::AnthropicAuth;
use pretty_assertions::assert_eq;

fn test_model_client_for_process(
    session_source: SessionSource,
    process_id: ProcessId,
    clamp_settings: crate::config::ClampSettings,
) -> ModelClient {
    let provider = crate::model_provider_info::create_oss_provider_with_base_url(
        "https://example.com/v1",
        crate::model_provider_info::WireApi::Responses,
    );
    ModelClient::new(
        None,
        process_id,
        "gpt-oss".to_string(),
        provider,
        session_source,
        ApprovalPolicy::Interactive,
        None,
        false,
        None,
        false,
        clamp_settings,
    )
}

fn test_model_client(session_source: SessionSource) -> ModelClient {
    test_model_client_for_process(
        session_source,
        ProcessId::new(),
        crate::config::ClampSettings::default(),
    )
}

#[test]
fn model_client_can_start_clamped_before_the_first_turn() {
    let provider = crate::model_provider_info::create_oss_provider_with_base_url(
        "https://example.com/v1",
        crate::model_provider_info::WireApi::Responses,
    );
    let client = ModelClient::new(
        None,
        ProcessId::new(),
        "gpt-oss".to_string(),
        provider,
        SessionSource::Exec,
        ApprovalPolicy::Headless,
        None,
        false,
        None,
        true,
        crate::config::ClampSettings::default(),
    );

    assert!(client.is_clamped());
}

#[tokio::test]
async fn clamp_switches_backends_and_clears_stale_provider_conversations() {
    use crate::config::ClampBackend;
    use crate::config::ClampSettings;

    let home = tempfile::tempdir().expect("temporary Antigravity home");
    let client = test_model_client_for_process(
        SessionSource::Cli,
        ProcessId::new(),
        ClampSettings {
            backend: ClampBackend::Antigravity,
            antigravity: crate::config::AntigravitySettings {
                home: Some(home.path().to_path_buf()),
                ..Default::default()
            },
            ..Default::default()
        },
    );
    let shared = client.clone();
    client.set_clamped(true, ClampBackend::Antigravity).await;
    assert!(shared.is_clamped());
    assert_eq!(shared.clamp_backend(), ClampBackend::Antigravity);
    client.set_clamp_model("gemini-3.1-pro-low").await.unwrap();

    let store = &client.state.antigravity_resume;
    store
        .save(antigravity_checkpoint("conversation-1"))
        .unwrap();
    client.set_clamped(true, ClampBackend::Antigravity).await;
    let retained = store.take().unwrap().expect("same backend retains history");
    store.save(retained).unwrap();

    client.set_clamped(true, ClampBackend::ClaudeCode).await;
    assert!(shared.is_clamped());
    assert_eq!(shared.clamp_backend(), ClampBackend::ClaudeCode);
    assert!(store.take().unwrap().is_none());

    client.set_clamped(true, ClampBackend::Antigravity).await;
    store
        .save(antigravity_checkpoint("conversation-2"))
        .unwrap();
    client.set_clamped(false, ClampBackend::Antigravity).await;
    assert!(!shared.is_clamped());
    assert!(store.take().unwrap().is_none());
    client.set_clamped(true, ClampBackend::Antigravity).await;
    assert_eq!(shared.clamp_backend(), ClampBackend::Antigravity);
}

fn antigravity_checkpoint(id: &str) -> super::native_resume::Checkpoint {
    super::native_resume::Checkpoint::completed(
        super::native_resume::Backend::Antigravity,
        id,
        "gemini-3.1-pro-low",
        "system",
        "/work".into(),
        vec!["first".into()],
        "answer",
    )
    .unwrap()
}

#[test]
fn antigravity_conversation_state_resumes_across_model_clients() {
    let home = tempfile::tempdir().expect("temporary Antigravity home");
    let process_id = ProcessId::new();
    let clamp_settings = crate::config::ClampSettings {
        backend: crate::config::ClampBackend::Antigravity,
        antigravity: crate::config::AntigravitySettings {
            home: Some(home.path().to_path_buf()),
            ..Default::default()
        },
        ..Default::default()
    };
    let expected_path = home
        .path()
        .join(".chaos-conversations")
        .join(format!("{process_id}.json"));
    let initial =
        test_model_client_for_process(SessionSource::Exec, process_id, clamp_settings.clone());
    initial
        .state
        .antigravity_resume
        .save(antigravity_checkpoint("conversation-e2e"))
        .unwrap();
    assert!(expected_path.is_file());
    drop(initial);

    let resumed = test_model_client_for_process(SessionSource::Exec, process_id, clamp_settings);
    let checkpoint = resumed.state.antigravity_resume.take().unwrap().unwrap();
    assert!(
        !expected_path.exists(),
        "consume the exact process-scoped path"
    );
    let input = vec![
        "first".into(),
        "<message role=\"assistant\">\nanswer\n</message>".into(),
        "second".into(),
    ];
    assert_eq!(
        checkpoint.continuation(
            super::native_resume::Backend::Antigravity,
            "gemini-3.1-pro-low",
            "system",
            std::path::Path::new("/work"),
            &input,
        ),
        Some(("conversation-e2e".into(), "second".into()))
    );
}

fn test_anthropic_provider() -> crate::model_provider_info::ModelProviderInfo {
    crate::model_provider_info::ModelProviderInfo {
        name: "anthropic".into(),
        model_family: chaos_ipc::openai_models::ModelFamily::new("anthropic"),
        model_family_overrides: Default::default(),
        base_url: Some(chaos_services::anthropic::API_BASE.into()),
        env_key: None,
        env_key_instructions: None,
        experimental_bearer_token: None,
        wire_api: crate::model_provider_info::WireApi::Responses,
        query_params: None,
        http_headers: None,
        env_http_headers: None,
        request_max_retries: None,
        stream_max_retries: None,
        stream_idle_timeout_ms: None,
        auth: Default::default(),
        supports_websockets: false,
        native_server_side_tools: vec![],
        egress: None,
    }
}

#[test]
fn build_subagent_headers_sets_other_subagent_label() {
    let client = test_model_client(SessionSource::SubAgent(SubAgentSource::Other(
        "memory_consolidation".to_string(),
    )));
    let headers = client.build_subagent_headers();
    let value = headers
        .get("x-openai-subagent")
        .and_then(|value| value.to_str().ok());
    assert_eq!(value, Some("memory_consolidation"));
}

#[test]
fn auth_request_telemetry_context_tracks_attached_auth_and_retry_phase() {
    let auth_context = AuthRequestTelemetryContext::new(
        Some(crate::auth::AuthMode::Chatgpt),
        &crate::api_bridge::CoreAuthProvider::for_test(Some("access-token"), Some("workspace-123")),
        PendingUnauthorizedRetry::from_recovery(UnauthorizedRecoveryExecution {
            mode: "managed",
            phase: "refresh_token",
        }),
    );

    assert_eq!(auth_context.auth_mode, Some("Chatgpt"));
    assert!(auth_context.auth_header_attached);
    assert_eq!(auth_context.auth_header_name, Some("authorization"));
    assert!(auth_context.retry_after_unauthorized);
    assert_eq!(auth_context.recovery_mode, Some("managed"));
    assert_eq!(auth_context.recovery_phase, Some("refresh_token"));
}

#[test]
fn resolve_anthropic_auth_uses_bearer_token_from_provider_config() {
    let mut provider = test_anthropic_provider();
    provider.experimental_bearer_token = Some("anthropic-bearer".to_string());
    let client = ModelClient::new(
        None,
        ProcessId::new(),
        "anthropic".to_string(),
        provider,
        SessionSource::Cli,
        ApprovalPolicy::Interactive,
        None,
        false,
        None,
        false,
        crate::config::ClampSettings::default(),
    );
    let session = client.new_session();

    let auth = session
        .resolve_anthropic_auth(None)
        .expect("bearer token should resolve");

    assert_eq!(
        auth,
        AnthropicAuth::BearerToken("anthropic-bearer".to_string())
    );
}

#[test]
fn resolve_anthropic_auth_errors_when_provider_has_no_static_auth() {
    let client = ModelClient::new(
        None,
        ProcessId::new(),
        "anthropic".to_string(),
        test_anthropic_provider(),
        SessionSource::Cli,
        ApprovalPolicy::Interactive,
        None,
        false,
        None,
        false,
        crate::config::ClampSettings::default(),
    );
    let session = client.new_session();

    let err = session
        .resolve_anthropic_auth(None)
        .expect_err("missing auth should fail locally");

    std::assert_matches!(err, crate::error::ChaosErr::ProviderAuthMissing(_));
}

#[test]
fn resolve_anthropic_auth_uses_the_stored_account_key() {
    let client = ModelClient::new(
        None,
        ProcessId::new(),
        "anthropic".to_string(),
        test_anthropic_provider(),
        SessionSource::Cli,
        ApprovalPolicy::Interactive,
        None,
        false,
        None,
        false,
        crate::config::ClampSettings::default(),
    );
    let stored = crate::auth::ChaosAuth::from_api_key("sk-ant-usr-stored-key");

    let auth = client
        .new_session()
        .resolve_anthropic_auth(Some(&stored))
        .expect("a key stored with `chaos accounts` should resolve");

    assert_eq!(
        auth,
        AnthropicAuth::ApiKey("sk-ant-usr-stored-key".to_string())
    );
}

#[tokio::test]
async fn chat_completions_uses_resolved_provider_credentials() {
    for stored_key in [true, false] {
        let home = tempfile::tempdir().expect("isolated credential store");
        if stored_key {
            crate::auth::login_with_provider_api_key(
                home.path(),
                "test-target",
                "test-target-key",
                crate::auth::AuthCredentialsStoreMode::File,
            )
            .expect("store synthetic target key");
        }
        let manager = crate::AuthManager::from_auth_for_testing_with_home(
            crate::auth::ChaosAuth::from_api_key("test-parent-key"),
            home.path().to_path_buf(),
        );
        let mut provider = crate::model_provider_info::create_oss_provider_with_base_url(
            "https://example.invalid/v1",
            crate::model_provider_info::WireApi::ChatCompletions,
        );
        provider.env_key = Some(format!("CHAOS_TEST_MISSING_KEY_{}", ProcessId::new()));
        provider.auth.methods = vec![crate::ProviderAuthMethod::ApiKey];
        let client = ModelClient::new(
            Some(manager),
            ProcessId::new(),
            "test-target".to_string(),
            provider,
            SessionSource::Cli,
            ApprovalPolicy::Headless,
            None,
            false,
            None,
            false,
            crate::config::ClampSettings::default(),
        );
        let setup = client.current_client_setup().await;
        if stored_key {
            let setup = setup.expect("stored target key passes preflight");
            assert_eq!(
                client
                    .new_session()
                    .resolve_chat_completions_api_key(&setup.api_auth)
                    .expect("adapter uses the same resolved key"),
                "test-target-key"
            );
        } else {
            std::assert_matches!(
                setup.err(),
                Some(crate::error::ChaosErr::ProviderAuthMissing(_))
            );
        }
    }
}

#[test]
fn clamp_permission_mode_emits_canonical_wire_strings() {
    assert_eq!(
        clamp_permission_mode(ApprovalPolicy::Headless),
        "bypassPermissions"
    );
    assert_eq!(
        clamp_permission_mode(ApprovalPolicy::Interactive),
        "default"
    );
    assert_eq!(
        clamp_permission_mode(ApprovalPolicy::Interactive),
        "default"
    );
}

#[test]
fn clamp_tool_routing_keeps_websearch_passthrough() {
    assert_eq!(
        clamp_tool_routing("WebSearch"),
        Some(ClampToolRouting::Passthrough)
    );
    assert_eq!(
        clamp_tool_routing("WebFetch"),
        Some(ClampToolRouting::Passthrough)
    );
}

#[test]
fn clamp_tool_routing_maps_supported_local_tools() {
    assert_eq!(
        clamp_tool_routing("Bash"),
        Some(ClampToolRouting::Local {
            local_tool_name: "exec_command",
            kind: ClampLocalToolKind::Shell,
        })
    );
    assert_eq!(
        clamp_tool_routing("Read"),
        Some(ClampToolRouting::Local {
            local_tool_name: "read_file",
            kind: ClampLocalToolKind::FsRead,
        })
    );
    assert_eq!(
        clamp_tool_routing("NotebookRead"),
        Some(ClampToolRouting::Local {
            local_tool_name: "read_file",
            kind: ClampLocalToolKind::FsRead,
        })
    );
    assert_eq!(
        clamp_tool_routing("Write"),
        Some(ClampToolRouting::Local {
            local_tool_name: "apply_patch",
            kind: ClampLocalToolKind::FsWrite,
        })
    );
    assert_eq!(
        clamp_tool_routing("Grep"),
        Some(ClampToolRouting::Local {
            local_tool_name: "read_file",
            kind: ClampLocalToolKind::FsReadPathOptional,
        })
    );
}

#[test]
fn clamp_tool_routing_rejects_unregistered_tools() {
    assert_eq!(clamp_tool_routing("Task"), None);
}

#[test]
fn render_clamp_full_prompt_preserves_prior_messages_and_tool_outputs() {
    assert_eq!(
        super::tools::render_json(&serde_json::json!({"text": "first\nsecond"})),
        r#"{"text":"first\nsecond"}"#
    );
    let prompt = crate::client_common::Prompt {
        input: vec![
            ResponseItem::Message {
                id: None,
                role: "user".into(),
                content: vec![
                    ContentItem::InputText {
                        text: "look at this".into(),
                    },
                    ContentItem::InputImage {
                        image_url: "data:image/png;base64,AAAA".into(),
                    },
                ],
                end_turn: None,
                phase: None,
            },
            ResponseItem::FunctionCall {
                id: None,
                name: "shell".into(),
                namespace: None,
                arguments: "{\"command\":[\"pwd\"]}".into(),
                call_id: "call_123".into(),
                provider_metadata: None,
            },
            ResponseItem::FunctionCallOutput {
                call_id: "call_123".into(),
                output: FunctionCallOutputPayload::from_text("/workspace\n".into()),
                tool_name: None,
            },
            ResponseItem::Message {
                id: None,
                role: "assistant".into(),
                content: vec![ContentItem::OutputText {
                    text: "I checked it.".into(),
                }],
                end_turn: Some(true),
                phase: None,
            },
        ],
        ..Default::default()
    };

    let input = super::native_resume::RenderedInput::new(&prompt);
    let rendered = render_clamp_full_prompt(input.items());

    assert!(rendered.contains("look at this"));
    assert!(rendered.contains("[image: inline data omitted]"));
    assert!(rendered.contains("<function_call name=\"shell\""));
    assert!(rendered.contains("/workspace"));
    assert!(rendered.contains("I checked it."));
}

#[test]
fn native_delta_keeps_non_text_content() {
    let prompt = crate::client_common::Prompt {
        input: vec![
            ResponseItem::Message {
                id: None,
                role: "assistant".into(),
                content: vec![ContentItem::OutputText {
                    text: "Earlier answer".into(),
                }],
                end_turn: Some(true),
                phase: None,
            },
            ResponseItem::Message {
                id: None,
                role: "user".into(),
                content: vec![
                    ContentItem::InputText {
                        text: "latest prompt".into(),
                    },
                    ContentItem::InputImage {
                        image_url: "https://example.com/cat.png".into(),
                    },
                ],
                end_turn: None,
                phase: None,
            },
        ],
        ..Default::default()
    };

    let input = super::native_resume::RenderedInput::new(&prompt);
    let rendered = &input.items()[1];

    assert!(rendered.contains("latest prompt"));
    assert!(rendered.contains("[image: https://example.com/cat.png]"));
    assert!(!rendered.contains("Earlier answer"));
}

fn anthropic_session(
    provider: crate::model_provider_info::ModelProviderInfo,
) -> crate::client::ModelClientSession {
    ModelClient::new(
        None,
        ProcessId::new(),
        "anthropic".to_string(),
        provider,
        SessionSource::Cli,
        ApprovalPolicy::Interactive,
        None,
        false,
        None,
        false,
        crate::config::ClampSettings::default(),
    )
    .new_session()
}

#[test]
fn resolve_anthropic_auth_prefers_the_stored_account_over_the_environment() {
    let mut provider = test_anthropic_provider();
    // PATH is always set, so the provider's environment key resolves.
    provider.env_key = Some("PATH".to_string());
    let stored = crate::auth::ChaosAuth::from_api_key("sk-ant-usr-stored-key");

    let auth = anthropic_session(provider)
        .resolve_anthropic_auth(Some(&stored))
        .expect("stored account should resolve");

    assert_eq!(
        auth,
        AnthropicAuth::ApiKey("sk-ant-usr-stored-key".to_string())
    );
}

#[test]
fn resolve_anthropic_auth_falls_back_to_the_bearer_when_the_env_key_is_unset() {
    let mut provider = test_anthropic_provider();
    provider.env_key = Some("CHAOS_TEST_ANTHROPIC_KEY_NEVER_SET".to_string());
    provider.experimental_bearer_token = Some("anthropic-bearer".to_string());

    let auth = anthropic_session(provider)
        .resolve_anthropic_auth(None)
        .expect("the configured bearer should resolve");

    assert_eq!(
        auth,
        AnthropicAuth::BearerToken("anthropic-bearer".to_string())
    );
}
