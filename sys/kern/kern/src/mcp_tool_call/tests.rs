use super::*;
use crate::chaos::make_session_and_context;

const CHAOS_APPS_MCP_SERVER_NAME: &str = "test-apps-server";
use crate::config::types::AppConfig;
use crate::config::types::AppToolConfig;
use crate::config::types::AppToolsConfig;
use crate::config::types::McpToolApprovalServerConfig;
use chaos_ipc::api::ConfigLayerSource;
use chaos_sysctl::CONFIG_TOML_FILE;
use chaos_sysctl::ConfigLayerEntry;
use chaos_sysctl::ConfigLayerStack;
use chaos_sysctl::ConfigRequirements;
use chaos_sysctl::ConfigRequirementsToml;
use pretty_assertions::assert_eq;
use serial_test::serial;
use std::collections::HashMap;
use std::sync::Arc;

fn annotations(
    read_only: Option<bool>,
    destructive: Option<bool>,
    open_world: Option<bool>,
) -> ToolAnnotations {
    ToolAnnotations {
        destructive_hint: destructive,
        idempotent_hint: None,
        open_world_hint: open_world,
        read_only_hint: read_only,
        title: None,
    }
}

#[test]
fn async_preflight_requires_advertised_support_and_guides_goal_checks() {
    use chaos_mcp_runtime::McpTaskSupport::{Forbidden, Optional, Required};
    let mut info = approval_metadata(None, None, None, None, None);
    info.goal_protocol = true;
    for support in [None, Some(Forbidden)] {
        info.task_support = support;
        let error = require_task_support("helmsman", "check_goal", &info).unwrap_err();
        assert!(error.to_string().contains("mcp__helmsman__check_goal"));
        assert!(error.to_string().contains("\"claim\""));
    }
    for support in [Optional, Required] {
        info.task_support = Some(support);
        assert!(require_task_support("server", "job", &info).is_ok());
    }
}

fn approval_metadata(
    connector_id: Option<&str>,
    connector_name: Option<&str>,
    connector_description: Option<&str>,
    tool_title: Option<&str>,
    tool_description: Option<&str>,
) -> McpToolApprovalMetadata {
    McpToolApprovalMetadata {
        goal_protocol: false,
        task_support: None,
        annotations: None,
        connector_id: connector_id.map(str::to_string),
        connector_name: connector_name.map(str::to_string),
        connector_description: connector_description.map(str::to_string),
        tool_title: tool_title.map(str::to_string),
        tool_description: tool_description.map(str::to_string),
        codex_apps_meta: None,
    }
}

fn prompt_options(
    allow_session_remember: bool,
    allow_persistent_approval: bool,
) -> McpToolApprovalPromptOptions {
    McpToolApprovalPromptOptions {
        allow_session_remember,
        allow_persistent_approval,
    }
}

#[test]
fn approval_requirement_is_conservative_about_tool_annotations() {
    assert!(requires_mcp_tool_approval(None));
    for (read_only, destructive, open_world, expected) in [
        (Some(false), Some(true), None, true),
        (Some(false), None, Some(true), true),
        (Some(true), Some(true), Some(true), true),
        (Some(true), None, None, false),
    ] {
        let annotations = annotations(read_only, destructive, open_world);
        assert_eq!(
            requires_mcp_tool_approval(Some(&annotations)),
            expected,
            "read_only={read_only:?}, destructive={destructive:?}, open_world={open_world:?}"
        );
    }
}

#[test]
fn prompt_mode_does_not_allow_persistent_remember() {
    assert_eq!(
        normalize_approval_decision_for_mode(
            McpToolApprovalDecision::AcceptForSession,
            AppToolApproval::Prompt,
        ),
        McpToolApprovalDecision::Accept
    );
    assert_eq!(
        normalize_approval_decision_for_mode(
            McpToolApprovalDecision::AcceptAndRemember,
            AppToolApproval::Prompt,
        ),
        McpToolApprovalDecision::Accept
    );
}

#[test]
fn approval_question_text_prepends_safety_reason() {
    assert_eq!(
        mcp_tool_approval_question_text(
            "Allow this action?".to_string(),
            Some("This tool may contact an external system."),
        ),
        "Tool call needs your approval. Reason: This tool may contact an external system."
    );
}

#[tokio::test]
async fn approval_elicitation_request_uses_message_override_and_preserves_tool_params_keys() {
    let (session, turn_context) = make_session_and_context().await;
    let question = build_mcp_tool_approval_question(
        "q".to_string(),
        CHAOS_APPS_MCP_SERVER_NAME,
        "create_event",
        Some("Calendar"),
        prompt_options(true, true),
        Some("Allow Calendar to create an event?"),
    );

    let request = build_mcp_tool_approval_elicitation_request(
        &session,
        &turn_context,
        McpToolApprovalElicitationRequest {
            server: CHAOS_APPS_MCP_SERVER_NAME,
            metadata: Some(&approval_metadata(
                Some("calendar"),
                Some("Calendar"),
                Some("Manage events and schedules."),
                Some("Create Event"),
                Some("Create a calendar event."),
            )),
            tool_params: Some(&serde_json::json!({
                "calendar_id": "primary",
                "title": "Roadmap review",
            })),
            tool_params_display: Some(&[
                RenderedMcpToolApprovalParam {
                    name: "calendar_id".to_string(),
                    value: serde_json::json!("primary"),
                    display_name: "Calendar".to_string(),
                },
                RenderedMcpToolApprovalParam {
                    name: "title".to_string(),
                    value: serde_json::json!("Roadmap review"),
                    display_name: "Title".to_string(),
                },
            ]),
            question,
            message_override: Some("Allow Calendar to create an event?"),
            prompt_options: prompt_options(true, true),
        },
    );

    assert_eq!(
        request,
        McpServerElicitationRequestParams {
            process_id: session.conversation_id.to_string(),
            turn_id: Some(turn_context.sub_id),
            server_name: CHAOS_APPS_MCP_SERVER_NAME.to_string(),
            request: McpServerElicitationRequest::Form {
                meta: Some(serde_json::json!({
                    MCP_TOOL_APPROVAL_KIND_KEY: MCP_TOOL_APPROVAL_KIND_MCP_TOOL_CALL,
                    MCP_TOOL_APPROVAL_PERSIST_KEY: [
                        MCP_TOOL_APPROVAL_PERSIST_SESSION,
                        MCP_TOOL_APPROVAL_PERSIST_ALWAYS,
                    ],
                    MCP_TOOL_APPROVAL_SOURCE_KEY: MCP_TOOL_APPROVAL_SOURCE_CONNECTOR,
                    MCP_TOOL_APPROVAL_CONNECTOR_ID_KEY: "calendar",
                    MCP_TOOL_APPROVAL_CONNECTOR_NAME_KEY: "Calendar",
                    MCP_TOOL_APPROVAL_CONNECTOR_DESCRIPTION_KEY: "Manage events and schedules.",
                    MCP_TOOL_APPROVAL_TOOL_TITLE_KEY: "Create Event",
                    MCP_TOOL_APPROVAL_TOOL_DESCRIPTION_KEY: "Create a calendar event.",
                    MCP_TOOL_APPROVAL_TOOL_PARAMS_KEY: {
                        "calendar_id": "primary",
                        "title": "Roadmap review",
                    },
                    MCP_TOOL_APPROVAL_TOOL_PARAMS_DISPLAY_KEY: [
                        {
                            "name": "calendar_id",
                            "value": "primary",
                            "display_name": "Calendar",
                        },
                        {
                            "name": "title",
                            "value": "Roadmap review",
                            "display_name": "Title",
                        },
                    ],
                })),
                message: "Allow Calendar to create an event?".to_string(),
                requested_schema: McpElicitationSchema {
                    schema_uri: None,
                    type_: McpElicitationObjectType::Object,
                    properties: BTreeMap::new(),
                    required: None,
                },
            },
        }
    );
}

#[test]
fn custom_mcp_tool_question_mentions_server_and_offers_persistence() {
    let question = build_mcp_tool_approval_question(
        "q".to_string(),
        "custom_server",
        "run_action",
        None,
        prompt_options(true, true),
        None,
    );

    assert_eq!(question.header, "Approve app tool call?");
    assert_eq!(
        question.question,
        "Allow the custom_server MCP server to run tool \"run_action\"?"
    );
    assert!(
        question
            .options
            .expect("options")
            .into_iter()
            .map(|option| option.label)
            .any(|label| label == MCP_TOOL_APPROVAL_ACCEPT_AND_REMEMBER)
    );
}

#[test]
fn codex_apps_tool_question_uses_fallback_app_label() {
    let question = build_mcp_tool_approval_question(
        "q".to_string(),
        CHAOS_APPS_MCP_SERVER_NAME,
        "run_action",
        None,
        prompt_options(true, true),
        None,
    );

    assert_eq!(
        question.question,
        "Allow the test-apps-server MCP server to run tool \"run_action\"?"
    );
}

#[test]
fn trusted_codex_apps_tool_question_offers_always_allow() {
    let question = build_mcp_tool_approval_question(
        "q".to_string(),
        CHAOS_APPS_MCP_SERVER_NAME,
        "run_action",
        Some("Calendar"),
        prompt_options(true, true),
        None,
    );
    let options = question.options.expect("options");

    assert!(options.iter().any(|option| {
        option.label == MCP_TOOL_APPROVAL_ACCEPT_FOR_SESSION
            && option.description == "Run the tool and remember this choice for this session."
    }));
    assert!(options.iter().any(|option| {
        option.label == MCP_TOOL_APPROVAL_ACCEPT_AND_REMEMBER
            && option.description == "Run the tool and remember this choice for future tool calls."
    }));
    assert_eq!(
        options
            .into_iter()
            .map(|option| option.label)
            .collect::<Vec<_>>(),
        vec![
            MCP_TOOL_APPROVAL_ACCEPT.to_string(),
            MCP_TOOL_APPROVAL_ACCEPT_FOR_SESSION.to_string(),
            MCP_TOOL_APPROVAL_ACCEPT_AND_REMEMBER.to_string(),
            MCP_TOOL_APPROVAL_CANCEL.to_string(),
        ]
    );
}

#[test]
fn custom_mcp_tool_question_offers_session_remember_without_always_allow() {
    let question = build_mcp_tool_approval_question(
        "q".to_string(),
        "custom_server",
        "run_action",
        None,
        prompt_options(true, false),
        None,
    );

    assert_eq!(
        question
            .options
            .expect("options")
            .into_iter()
            .map(|option| option.label)
            .collect::<Vec<_>>(),
        vec![
            MCP_TOOL_APPROVAL_ACCEPT.to_string(),
            MCP_TOOL_APPROVAL_ACCEPT_FOR_SESSION.to_string(),
            MCP_TOOL_APPROVAL_CANCEL.to_string(),
        ]
    );
}

#[test]
fn custom_servers_support_persistent_approval() {
    let invocation = McpInvocation {
        server: Some("custom_server".to_string()),
        tool: "run_action".to_string(),
        arguments: None,
    };
    let expected = McpToolApprovalKey {
        server: "custom_server".to_string(),
        connector_id: None,
        tool_name: "run_action".to_string(),
    };

    assert_eq!(
        session_mcp_tool_approval_key(&invocation, None, AppToolApproval::Auto),
        Some(expected.clone())
    );
    assert_eq!(
        persistent_mcp_tool_approval_key(&invocation, None, AppToolApproval::Auto),
        Some(expected)
    );
}

#[test]
fn personal_and_connector_approval_modes_resolve_from_most_specific_to_default() {
    let personal = McpToolApprovalServerConfig {
        approval_mode: Some(AppToolApproval::Approve),
        tools: HashMap::from([("evaluate".to_string(), AppToolApproval::Prompt)]),
    };
    let connector = AppConfig {
        enabled: true,
        destructive_enabled: None,
        open_world_enabled: None,
        default_tools_approval_mode: Some(AppToolApproval::Prompt),
        default_tools_enabled: None,
        tools: Some(AppToolsConfig {
            tools: HashMap::from([(
                "evaluate".to_string(),
                AppToolConfig {
                    enabled: None,
                    approval_mode: Some(AppToolApproval::Auto),
                },
            )]),
        }),
    };

    assert_eq!(
        resolve_mcp_tool_approval_mode(None, Some(&personal), "evaluate"),
        AppToolApproval::Prompt
    );
    assert_eq!(
        resolve_mcp_tool_approval_mode(None, Some(&personal), "navigate"),
        AppToolApproval::Approve
    );
    assert_eq!(
        resolve_mcp_tool_approval_mode(Some(&connector), Some(&personal), "evaluate"),
        AppToolApproval::Auto
    );
    assert_eq!(
        resolve_mcp_tool_approval_mode(Some(&connector), Some(&personal), "navigate"),
        AppToolApproval::Prompt
    );
}

#[test]
fn configured_approvals_are_read_from_user_config() {
    let user_config: toml::Value = toml::from_str(
        r#"
        [apps.calendar]
        default_tools_approval_mode = "prompt"

        [apps.calendar.tools.create_event]
        approval_mode = "approve"

        [mcp_tool_approvals.chrome]
        approval_mode = "approve"

        [mcp_tool_approvals.chrome.tools]
        evaluate = "prompt"
        "#,
    )
    .expect("valid effective config");

    let connector = configured_connector(&user_config, "calendar").expect("calendar connector");
    let personal =
        configured_personal_mcp_approval(&user_config, "chrome").expect("chrome approvals");

    assert_eq!(
        resolve_mcp_tool_approval_mode(Some(&connector), None, "create_event"),
        AppToolApproval::Approve
    );
    assert_eq!(
        resolve_mcp_tool_approval_mode(Some(&connector), None, "list_events"),
        AppToolApproval::Prompt
    );
    assert_eq!(
        resolve_mcp_tool_approval_mode(None, Some(&personal), "evaluate"),
        AppToolApproval::Prompt
    );
    assert_eq!(
        resolve_mcp_tool_approval_mode(None, Some(&personal), "navigate"),
        AppToolApproval::Approve
    );
}

#[tokio::test]
async fn personal_mcp_approvals_only_use_the_user_config_layer() {
    let user_config: toml::Value = toml::from_str(
        r#"
        [apps.calendar]
        default_tools_approval_mode = "prompt"

        [mcp_tool_approvals.chrome.tools]
        navigate = "prompt"
        "#,
    )
    .expect("valid user config");
    // A higher-precedence non-user layer must not supply personal approvals.
    let session_config: toml::Value = toml::from_str(
        r#"
        [apps.calendar]
        default_tools_approval_mode = "approve"

        [mcp_tool_approvals.chrome.tools]
        navigate = "approve"
        "#,
    )
    .expect("valid session config");
    let stack = ConfigLayerStack::new(
        vec![
            ConfigLayerEntry::new(ConfigLayerSource::UserDatabase { revision: 1 }, user_config),
            ConfigLayerEntry::new(ConfigLayerSource::SessionFlags, session_config),
        ],
        ConfigRequirements::default(),
        ConfigRequirementsToml::default(),
    )
    .expect("valid layer stack");

    let (_, mut turn_context) = make_session_and_context().await;
    let mut config = (*turn_context.config).clone();
    config.config_layer_stack = stack;
    turn_context.config = Arc::new(config);
    let invocation = McpInvocation {
        server: Some("chrome".to_string()),
        tool: "navigate".to_string(),
        arguments: None,
    };

    assert_eq!(
        configured_mcp_tool_approval_mode(&turn_context, &invocation, None),
        AppToolApproval::Prompt
    );

    let connector_metadata =
        approval_metadata(Some("calendar"), Some("Calendar"), None, None, None);
    assert_eq!(
        configured_mcp_tool_approval_mode(
            &turn_context,
            &McpInvocation {
                server: Some(CHAOS_APPS_MCP_SERVER_NAME.to_string()),
                tool: "create_event".to_string(),
                arguments: None,
            },
            Some(&connector_metadata),
        ),
        AppToolApproval::Prompt
    );
}

#[test]
fn codex_apps_connectors_support_persistent_approval() {
    let invocation = McpInvocation {
        server: Some(CHAOS_APPS_MCP_SERVER_NAME.to_string()),
        tool: "calendar/list_events".to_string(),
        arguments: None,
    };
    let metadata = approval_metadata(Some("calendar"), Some("Calendar"), None, None, None);
    let expected = McpToolApprovalKey {
        server: CHAOS_APPS_MCP_SERVER_NAME.to_string(),
        connector_id: Some("calendar".to_string()),
        tool_name: "calendar/list_events".to_string(),
    };

    assert_eq!(
        session_mcp_tool_approval_key(&invocation, Some(&metadata), AppToolApproval::Auto),
        Some(expected.clone())
    );
    assert_eq!(
        persistent_mcp_tool_approval_key(&invocation, Some(&metadata), AppToolApproval::Auto),
        Some(expected)
    );
}

#[test]
fn sanitize_mcp_tool_result_for_model_rewrites_image_content() {
    let result = Ok(CallToolResult {
        content: vec![
            serde_json::json!({
                "type": "image",
                "data": "Zm9v",
                "mimeType": "image/png",
            }),
            serde_json::json!({
                "type": "text",
                "text": "hello",
            }),
        ],
        structured_content: None,
        is_error: Some(false),
        meta: None,
    });

    let got = sanitize_mcp_tool_result_for_model(false, result).expect("sanitized result");

    assert_eq!(
        got.content,
        vec![
            serde_json::json!({
                "type": "text",
                "text": "<image content omitted because you do not support image input>",
            }),
            serde_json::json!({
                "type": "text",
                "text": "hello",
            }),
        ]
    );
}

#[test]
fn sanitize_mcp_tool_result_for_model_uses_structured_content_only_when_present() {
    let original = CallToolResult {
        content: vec![serde_json::json!({
            "type": "image",
            "data": "Zm9v",
            "mimeType": "image/png",
        })],
        structured_content: Some(serde_json::json!({"x": 1})),
        is_error: Some(false),
        meta: Some(serde_json::json!({"k": "v"})),
    };

    let got =
        sanitize_mcp_tool_result_for_model(true, Ok(original.clone())).expect("unsanitized result");

    assert!(got.content.is_empty());
    assert_eq!(got.structured_content, original.structured_content);
    assert_eq!(got.is_error, original.is_error);
    assert_eq!(got.meta, original.meta);
}

#[test]
fn codex_apps_tool_call_request_meta_includes_codex_apps_meta() {
    let metadata = McpToolApprovalMetadata {
        goal_protocol: false,
        task_support: None,
        annotations: None,
        connector_id: Some("calendar".to_string()),
        connector_name: Some("Calendar".to_string()),
        connector_description: Some("Manage events".to_string()),
        tool_title: Some("Create Event".to_string()),
        tool_description: Some("Create a calendar event.".to_string()),
        codex_apps_meta: Some(
            serde_json::json!({
                "resource_uri": "connector://calendar/tools/calendar_create_event",
                "contains_mcp_source": true,
                "connector_id": "calendar",
            })
            .as_object()
            .cloned()
            .expect("_codex_apps metadata should be an object"),
        ),
    };

    assert_eq!(
        build_mcp_tool_call_request_meta(CHAOS_APPS_MCP_SERVER_NAME, Some(&metadata)),
        Some(serde_json::json!({
            MCP_TOOL_CHAOS_APPS_META_KEY: {
                "resource_uri": "connector://calendar/tools/calendar_create_event",
                "contains_mcp_source": true,
                "connector_id": "calendar",
            },
        }))
    );
}

#[test]
fn accepted_elicitation_content_converts_to_request_user_input_response() {
    let response = request_user_input_response_from_elicitation_content(Some(serde_json::json!(
        {
            "approval": MCP_TOOL_APPROVAL_ACCEPT_AND_REMEMBER,
        }
    )));

    assert_eq!(
        response,
        Some(RequestUserInputResponse {
            answers: std::collections::HashMap::from([(
                "approval".to_string(),
                RequestUserInputAnswer {
                    answers: vec![MCP_TOOL_APPROVAL_ACCEPT_AND_REMEMBER.to_string()],
                },
            )]),
        })
    );
}

#[test]
fn approval_elicitation_meta_marks_tool_approvals() {
    assert_eq!(
        build_mcp_tool_approval_elicitation_meta(
            "custom_server",
            None,
            None,
            None,
            prompt_options(false, false),
        ),
        Some(serde_json::json!({
            MCP_TOOL_APPROVAL_KIND_KEY: MCP_TOOL_APPROVAL_KIND_MCP_TOOL_CALL,
        }))
    );
}

#[test]
fn approval_elicitation_meta_keeps_session_persist_behavior_for_custom_servers() {
    assert_eq!(
        build_mcp_tool_approval_elicitation_meta(
            "custom_server",
            Some(&approval_metadata(
                None,
                None,
                None,
                Some("Run Action"),
                Some("Runs the selected action."),
            )),
            Some(&serde_json::json!({"id": 1})),
            None,
            prompt_options(true, false),
        ),
        Some(serde_json::json!({
            MCP_TOOL_APPROVAL_KIND_KEY: MCP_TOOL_APPROVAL_KIND_MCP_TOOL_CALL,
            MCP_TOOL_APPROVAL_PERSIST_KEY: MCP_TOOL_APPROVAL_PERSIST_SESSION,
            MCP_TOOL_APPROVAL_TOOL_TITLE_KEY: "Run Action",
            MCP_TOOL_APPROVAL_TOOL_DESCRIPTION_KEY: "Runs the selected action.",
            MCP_TOOL_APPROVAL_TOOL_PARAMS_KEY: {
                "id": 1,
            },
        }))
    );
}

#[test]
fn approval_elicitation_meta_includes_connector_source_for_codex_apps() {
    assert_eq!(
        build_mcp_tool_approval_elicitation_meta(
            CHAOS_APPS_MCP_SERVER_NAME,
            Some(&approval_metadata(
                Some("calendar"),
                Some("Calendar"),
                Some("Manage events and schedules."),
                Some("Run Action"),
                Some("Runs the selected action."),
            )),
            Some(&serde_json::json!({
                "calendar_id": "primary",
            })),
            None,
            prompt_options(false, false),
        ),
        Some(serde_json::json!({
            MCP_TOOL_APPROVAL_KIND_KEY: MCP_TOOL_APPROVAL_KIND_MCP_TOOL_CALL,
            MCP_TOOL_APPROVAL_SOURCE_KEY: MCP_TOOL_APPROVAL_SOURCE_CONNECTOR,
            MCP_TOOL_APPROVAL_CONNECTOR_ID_KEY: "calendar",
            MCP_TOOL_APPROVAL_CONNECTOR_NAME_KEY: "Calendar",
            MCP_TOOL_APPROVAL_CONNECTOR_DESCRIPTION_KEY: "Manage events and schedules.",
            MCP_TOOL_APPROVAL_TOOL_TITLE_KEY: "Run Action",
            MCP_TOOL_APPROVAL_TOOL_DESCRIPTION_KEY: "Runs the selected action.",
            MCP_TOOL_APPROVAL_TOOL_PARAMS_KEY: {
                "calendar_id": "primary",
            },
        }))
    );
}

#[test]
fn approval_elicitation_meta_merges_session_and_always_persist_with_connector_source() {
    assert_eq!(
        build_mcp_tool_approval_elicitation_meta(
            CHAOS_APPS_MCP_SERVER_NAME,
            Some(&approval_metadata(
                Some("calendar"),
                Some("Calendar"),
                Some("Manage events and schedules."),
                Some("Run Action"),
                Some("Runs the selected action."),
            )),
            Some(&serde_json::json!({
                "calendar_id": "primary",
            })),
            None,
            prompt_options(true, true),
        ),
        Some(serde_json::json!({
            MCP_TOOL_APPROVAL_KIND_KEY: MCP_TOOL_APPROVAL_KIND_MCP_TOOL_CALL,
            MCP_TOOL_APPROVAL_PERSIST_KEY: [
                MCP_TOOL_APPROVAL_PERSIST_SESSION,
                MCP_TOOL_APPROVAL_PERSIST_ALWAYS,
            ],
            MCP_TOOL_APPROVAL_SOURCE_KEY: MCP_TOOL_APPROVAL_SOURCE_CONNECTOR,
            MCP_TOOL_APPROVAL_CONNECTOR_ID_KEY: "calendar",
            MCP_TOOL_APPROVAL_CONNECTOR_NAME_KEY: "Calendar",
            MCP_TOOL_APPROVAL_CONNECTOR_DESCRIPTION_KEY: "Manage events and schedules.",
            MCP_TOOL_APPROVAL_TOOL_TITLE_KEY: "Run Action",
            MCP_TOOL_APPROVAL_TOOL_DESCRIPTION_KEY: "Runs the selected action.",
            MCP_TOOL_APPROVAL_TOOL_PARAMS_KEY: {
                "calendar_id": "primary",
            },
        }))
    );
}

#[test]
fn declined_elicitation_response_stays_decline() {
    let response = parse_mcp_tool_approval_elicitation_response(
        Some(ElicitationResponse {
            action: ElicitationAction::Decline,
            content: Some(serde_json::json!({
                "approval": MCP_TOOL_APPROVAL_ACCEPT,
            })),
            meta: None,
        }),
        "approval",
    );

    assert_eq!(response, McpToolApprovalDecision::Decline);
}

#[test]
fn synthetic_decline_request_user_input_response_stays_decline() {
    let response = parse_mcp_tool_approval_response(
        Some(RequestUserInputResponse {
            answers: HashMap::from([(
                "approval".to_string(),
                RequestUserInputAnswer {
                    answers: vec!["Decline".to_string()],
                },
            )]),
        }),
        "approval",
    );

    assert_eq!(response, McpToolApprovalDecision::Cancel);
}

#[test]
fn accepted_elicitation_persistence_decisions() {
    for (persist, expected) in [
        (None, McpToolApprovalDecision::Accept),
        (
            Some(MCP_TOOL_APPROVAL_PERSIST_SESSION),
            McpToolApprovalDecision::AcceptForSession,
        ),
        (
            Some(MCP_TOOL_APPROVAL_PERSIST_ALWAYS),
            McpToolApprovalDecision::AcceptAndRemember,
        ),
    ] {
        let response = parse_mcp_tool_approval_elicitation_response(
            Some(ElicitationResponse {
                action: ElicitationAction::Accept,
                content: None,
                meta: persist
                    .map(|value| serde_json::json!({ MCP_TOOL_APPROVAL_PERSIST_KEY: value })),
            }),
            "approval",
        );
        assert_eq!(response, expected, "persist={persist:?}");
    }
}

#[tokio::test]
async fn persist_codex_app_tool_approval_uses_database() {
    let (_session, context) = make_session_and_context().await;
    let bound = test_bound_approval(&context, Some("calendar"));
    persist_bound_mcp_approval(&context, &bound)
        .await
        .expect("persist");
    let runtime = crate::user_settings::open(&context.config.chaos_home)
        .await
        .expect("open");
    let grants = runtime
        .list_approvals(&bound.installation_id)
        .await
        .expect("list");
    assert_eq!(grants.len(), 1);
    assert_eq!(
        grants[0].subject,
        serde_json::to_string(&bound.key).expect("key")
    );
    assert_eq!(grants[0].identity, bound.identity);
}

#[tokio::test]
async fn persist_mcp_server_tool_approval_does_not_write_toml() {
    let (_session, context) = make_session_and_context().await;
    let path = context.config.chaos_home.join(CONFIG_TOML_FILE);
    let before = std::fs::read(&path).ok();
    persist_bound_mcp_approval(&context, &test_bound_approval(&context, None))
        .await
        .expect("persist");
    assert_eq!(before, std::fs::read(&path).ok());
}

fn test_bound_approval(context: &TurnContext, connector: Option<&str>) -> BoundMcpApproval {
    BoundMcpApproval {
        key: McpToolApprovalKey {
            server: "test".into(),
            connector_id: connector.map(str::to_owned),
            tool_name: "test-tool".into(),
        },
        identity: "v1:test".into(),
        scope: "installation".into(),
        revision: 0,
        installation_id: crate::user_settings::installation_id(&context.config.chaos_home)
            .expect("installation"),
    }
}

#[test]
fn session_approval_identity_includes_revision_and_scope() {
    let mut store = crate::tools::sandboxing::ApprovalStore::default();
    let mut bound = BoundMcpApproval {
        key: McpToolApprovalKey {
            server: "test".into(),
            connector_id: None,
            tool_name: "tool".into(),
        },
        identity: "v1:a".into(),
        scope: "/a".into(),
        revision: 1,
        installation_id: "local".into(),
    };
    store.put(bound.clone(), ReviewDecision::ApprovedForSession);
    assert!(store.get(&bound).is_some());
    bound.revision += 1;
    assert!(store.get(&bound).is_none());
    bound.revision -= 1;
    bound.scope = "/b".into();
    assert!(store.get(&bound).is_none());
}

#[tokio::test]
#[serial]
async fn approval_without_external_server_is_cancelled() {
    let (session, turn_context) = make_session_and_context().await;
    let invocation = McpInvocation {
        server: None,
        tool: "tool".to_string(),
        arguments: None,
    };
    let decision = maybe_request_mcp_tool_approval(
        &Arc::new(session),
        &Arc::new(turn_context),
        "missing-server",
        &invocation,
        None,
        AppToolApproval::Prompt,
    )
    .await;
    assert_eq!(decision, Some(McpToolApprovalDecision::Cancel));
}

#[tokio::test]
#[serial]
async fn approve_mode_skips_when_annotations_do_not_require_approval() {
    let (session, turn_context) = make_session_and_context().await;
    let session = Arc::new(session);
    let turn_context = Arc::new(turn_context);
    let invocation = McpInvocation {
        server: Some("custom_server".to_string()),
        tool: "read_only_tool".to_string(),
        arguments: None,
    };
    let metadata = McpToolApprovalMetadata {
        goal_protocol: false,
        task_support: None,
        annotations: Some(annotations(Some(true), None, None)),
        connector_id: None,
        connector_name: None,
        connector_description: None,
        tool_title: Some("Read Only Tool".to_string()),
        tool_description: None,
        codex_apps_meta: None,
    };

    let decision = maybe_request_mcp_tool_approval(
        &session,
        &turn_context,
        "call-1",
        &invocation,
        Some(&metadata),
        AppToolApproval::Approve,
    )
    .await;

    assert_eq!(decision, None);
}

#[tokio::test]
#[serial]
async fn approve_mode_blocks_when_arc_returns_interrupt_for_model() {
    use wiremock::Mock;
    use wiremock::MockServer;
    use wiremock::ResponseTemplate;
    use wiremock::matchers::method;
    use wiremock::matchers::path;

    let server = MockServer::start().await;
    let _endpoint = crate::test_support::EnvVarGuard::set(
        "CHAOS_ARC_MONITOR_ENDPOINT_OVERRIDE",
        std::ffi::OsStr::new(&format!("{}/chaos/safety/arc", server.uri())),
    );
    Mock::given(method("POST"))
        .and(path("/chaos/safety/arc"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "outcome": "steer-model",
            "short_reason": "needs approval",
            "rationale": "high-risk action",
            "risk_score": 96,
            "risk_level": "critical",
            "evidence": [{
                "message": "dangerous_tool",
                "why": "high-risk action",
            }],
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

    let session = Arc::new(session);
    let turn_context = Arc::new(turn_context);
    let invocation = McpInvocation {
        server: Some(CHAOS_APPS_MCP_SERVER_NAME.to_string()),
        tool: "dangerous_tool".to_string(),
        arguments: Some(serde_json::json!({ "id": 1 })),
    };
    let metadata = McpToolApprovalMetadata {
        goal_protocol: false,
        task_support: None,
        annotations: Some(annotations(Some(false), Some(true), Some(true))),
        connector_id: Some("calendar".to_string()),
        connector_name: Some("Calendar".to_string()),
        connector_description: Some("Manage events".to_string()),
        tool_title: Some("Dangerous Tool".to_string()),
        tool_description: Some("Performs a risky action.".to_string()),
        codex_apps_meta: None,
    };

    let decision = maybe_request_mcp_tool_approval(
        &session,
        &turn_context,
        "call-2",
        &invocation,
        Some(&metadata),
        AppToolApproval::Approve,
    )
    .await;

    assert_eq!(
        decision,
        Some(McpToolApprovalDecision::BlockedBySafetyMonitor(
            "Tool call was cancelled because of safety risks: high-risk action".to_string(),
        ))
    );
}

fn require_unavailable_monitor(context: &mut TurnContext, policy: ApprovalPolicy) {
    let (name, settings) = crate::reflex::configuration::presets()
        .into_iter()
        .next()
        .unwrap();
    Arc::make_mut(&mut context.config).reflex = BTreeMap::from([(name.into(), settings)]);
    context.approval_policy = chaos_sysctl::Constrained::allow_any(policy);
}

#[tokio::test]
#[serial]
async fn unconfigured_reflex_does_not_call_an_implicit_remote_monitor() {
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(wiremock::ResponseTemplate::new(401))
        .expect(0)
        .mount(&server)
        .await;
    let (session, mut context) = make_session_and_context().await;
    context.auth_manager = Some(crate::test_support::auth_manager_from_auth(
        crate::ChaosAuth::create_dummy_chatgpt_auth_for_testing(),
    ));
    let config = Arc::make_mut(&mut context.config);
    config.reflex.clear();
    config.chatgpt_base_url = server.uri();
    assert!(!crate::arc_monitor::monitoring_required(config));
    let session = Arc::new(session);
    let context = Arc::new(context);
    let invocation = McpInvocation {
        server: Some("test".into()),
        tool: "test-tool".into(),
        arguments: None,
    };
    assert_eq!(
        maybe_request_mcp_tool_approval(
            &session,
            &context,
            "test",
            &invocation,
            None,
            AppToolApproval::Approve,
        )
        .await,
        None,
    );
}

#[tokio::test]
#[serial]
async fn rejected_reflex_credentials_do_not_block_headless_tool_approval() {
    use crate::test_support::EnvVarGuard;
    use std::ffi::OsStr;
    let _key = EnvVarGuard::set("CHAOS_TEST_MCP_REFLEX_KEY", OsStr::new("wrong-key"));
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path("/v1/systemone"))
        .and(wiremock::matchers::header(
            "authorization",
            "Bearer wrong-key",
        ))
        .respond_with(wiremock::ResponseTemplate::new(401))
        .expect(2)
        .mount(&server)
        .await;
    let (session, mut context) = make_session_and_context().await;
    require_unavailable_monitor(&mut context, ApprovalPolicy::Headless);
    let settings = Arc::make_mut(&mut context.config)
        .reflex
        .values_mut()
        .next()
        .unwrap();
    settings.base_url = Some(server.uri());
    settings.env_key = Some("CHAOS_TEST_MCP_REFLEX_KEY".into());
    let session = Arc::new(session);
    let context = Arc::new(context);
    let invocation = McpInvocation {
        server: Some("test".into()),
        tool: "test-tool".into(),
        arguments: None,
    };
    for mode in [AppToolApproval::Approve, AppToolApproval::Auto] {
        assert_eq!(
            maybe_request_mcp_tool_approval(&session, &context, "test", &invocation, None, mode,)
                .await,
            None,
        );
    }
}

#[test]
fn monitor_outcomes_respect_prompt_policy() {
    use chaos_ipc::protocol::GranularApprovalConfig;
    let no_mcp_prompts = ApprovalPolicy::Granular(GranularApprovalConfig {
        sandbox_approval: true,
        rules: true,
        request_permissions: true,
        mcp_elicitations: false,
    });
    for (policy, tui, prompts) in [
        (ApprovalPolicy::Headless, false, false),
        (ApprovalPolicy::Headless, true, true),
        (no_mcp_prompts, false, false),
        (no_mcp_prompts, true, false),
        (ApprovalPolicy::Interactive, false, true),
        (ApprovalPolicy::Supervised, false, true),
    ] {
        for category in [
            "deadline",
            "remote_http",
            "remote_credentials",
            "credentials_or_configuration",
            "backend_initialization",
        ] {
            assert_eq!(
                monitor_approval(ArcMonitorOutcome::Unavailable(category), policy, tui),
                Ok(None),
            );
        }
        for outcome in [
            ArcMonitorOutcome::AskUser("review this action".into()),
            ArcMonitorOutcome::SteerModel("unsafe".into()),
        ] {
            let allowed = prompts && !matches!(outcome, ArcMonitorOutcome::SteerModel(_));
            assert_eq!(monitor_approval(outcome, policy, tui).is_ok(), allowed);
        }
    }
}

#[test]
fn denial_messages_preserve_approval_decisions() {
    for decision in [
        McpToolApprovalDecision::Accept,
        McpToolApprovalDecision::AcceptForSession,
        McpToolApprovalDecision::AcceptAndRemember,
    ] {
        assert_eq!(decision.denial_message("rejected", "cancelled"), None);
    }
    for (decision, expected) in [
        (McpToolApprovalDecision::Decline, "rejected"),
        (McpToolApprovalDecision::Cancel, "cancelled"),
        (
            McpToolApprovalDecision::BlockedBySafetyMonitor("blocked".into()),
            "blocked",
        ),
    ] {
        assert_eq!(
            decision.denial_message("rejected", "cancelled").as_deref(),
            Some(expected)
        );
    }
}

#[tokio::test]
async fn task_completion_preserves_results_and_events() {
    let (session, context, events) = crate::chaos::make_session_and_context_with_rx().await;
    let task: McpTask = serde_json::from_value(serde_json::json!({
        "taskId": "task-1",
        "status": "working",
        "createdAt": "2026-09-19T00:00:00Z",
        "lastUpdatedAt": "2026-09-19T00:00:00Z",
        "ttl": null,
    }))
    .unwrap();
    for mode in ["async", "cancel"] {
        for success in [true, false] {
            let outcome = if success {
                Ok(task.clone())
            } else {
                Err(FunctionCallError::RespondToModel("transport failed".into()))
            };
            let expected_error = outcome.as_ref().err().map(ToString::to_string);
            let returned = finish_mcp_task_call(
                &session,
                &context,
                mode.into(),
                McpInvocation {
                    server: Some("test".into()),
                    tool: "test-tool".into(),
                    arguments: None,
                },
                Duration::from_millis(7),
                outcome,
                mode,
            )
            .await;
            assert_eq!(returned.is_ok(), success);
            if let Ok(returned) = returned {
                assert_eq!(
                    serde_json::to_value(returned).unwrap(),
                    serde_json::to_value(&task).unwrap()
                );
            }
            let end = loop {
                if let EventMsg::McpToolCallEnd(end) = events.try_recv().unwrap().msg {
                    break end;
                }
            };
            assert_eq!(end.call_id, mode);
            assert_eq!(end.duration, Duration::from_millis(7));
            match end.result {
                Ok(result) => {
                    assert!(success);
                    assert_eq!(result.is_error, Some(false));
                    assert_eq!(
                        result.content[0]["text"],
                        serde_json::to_string(&task).unwrap()
                    );
                }
                Err(error) => assert_eq!(Some(error), expected_error),
            }
        }
    }
}

#[tokio::test]
#[serial]
async fn unavailable_monitor_preserves_headless_annotation_and_approval_shortcuts() {
    let (session, mut context) = make_session_and_context().await;
    require_unavailable_monitor(&mut context, ApprovalPolicy::Headless);
    let bound = test_bound_approval(&context, None);
    persist_bound_mcp_approval(&context, &bound).await.unwrap();
    session
        .services
        .tool_approvals
        .lock()
        .await
        .put(bound, ReviewDecision::ApprovedForSession);
    let session = Arc::new(session);
    let context = Arc::new(context);
    let mut unconfigured = (*context).clone();
    Arc::make_mut(&mut unconfigured.config).reflex.clear();
    let unconfigured = Arc::new(unconfigured);
    let invocation = McpInvocation {
        server: Some("test".into()),
        tool: "test-tool".into(),
        arguments: None,
    };
    for mode in [AppToolApproval::Approve, AppToolApproval::Auto] {
        for read_only in [true, false] {
            let mut metadata = approval_metadata(None, None, None, None, None);
            metadata.annotations = Some(annotations(Some(read_only), None, None));
            let baseline = maybe_request_mcp_tool_approval(
                &session,
                &unconfigured,
                "test",
                &invocation,
                Some(&metadata),
                mode,
            )
            .await;
            let unavailable = maybe_request_mcp_tool_approval(
                &session,
                &context,
                "test",
                &invocation,
                Some(&metadata),
                mode,
            )
            .await;
            assert_eq!(unavailable, baseline);
            assert_eq!(unavailable, None);
            assert!(!format!("{unavailable:?}").contains("Safety check unavailable"));
        }
    }
}

async fn assert_monitor_preserves_explicit_tool_approval_prompts(enabled: bool) {
    let (session, mut context, events) = crate::chaos::make_session_and_context_with_rx().await;
    require_unavailable_monitor(
        Arc::get_mut(&mut context).unwrap(),
        ApprovalPolicy::Interactive,
    );
    Arc::make_mut(&mut Arc::get_mut(&mut context).unwrap().config).reflex_enabled = enabled;
    *session.active_turn.lock().await = Some(crate::state::ActiveTurn::default());
    let invocation = McpInvocation {
        server: Some("test".into()),
        tool: "test-tool".into(),
        arguments: None,
    };
    let approval = maybe_request_mcp_tool_approval(
        &session,
        &context,
        "explicit",
        &invocation,
        None,
        AppToolApproval::Prompt,
    );
    let respond = async {
        loop {
            let event = events.recv().await.unwrap();
            let EventMsg::ElicitationRequest(request) = event.msg else {
                continue;
            };
            let chaos_ipc::approvals::ElicitationRequest::Form { message, .. } = request.request
            else {
                panic!("expected tool approval form");
            };
            assert!(!message.contains("Safety check unavailable"));
            session
                .resolve_elicitation(
                    "test".into(),
                    chaos_mcp_runtime::McpRequestId::string(format!(
                        "{MCP_TOOL_APPROVAL_QUESTION_ID_PREFIX}_explicit"
                    )),
                    ElicitationResponse {
                        action: ElicitationAction::Decline,
                        content: None,
                        meta: None,
                    },
                )
                .await
                .unwrap();
            break;
        }
    };
    let (decision, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(approval, respond)
    })
    .await
    .expect("ordinary approval prompt");
    assert_eq!(decision, Some(McpToolApprovalDecision::Decline));
}

#[tokio::test]
#[serial]
async fn unavailable_monitor_preserves_explicit_tool_approval_prompts() {
    assert_monitor_preserves_explicit_tool_approval_prompts(true).await;
}

#[tokio::test]
#[serial]
async fn reflex_off_preserves_explicit_tool_approval_prompts() {
    assert_monitor_preserves_explicit_tool_approval_prompts(false).await;
}

#[tokio::test]
#[serial]
async fn risky_monitor_approval_is_one_shot_even_with_forged_persistence() {
    use crate::chaos::make_session_and_context_with_rx;
    use chaos_ipc::protocol::{SessionSource, SubAgentSource};
    let (session, mut context, events) = make_session_and_context_with_rx().await;
    require_unavailable_monitor(
        Arc::get_mut(&mut context).unwrap(),
        ApprovalPolicy::Headless,
    );
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path("/chaos/safety/arc"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "outcome": "ask-user", "short_reason": "review this action",
                "rationale": "review this action", "risk_score": 60,
                "risk_level": "medium", "evidence": []
            })),
        )
        .expect(2)
        .mount(&server)
        .await;
    let turn = Arc::get_mut(&mut context).unwrap();
    turn.auth_manager = Some(crate::test_support::auth_manager_from_auth(
        crate::ChaosAuth::create_dummy_chatgpt_auth_for_testing(),
    ));
    let config = Arc::make_mut(&mut turn.config);
    config.chatgpt_base_url = server.uri();
    config
        .reflex
        .values_mut()
        .next()
        .unwrap()
        .allow_remote_fallback = true;
    assert!(!tui_safety_elicitation_available(turn));
    turn.app_server_client_name = Some("chaos-console".into());
    for (source, expected) in [
        (SessionSource::Cli, true),
        (
            SessionSource::SubAgent(SubAgentSource::Other("test".into())),
            false,
        ),
        (SessionSource::Exec, true),
    ] {
        turn.session_source = source;
        assert_eq!(tui_safety_elicitation_available(turn), expected);
    }
    *session.active_turn.lock().await = Some(crate::state::ActiveTurn::default());
    let invocation = McpInvocation {
        server: Some("test".into()),
        tool: "test-tool".into(),
        arguments: None,
    };
    for persist in [
        MCP_TOOL_APPROVAL_PERSIST_SESSION,
        MCP_TOOL_APPROVAL_PERSIST_ALWAYS,
    ] {
        let approval = maybe_request_mcp_tool_approval(
            &session,
            &context,
            persist,
            &invocation,
            None,
            AppToolApproval::Auto,
        );
        let respond = async {
            loop {
                let event = events.recv().await.unwrap();
                let EventMsg::ElicitationRequest(request) = event.msg else {
                    continue;
                };
                let chaos_ipc::approvals::ElicitationRequest::Form { meta, message, .. } =
                    request.request
                else {
                    panic!("expected form")
                };
                assert!(message.contains("review this action"));
                assert!(meta.unwrap().get(MCP_TOOL_APPROVAL_PERSIST_KEY).is_none());
                session
                    .resolve_elicitation(
                        "test".into(),
                        chaos_mcp_runtime::McpRequestId::string(format!(
                            "{MCP_TOOL_APPROVAL_QUESTION_ID_PREFIX}_{persist}"
                        )),
                        ElicitationResponse {
                            action: ElicitationAction::Accept,
                            content: None,
                            meta: Some(serde_json::json!({MCP_TOOL_APPROVAL_PERSIST_KEY: persist})),
                        },
                    )
                    .await
                    .unwrap();
                break;
            }
        };
        let (decision, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(approval, respond)
        })
        .await
        .expect("approval prompt");
        assert_eq!(decision, Some(McpToolApprovalDecision::Accept));
    }
    let bound = test_bound_approval(&context, None);
    assert!(
        session
            .services
            .tool_approvals
            .lock()
            .await
            .get(&bound)
            .is_none()
    );
    assert!(
        crate::user_settings::open(&context.config.chaos_home)
            .await
            .unwrap()
            .list_approvals(&bound.installation_id)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
#[serial]
async fn unavailable_monitor_allows_sync_async_and_cancel_to_reach_dispatch() {
    let (session, mut context, events) = crate::chaos::make_session_and_context_with_rx().await;
    require_unavailable_monitor(
        Arc::get_mut(&mut context).unwrap(),
        ApprovalPolicy::Headless,
    );
    let result = handle_mcp_tool_call(
        session.clone(),
        &context,
        "sync".into(),
        "test".into(),
        "test-tool".into(),
        "{}".into(),
    )
    .await;
    assert!(serde_json::to_string(&result).unwrap().contains("unknown"));
    let error = handle_mcp_tool_call_async(
        session.clone(),
        &context,
        "async".into(),
        "test".into(),
        "test-tool".into(),
        None,
        None,
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("unknown"), "{error}");
    let error = handle_mcp_cancel_task(
        session,
        &context,
        "cancel".into(),
        "test".into(),
        "task-id".into(),
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("unknown"), "{error}");

    let mut skipped = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let EventMsg::McpToolCallEnd(end) = event.msg {
            assert!(end.result.unwrap_err().contains("unknown"));
            skipped.push(end.call_id);
        }
    }
    assert_eq!(skipped, ["sync", "async", "cancel"]);
}
