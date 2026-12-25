use super::*;
use crate::AuthManager;
use crate::ChaosAuth;
use crate::ProcessTable;
use crate::built_in_model_providers;
use crate::chaos::make_session_and_context;
use crate::config::DEFAULT_AGENT_MAX_DEPTH;
use crate::config::test_config;
use crate::config::types::ShellEnvironmentPolicy;
use crate::function_tool::FunctionCallError;
use crate::models_manager::manager::ModelsManager;
use crate::protocol::ApprovalPolicy;
use crate::protocol::Op;
use crate::protocol::SandboxPolicy;
use crate::protocol::SessionSource;
use crate::protocol::SocketPolicy;
use crate::protocol::SubAgentSource;
use crate::protocol::VfsPolicy;
use crate::tools::context::ToolOutput;
use crate::tools::spec::ToolsConfig;
use crate::tools::spec::ToolsConfigParams;
use crate::tools::spec::build_specs;
use crate::turn_diff_tracker::TurnDiffTracker;
use chaos_ipc::ProcessId;
use chaos_ipc::models::ContentItem;
use chaos_ipc::models::FunctionCallOutputBody;
use chaos_ipc::models::ResponseInputItem;
use chaos_ipc::models::ResponseItem;
use chaos_ipc::protocol::InitialHistory;
use chaos_ipc::protocol::RolloutItem;
use pretty_assertions::assert_eq;
use rama::futures;
use serde::Deserialize;
use serde_json::Value;
use serde_json::json;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::time::Instant;

const EMPTY_ITEMS_ERROR: &str = "Items can't be empty";
const UNKNOWN_MESSAGE_ERROR: &str = "failed to parse function arguments: unknown field `message`";
const DEPTH_LIMIT_ERROR: &str = "Agent depth limit reached. Solve the task yourself.";

// Tests that boot real sessions must retain their database directory until the
// session work is finished. The lightweight fixture drops its home on return.
async fn persistent_session_and_context() -> (tempfile::TempDir, crate::chaos::Session, TurnContext)
{
    let home = tempfile::tempdir().expect("create persistent test home");
    let (session, turn) = crate::chaos::make_session_and_context_with_home(home.path()).await;
    (home, session, turn)
}

struct ValidationCase {
    name: &'static str,
    tool_name: &'static str,
    args: Value,
}

fn invocation(
    session: Arc<crate::chaos::Session>,
    turn: Arc<TurnContext>,
    tool_name: &str,
    payload: ToolPayload,
) -> ToolInvocation {
    ToolInvocation {
        session,
        turn,
        tracker: Arc::new(Mutex::new(TurnDiffTracker::default())),
        call_id: "call-1".to_string(),
        tool_name: tool_name.to_string(),
        tool_namespace: None,
        payload,
    }
}

fn function_payload(args: serde_json::Value) -> ToolPayload {
    ToolPayload::Function {
        arguments: args.to_string(),
    }
}

fn process_table() -> ProcessTable {
    ProcessTable::with_models_provider_for_tests(
        ChaosAuth::from_api_key("dummy"),
        built_in_model_providers()["openai"].clone(),
    )
}

fn expect_text_output<T>(output: T) -> (String, Option<bool>)
where
    T: ToolOutput,
{
    let response = output.to_response_item(
        "call-1",
        &ToolPayload::Function {
            arguments: "{}".to_string(),
        },
    );
    match response {
        ResponseInputItem::FunctionCallOutput { output, .. }
        | ResponseInputItem::CustomToolCallOutput { output, .. } => {
            let content = match output.body {
                FunctionCallOutputBody::Text(text) => text,
                FunctionCallOutputBody::ContentItems(items) => {
                    chaos_ipc::models::function_call_output_content_items_to_text(&items)
                        .unwrap_or_default()
                }
            };
            (content, output.success)
        }
        other => panic!("expected function output, got {other:?}"),
    }
}

fn system_input_text(items: &[ResponseItem]) -> String {
    items
        .iter()
        .filter_map(|item| match item {
            ResponseItem::Message { role, content, .. } if role == "system" => Some(content),
            _ => None,
        })
        .flat_map(|content| content.iter())
        .filter_map(|item| match item {
            ContentItem::InputText { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn attach_process_manager(session: &mut crate::chaos::Session) -> ProcessTable {
    let manager = process_table();
    session.services.agent_control = manager.agent_control();
    manager
}

fn set_depth_limited_sub_agent_source(session: &crate::chaos::Session, turn: &mut TurnContext) {
    let max_depth = turn.config.agent_max_depth;
    turn.session_source = SessionSource::SubAgent(SubAgentSource::ProcessSpawn {
        parent_process_id: session.conversation_id,
        depth: max_depth,
        agent_nickname: None,
        agent_role: None,
    });
}

async fn invoke_validation_handler<F, S>(
    tool_name: &'static str,
    args: Value,
    setup: F,
) -> Result<(), FunctionCallError>
where
    F: FnOnce(&mut crate::chaos::Session, &mut TurnContext) -> S,
{
    let (mut session, mut turn) = make_session_and_context().await;
    let _setup_state = setup(&mut session, &mut turn);
    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        tool_name,
        function_payload(args),
    );
    match tool_name {
        "spawn_agent" => SpawnAgentHandler.handle(invocation).await.map(|_| ()),
        "send_input" => SendInputHandler.handle(invocation).await.map(|_| ()),
        "send_to_supervisor" => SupervisorHandler.handle(invocation).await.map(|_| ()),
        "resume_agent" => ResumeAgentHandler.handle(invocation).await.map(|_| ()),
        "wait_agent" => WaitAgentHandler.handle(invocation).await.map(|_| ()),
        other => panic!("unsupported validation test tool: {other}"),
    }
}

async fn assert_respond_to_model_error<F, S>(
    case_name: &str,
    tool_name: &'static str,
    args: Value,
    expected: &str,
    setup: F,
) where
    F: FnOnce(&mut crate::chaos::Session, &mut TurnContext) -> S,
{
    let Err(err) = invoke_validation_handler(tool_name, args, setup).await else {
        panic!("{case_name} should be rejected");
    };
    assert_eq!(
        err,
        FunctionCallError::RespondToModel(expected.to_string()),
        "{case_name} should return the expected validation error",
    );
}

async fn assert_respond_to_model_error_starts_with<F, S>(
    case_name: &str,
    tool_name: &'static str,
    args: Value,
    prefix: &str,
    setup: F,
) where
    F: FnOnce(&mut crate::chaos::Session, &mut TurnContext) -> S,
{
    let Err(err) = invoke_validation_handler(tool_name, args, setup).await else {
        panic!("{case_name} should be rejected");
    };
    let FunctionCallError::RespondToModel(message) = err else {
        panic!("{case_name} should return a respond-to-model error");
    };
    assert!(
        message.starts_with(prefix),
        "{case_name} should start with {prefix:?}, got {message:?}",
    );
}

#[tokio::test]
async fn handler_rejects_non_function_payloads() {
    let (session, turn) = make_session_and_context().await;
    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "spawn_agent",
        ToolPayload::Custom {
            input: "hello".to_string(),
        },
    );
    let Err(err) = SpawnAgentHandler.handle(invocation).await else {
        panic!("payload should be rejected");
    };
    assert_eq!(
        err,
        FunctionCallError::RespondToModel(
            "collab handler received unsupported payload".to_string()
        )
    );
}

#[tokio::test]
async fn collab_input_handlers_reject_empty_messages() {
    for case in [
        ValidationCase {
            name: "spawn_agent rejects blank message",
            tool_name: "spawn_agent",
            args: json!({"items": [{"type":"text","text":"   "}]}),
        },
        ValidationCase {
            name: "send_input rejects empty message",
            tool_name: "send_input",
            args: json!({"id": ProcessId::new().to_string(), "items": []}),
        },
        ValidationCase {
            name: "send_to_supervisor rejects empty message",
            tool_name: "send_to_supervisor",
            args: json!({"items": []}),
        },
    ] {
        let supervisor_tool = case.tool_name == "send_to_supervisor";
        assert_respond_to_model_error(
            case.name,
            case.tool_name,
            case.args,
            EMPTY_ITEMS_ERROR,
            move |session, turn| {
                if supervisor_tool {
                    set_depth_limited_sub_agent_source(session, turn);
                }
            },
        )
        .await;
    }
}

#[tokio::test]
async fn collab_input_handlers_reject_message_and_items_together() {
    for case in [
        ValidationCase {
            name: "spawn_agent rejects message+items",
            tool_name: "spawn_agent",
            args: json!({
                "message": "hello",
                "items": [{"type": "mention", "name": "drive", "path": "app://drive"}]
            }),
        },
        ValidationCase {
            name: "send_input rejects message+items",
            tool_name: "send_input",
            args: json!({
                "id": ProcessId::new().to_string(),
                "message": "hello",
                "items": [{"type": "mention", "name": "drive", "path": "app://drive"}]
            }),
        },
        ValidationCase {
            name: "send_to_supervisor rejects message+items",
            tool_name: "send_to_supervisor",
            args: json!({
                "message": "hello",
                "items": [{"type": "mention", "name": "drive", "path": "app://drive"}]
            }),
        },
    ] {
        let supervisor_tool = case.tool_name == "send_to_supervisor";
        assert_respond_to_model_error_starts_with(
            case.name,
            case.tool_name,
            case.args,
            UNKNOWN_MESSAGE_ERROR,
            move |session, turn| {
                if supervisor_tool {
                    set_depth_limited_sub_agent_source(session, turn);
                }
            },
        )
        .await;
    }
}

#[tokio::test]
async fn spawn_agent_uses_scout_role_and_preserves_approval_policy() {
    #[derive(Debug, Deserialize)]
    struct SpawnAgentResult {
        agent_id: String,
        nickname: Option<String>,
    }

    let (_home, mut session, mut turn) = persistent_session_and_context().await;
    let manager = process_table();
    session.services.agent_control = manager.agent_control();
    let mut config = (*turn.config).clone();
    let provider = built_in_model_providers()["openai"].clone();
    config.model_provider_id = "openai".to_string();
    config.model_provider = provider.clone();
    config
        .permissions
        .approval_policy
        .set(ApprovalPolicy::Interactive)
        .expect("approval policy should be set");
    turn.approval_policy
        .set(ApprovalPolicy::Interactive)
        .expect("approval policy should be set");
    turn.provider = provider;
    turn.config = Arc::new(config);

    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "spawn_agent",
        function_payload(json!({
            "items": [{"type":"text","text":"inspect this repo"}],
            "agent_type": "scout"
        })),
    );
    let output = SpawnAgentHandler
        .handle(invocation)
        .await
        .expect("spawn_agent should succeed");
    let (content, _) = expect_text_output(output);
    let result: SpawnAgentResult =
        serde_json::from_str(&content).expect("spawn_agent result should be json");
    let agent_id = agent_id(&result.agent_id).expect("agent_id should be valid");
    assert!(
        result
            .nickname
            .as_deref()
            .is_some_and(|nickname| !nickname.is_empty())
    );
    let snapshot = manager
        .get_process(agent_id)
        .await
        .expect("spawned agent thread should exist")
        .config_snapshot()
        .await;
    assert_eq!(snapshot.approval_policy, ApprovalPolicy::Interactive);
    assert_eq!(snapshot.model_provider_id, "openai");
}

#[tokio::test]
async fn spawn_agent_errors_when_manager_dropped() {
    let (session, turn) = make_session_and_context().await;
    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "spawn_agent",
        function_payload(json!({"items": [{"type":"text","text":"hello"}]})),
    );
    let Err(err) = SpawnAgentHandler.handle(invocation).await else {
        panic!("spawn should fail without a manager");
    };
    assert_eq!(
        err,
        FunctionCallError::RespondToModel("collab manager unavailable".to_string())
    );
}

#[tokio::test]
async fn spawn_agent_reapplies_runtime_sandbox_after_role_config() {
    fn pick_allowed_sandbox_policy(
        constraint: &crate::config::Constrained<SandboxPolicy>,
        base: SandboxPolicy,
    ) -> SandboxPolicy {
        let candidates = [
            SandboxPolicy::RootAccess,
            SandboxPolicy::new_workspace_write_policy(),
            SandboxPolicy::new_read_only_policy(),
        ];
        candidates
            .into_iter()
            .find(|candidate| *candidate != base && constraint.can_set(candidate).is_ok())
            .unwrap_or(base)
    }

    let (session, mut turn) = make_session_and_context().await;
    let expected_sandbox = pick_allowed_sandbox_policy(
        &turn.config.permissions.sandbox_policy,
        turn.config.permissions.sandbox_policy.get().clone(),
    );
    let expected_vfs_policy = VfsPolicy::from_sandbox_policy(&expected_sandbox, &turn.cwd);
    let expected_socket_policy = SocketPolicy::from(&expected_sandbox);
    turn.approval_policy
        .set(ApprovalPolicy::Interactive)
        .expect("approval policy should be set");
    turn.vfs_policy = expected_vfs_policy.clone();
    turn.socket_policy = expected_socket_policy;
    assert_ne!(
        expected_sandbox,
        turn.config.permissions.sandbox_policy.get().clone(),
        "test requires a runtime sandbox override that differs from base config"
    );

    // Exercise the handler's actual configuration pipeline, not a child session
    // (and its shell, journal, model requests, and runtime teardown).
    let args = serde_json::from_value(json!({"items":[{"type":"text","text":"work"}]}))
        .expect("spawn arguments");
    let config = spawn::prepare_config(&session, &turn, Some("scout"), 1, &args)
        .await
        .expect("prepare child config");
    assert_eq!(config.permissions.sandbox_policy.get(), &expected_sandbox);
    assert_eq!(config.permissions.vfs_policy, expected_vfs_policy);
    assert_eq!(config.permissions.socket_policy, expected_socket_policy);
    assert_eq!(
        config.permissions.approval_policy.get(),
        &ApprovalPolicy::Interactive
    );
}

#[tokio::test]
async fn collab_spawn_and_resume_reject_when_depth_limit_is_exceeded() {
    for (case_name, tool_name) in [
        ("spawn_agent depth limit", "spawn_agent"),
        ("resume_agent depth limit", "resume_agent"),
    ] {
        let args = match tool_name {
            "spawn_agent" => json!({"items": [{"type":"text","text":"hello"}]}),
            "resume_agent" => json!({"id": ProcessId::new().to_string()}),
            other => panic!("unexpected tool in depth-limit test: {other}"),
        };
        assert_respond_to_model_error(
            case_name,
            tool_name,
            args,
            DEPTH_LIMIT_ERROR,
            |session, turn| {
                let manager = attach_process_manager(session);
                set_depth_limited_sub_agent_source(session, turn);
                manager
            },
        )
        .await;
    }
}

#[tokio::test]
async fn spawn_agent_allows_depth_up_to_configured_max_depth() {
    #[derive(Debug, Deserialize)]
    struct SpawnAgentResult {
        agent_id: String,
        nickname: Option<String>,
    }

    let (_home, mut session, mut turn) = persistent_session_and_context().await;
    let manager = process_table();
    session.services.agent_control = manager.agent_control();

    let mut config = (*turn.config).clone();
    config.agent_max_depth = DEFAULT_AGENT_MAX_DEPTH + 1;
    turn.config = Arc::new(config);
    turn.session_source = SessionSource::SubAgent(SubAgentSource::ProcessSpawn {
        parent_process_id: session.conversation_id,
        depth: DEFAULT_AGENT_MAX_DEPTH,
        agent_nickname: None,
        agent_role: None,
    });

    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "spawn_agent",
        function_payload(json!({"items": [{"type":"text","text":"hello"}]})),
    );
    let output = SpawnAgentHandler
        .handle(invocation)
        .await
        .expect("spawn should succeed within configured depth");
    let (content, success) = expect_text_output(output);
    let result: SpawnAgentResult =
        serde_json::from_str(&content).expect("spawn_agent result should be json");
    assert!(!result.agent_id.is_empty());
    assert!(
        result
            .nickname
            .as_deref()
            .is_some_and(|nickname| !nickname.is_empty())
    );
    assert_eq!(success, Some(true));
}

#[tokio::test]
async fn collab_handlers_reject_invalid_ids() {
    for case in [
        ValidationCase {
            name: "send_input invalid id",
            tool_name: "send_input",
            args: json!({"id": "not-a-uuid", "items": [{"type":"text","text":"hi"}]}),
        },
        ValidationCase {
            name: "resume_agent invalid id",
            tool_name: "resume_agent",
            args: json!({"id": "not-a-uuid"}),
        },
        ValidationCase {
            name: "wait_agent invalid id",
            tool_name: "wait_agent",
            args: json!({"ids": ["invalid"]}),
        },
    ] {
        let invalid_id = match case.tool_name {
            "wait_agent" => "invalid",
            _ => "not-a-uuid",
        };
        assert_respond_to_model_error_starts_with(
            case.name,
            case.tool_name,
            case.args,
            &format!("invalid agent id {invalid_id}:"),
            |_, _| (),
        )
        .await;
    }
}

#[tokio::test]
async fn collab_agent_lookup_handlers_report_missing_agents() {
    for tool_name in ["send_input", "resume_agent"] {
        let agent_id = ProcessId::new();
        let args = match tool_name {
            "send_input" => {
                json!({"id": agent_id.to_string(), "items": [{"type":"text","text":"hi"}]})
            }
            "resume_agent" => json!({"id": agent_id.to_string()}),
            other => panic!("unexpected tool in missing-agent test: {other}"),
        };
        assert_respond_to_model_error(
            tool_name,
            tool_name,
            args,
            &format!("agent with id {agent_id} not found"),
            |session, _| attach_process_manager(session),
        )
        .await;
    }
}

#[tokio::test]
async fn send_input_interrupts_before_prompt() {
    let (_home, mut session, turn) = persistent_session_and_context().await;
    let manager = process_table();
    session.services.agent_control = manager.agent_control();
    let config = turn.config.as_ref().clone();
    let thread = manager.start_process(config).await.expect("start thread");
    let agent_id = thread.process_id;
    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "send_input",
        function_payload(json!({
            "id": agent_id.to_string(),
            "items": [{"type":"text","text":"hi"}],
            "interrupt": true
        })),
    );
    SendInputHandler
        .handle(invocation)
        .await
        .expect("send_input should succeed");

    let ops = manager.captured_ops();
    let ops_for_agent: Vec<&Op> = ops
        .iter()
        .filter_map(|(id, op)| (*id == agent_id).then_some(op))
        .collect();
    assert_eq!(ops_for_agent.len(), 2);
    std::assert_matches!(ops_for_agent[0], Op::Interrupt);
    std::assert_matches!(ops_for_agent[1], Op::UserTurn { .. });

    let _ = thread
        .process
        .submit(Op::Shutdown {})
        .await
        .expect("shutdown should submit");
}

#[test]
fn parse_collab_input_rejects_local_audio() {
    let err = parse_collab_input(vec![
        UserInput::Text {
            text: "listen to this".to_string(),
            text_elements: Vec::new(),
        },
        UserInput::LocalAudio {
            path: PathBuf::from("/tmp/secret.wav"),
        },
    ])
    .expect_err("agent tools must not authorize local audio attachments");
    assert!(
        matches!(err, FunctionCallError::RespondToModel(ref msg) if msg.contains("Local audio attachments")),
        "unexpected error: {err:?}"
    );
}

#[tokio::test]
async fn send_input_accepts_structured_items() {
    let (_home, mut session, turn) = persistent_session_and_context().await;
    let manager = process_table();
    session.services.agent_control = manager.agent_control();
    let config = turn.config.as_ref().clone();
    let thread = manager.start_process(config).await.expect("start thread");
    let agent_id = thread.process_id;
    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "send_input",
        function_payload(json!({
            "id": agent_id.to_string(),
            "items": [
                {"type": "mention", "name": "drive", "path": "app://google_drive"},
                {"type": "text", "text": "read the folder"}
            ]
        })),
    );
    SendInputHandler
        .handle(invocation)
        .await
        .expect("send_input should succeed");

    let expected = thread
        .process
        .user_turn(
            vec![
                UserInput::Mention {
                    name: "drive".to_string(),
                    path: "app://google_drive".to_string(),
                },
                UserInput::Text {
                    text: "read the folder".to_string(),
                    text_elements: Vec::new(),
                },
            ],
            None,
        )
        .await;
    let captured = manager
        .captured_ops()
        .into_iter()
        .find(|(id, op)| *id == agent_id && *op == expected);
    assert_eq!(captured, Some((agent_id, expected)));

    let _ = thread
        .process
        .submit(Op::Shutdown {})
        .await
        .expect("shutdown should submit");
}

#[tokio::test]
async fn spawned_subagent_alone_can_message_its_supervisor() {
    let config = test_config();
    let model_info = ModelsManager::construct_model_info_offline_for_tests("gpt-5-codex", &config);
    let available_models = Vec::new();
    let tool_names = |session_source, collab_enabled| {
        let tools_config = ToolsConfig::new(&ToolsConfigParams {
            model_info: &model_info,
            available_models: &available_models,
            approval_policy: ApprovalPolicy::Interactive,
            minion_jobs_allowed: false,
            web_search_mode: None,
            session_source,
            collab_enabled,
        });
        build_specs(&tools_config, None, None, &[])
            .build()
            .0
            .into_iter()
            .map(|tool| tool.spec.name().to_string())
            .collect::<Vec<_>>()
    };

    let child_source = process_spawn_source(ProcessId::new(), 1, None);
    let internal_role = crate::minions::internal_agent_role("attested-review", "test");
    let internal_source = process_spawn_source(ProcessId::new(), 1, Some(internal_role.as_str()));
    for (source, collab_enabled, expected) in [
        (SessionSource::Cli, true, false),
        (child_source.clone(), false, true),
        (internal_source.clone(), false, false),
        (
            SessionSource::SubAgent(SubAgentSource::Other("minion_job:test".to_string())),
            true,
            false,
        ),
    ] {
        assert_eq!(
            tool_names(source, collab_enabled)
                .iter()
                .any(|name| name == "send_to_supervisor"),
            expected
        );
    }
    let child_tools = tool_names(child_source.clone(), false);
    for unavailable in ["send_input", "spawn_agent"] {
        assert!(!child_tools.iter().any(|name| name == unavailable));
    }

    let (_home, mut session, mut turn) = persistent_session_and_context().await;
    let manager = process_table();
    session.services.agent_control = manager.agent_control();
    let parent_thread = manager
        .start_process(turn.config.as_ref().clone())
        .await
        .expect("start supervisor");
    let supervisor_id = parent_thread.process_id;
    parent_thread
        .process
        .chaos
        .session
        .suspend_completion_wakes(chaos_ipc::background_tasks::WakePolicy::Interrupted)
        .await;
    turn.session_source = SessionSource::SubAgent(SubAgentSource::ProcessSpawn {
        parent_process_id: supervisor_id,
        depth: 1,
        agent_nickname: None,
        agent_role: None,
    });
    let session = Arc::new(session);
    let child_turn = Arc::new(turn);
    let child_system = system_input_text(&session.build_initial_context(&child_turn).await);
    for expected in [
        "<supervision>",
        "materialized subagent",
        "`send_to_supervisor`",
        "materialize minions",
    ] {
        assert!(child_system.contains(expected));
    }

    let mut internal_turn = (*child_turn).clone();
    internal_turn.session_source = internal_source;
    assert!(
        !system_input_text(&session.build_initial_context(&internal_turn).await)
            .contains("<supervision>")
    );

    let output = SupervisorHandler
        .handle(invocation(
            Arc::clone(&session),
            Arc::clone(&child_turn),
            "send_to_supervisor",
            function_payload(json!({"items": [{"type":"text","text":"status update"}]})),
        ))
        .await
        .expect("child should message supervisor");
    let (_, success) = expect_text_output(output);
    assert_eq!(success, Some(true));
    assert!(
        !manager
            .captured_ops()
            .iter()
            .any(|(id, op)| *id == supervisor_id && matches!(op, Op::UserTurn { .. }))
    );
    let registry = &parent_thread
        .process
        .chaos
        .session
        .services
        .internal_task_store;
    assert_eq!(
        registry.subscribe().borrow().wake_policy,
        chaos_ipc::background_tasks::WakePolicy::Interrupted
    );
    let message = registry
        .find_source(&chaos_ipc::background_tasks::TaskSource::AgentMessage {
            process_id: session.conversation_id,
        })
        .await
        .expect("retained contextual message");
    assert!(
        message
            .result
            .unwrap()
            .to_string()
            .contains("status update")
    );

    let mut root_turn = (*child_turn).clone();
    root_turn.session_source = SessionSource::Cli;
    assert!(
        !system_input_text(&session.build_initial_context(&root_turn).await)
            .contains("<supervision>")
    );

    parent_thread
        .process
        .submit(Op::Shutdown {})
        .await
        .expect("shutdown supervisor");
}

#[tokio::test]
async fn resume_agent_noops_for_active_agent() {
    let (_home, mut session, turn) = persistent_session_and_context().await;
    let manager = process_table();
    session.services.agent_control = manager.agent_control();
    let config = turn.config.as_ref().clone();
    let thread = manager.start_process(config).await.expect("start thread");
    let agent_id = thread.process_id;
    let status_before = manager.agent_control().get_status(agent_id).await;
    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "resume_agent",
        function_payload(json!({"id": agent_id.to_string()})),
    );

    let output = ResumeAgentHandler
        .handle(invocation)
        .await
        .expect("resume_agent should succeed");
    let (content, success) = expect_text_output(output);
    let result: resume_agent::ResumeAgentResult =
        serde_json::from_str(&content).expect("resume_agent result should be json");
    assert_eq!(result.status, status_before);
    assert_eq!(success, Some(true));

    let process_ids = manager.list_process_ids().await;
    assert_eq!(process_ids, vec![agent_id]);

    let _ = thread
        .process
        .submit(Op::Shutdown {})
        .await
        .expect("shutdown should submit");
}

#[tokio::test]
async fn resume_agent_restores_closed_agent_and_accepts_send_input() {
    let (_home, mut session, turn) = persistent_session_and_context().await;
    let manager = process_table();
    session.services.agent_control = manager.agent_control();
    let config = turn.config.as_ref().clone();
    let thread = manager
        .resume_process_with_history(
            config,
            InitialHistory::Forked(vec![RolloutItem::ResponseItem(ResponseItem::Message {
                id: None,
                role: "user".to_string(),
                content: vec![ContentItem::InputText {
                    text: "materialized".to_string(),
                }],
                end_turn: None,
                phase: None,
            })]),
            AuthManager::from_auth_for_testing(ChaosAuth::from_api_key("dummy")),
            false,
            None,
        )
        .await
        .expect("start thread");
    let agent_id = thread.process_id;
    let _ = manager
        .agent_control()
        .shutdown_agent(agent_id)
        .await
        .expect("shutdown agent");
    assert_eq!(
        manager.agent_control().get_status(agent_id).await,
        AgentStatus::NotFound
    );
    let session = Arc::new(session);
    let turn = Arc::new(turn);

    let resume_invocation = invocation(
        session.clone(),
        turn.clone(),
        "resume_agent",
        function_payload(json!({"id": agent_id.to_string()})),
    );
    let output = ResumeAgentHandler
        .handle(resume_invocation)
        .await
        .expect("resume_agent should succeed");
    let (content, success) = expect_text_output(output);
    let result: resume_agent::ResumeAgentResult =
        serde_json::from_str(&content).expect("resume_agent result should be json");
    assert_ne!(result.status, AgentStatus::NotFound);
    assert_eq!(success, Some(true));

    let send_invocation = invocation(
        session,
        turn,
        "send_input",
        function_payload(
            json!({"id": agent_id.to_string(), "items": [{"type":"text","text":"hello"}]}),
        ),
    );
    let output = SendInputHandler
        .handle(send_invocation)
        .await
        .expect("send_input should succeed after resume");
    let (content, success) = expect_text_output(output);
    let result: serde_json::Value =
        serde_json::from_str(&content).expect("send_input result should be json");
    let submission_id = result
        .get("submission_id")
        .and_then(|value| value.as_str())
        .unwrap_or_default();
    assert!(!submission_id.is_empty());
    assert_eq!(success, Some(true));

    let _ = manager
        .agent_control()
        .shutdown_agent(agent_id)
        .await
        .expect("shutdown resumed agent");
}

#[tokio::test]
async fn wait_agent_rejects_non_positive_timeout() {
    let (session, turn) = make_session_and_context().await;
    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "wait_agent",
        function_payload(json!({
            "ids": [ProcessId::new().to_string()],
            "timeout_ms": 0
        })),
    );
    let Err(err) = WaitAgentHandler.handle(invocation).await else {
        panic!("non-positive timeout should be rejected");
    };
    assert_eq!(
        err,
        FunctionCallError::RespondToModel("timeout_ms must be greater than zero".to_string())
    );
}

#[tokio::test]
async fn wait_agent_rejects_empty_ids() {
    let (session, turn) = make_session_and_context().await;
    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "wait_agent",
        function_payload(json!({"ids": []})),
    );
    let Err(err) = WaitAgentHandler.handle(invocation).await else {
        panic!("empty ids should be rejected");
    };
    assert_eq!(
        err,
        FunctionCallError::RespondToModel("ids must be non-empty".to_string())
    );
}

#[tokio::test]
async fn wait_agent_returns_not_found_for_missing_agents() {
    let (mut session, turn) = make_session_and_context().await;
    let manager = process_table();
    session.services.agent_control = manager.agent_control();
    let id_a = ProcessId::new();
    let id_b = ProcessId::new();
    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "wait_agent",
        function_payload(json!({
            "ids": [id_a.to_string(), id_b.to_string()],
            "timeout_ms": 1000
        })),
    );
    let output = WaitAgentHandler
        .handle(invocation)
        .await
        .expect("wait_agent should succeed");
    let (content, success) = expect_text_output(output);
    let result: wait::WaitAgentResult =
        serde_json::from_str(&content).expect("wait_agent result should be json");
    assert_eq!(
        result,
        wait::WaitAgentResult {
            status: HashMap::from([(id_a, AgentStatus::NotFound), (id_b, AgentStatus::NotFound),]),
            timed_out: false
        }
    );
    assert_eq!(success, None);
}

#[tokio::test]
async fn wait_agent_times_out_when_status_is_not_final() {
    let (mut session, turn) = make_session_and_context().await;
    let manager = process_table();
    session.services.agent_control = manager.agent_control();
    let (agent_id, _status_tx) = manager
        .insert_status_only_process_for_tests(AgentStatus::Running)
        .await;
    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "wait_agent",
        function_payload(json!({
            "ids": [agent_id.to_string()],
            "timeout_ms": MIN_WAIT_TIMEOUT_MS
        })),
    );
    tokio::time::pause();
    let wait = WaitAgentHandler.handle(invocation);
    tokio::pin!(wait);
    // Poll the handler into its status wait before advancing the clock.
    assert!(futures::poll!(&mut wait).is_pending());
    tokio::time::advance(Duration::from_millis(MIN_WAIT_TIMEOUT_MS as u64)).await;

    let output = wait.await.expect("wait_agent should succeed");
    let (content, success) = expect_text_output(output);
    let result: wait::WaitAgentResult =
        serde_json::from_str(&content).expect("wait_agent result should be json");
    assert_eq!(
        result,
        wait::WaitAgentResult {
            status: HashMap::new(),
            timed_out: true
        }
    );
    assert_eq!(success, None);
}

#[tokio::test]
async fn wait_agent_clamps_short_timeouts_to_minimum() {
    let (mut session, turn) = make_session_and_context().await;
    let manager = process_table();
    session.services.agent_control = manager.agent_control();
    let (agent_id, _status_tx) = manager
        .insert_status_only_process_for_tests(AgentStatus::Running)
        .await;
    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "wait_agent",
        function_payload(json!({
            "ids": [agent_id.to_string()],
            "timeout_ms": 10
        })),
    );

    tokio::time::pause();
    let started = Instant::now();
    let wait = WaitAgentHandler.handle(invocation);
    tokio::pin!(wait);
    assert!(futures::poll!(&mut wait).is_pending());
    tokio::time::advance(Duration::from_millis(MIN_WAIT_TIMEOUT_MS as u64 - 1)).await;
    assert!(
        futures::poll!(&mut wait).is_pending(),
        "wait_agent should not return before the minimum timeout clamp"
    );
    tokio::time::advance(Duration::from_millis(1)).await;

    let output = wait.await.expect("wait_agent should succeed");
    // Tokio rounds timer deadlines up to millisecond boundaries.
    assert!(
        started.elapsed() <= Duration::from_millis(MIN_WAIT_TIMEOUT_MS as u64 + 1),
        "wait_agent should time out at the minimum timeout clamp"
    );
    assert_eq!(
        output,
        wait::WaitAgentResult {
            status: HashMap::new(),
            timed_out: true,
        }
    );
}

#[tokio::test]
async fn wait_agent_returns_final_status_without_timeout() {
    let (mut session, turn) = make_session_and_context().await;
    let manager = process_table();
    session.services.agent_control = manager.agent_control();
    let (agent_id, _status_tx) = manager
        .insert_status_only_process_for_tests(AgentStatus::Shutdown)
        .await;

    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "wait_agent",
        function_payload(json!({
            "ids": [agent_id.to_string()],
            "timeout_ms": 1000
        })),
    );
    tokio::time::pause();
    let started = Instant::now();
    let output = WaitAgentHandler
        .handle(invocation)
        .await
        .expect("wait_agent should succeed");
    assert_eq!(started.elapsed(), Duration::ZERO);
    let (content, success) = expect_text_output(output);
    let result: wait::WaitAgentResult =
        serde_json::from_str(&content).expect("wait_agent result should be json");
    assert_eq!(
        result,
        wait::WaitAgentResult {
            status: HashMap::from([(agent_id, AgentStatus::Shutdown)]),
            timed_out: false
        }
    );
    assert_eq!(success, None);
}

#[tokio::test]
async fn wait_agent_returns_when_status_becomes_final() {
    let (mut session, turn) = make_session_and_context().await;
    let manager = process_table();
    session.services.agent_control = manager.agent_control();
    let (agent_id, status_tx) = manager
        .insert_status_only_process_for_tests(AgentStatus::PendingInit)
        .await;
    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "wait_agent",
        function_payload(json!({
            "ids": [agent_id.to_string()],
            "timeout_ms": MIN_WAIT_TIMEOUT_MS
        })),
    );

    tokio::time::pause();
    let started = Instant::now();
    let wait = WaitAgentHandler.handle(invocation);
    tokio::pin!(wait);
    assert!(futures::poll!(&mut wait).is_pending());

    status_tx.send_replace(AgentStatus::Running);
    assert!(futures::poll!(&mut wait).is_pending());

    let final_status = AgentStatus::Completed(Some("done".to_string()));
    status_tx.send_replace(final_status.clone());
    let output = wait.await.expect("wait_agent should succeed");
    assert_eq!(
        output,
        wait::WaitAgentResult {
            status: HashMap::from([(agent_id, final_status)]),
            timed_out: false,
        }
    );
    assert_eq!(started.elapsed(), Duration::ZERO);
}

#[tokio::test]
async fn close_agent_submits_shutdown_and_returns_status() {
    let (_home, mut session, turn) = persistent_session_and_context().await;
    let manager = process_table();
    session.services.agent_control = manager.agent_control();
    let config = turn.config.as_ref().clone();
    let thread = manager.start_process(config).await.expect("start thread");
    let agent_id = thread.process_id;
    let status_before = manager.agent_control().get_status(agent_id).await;

    let invocation = invocation(
        Arc::new(session),
        Arc::new(turn),
        "close_agent",
        function_payload(json!({"id": agent_id.to_string()})),
    );
    let output = CloseAgentHandler
        .handle(invocation)
        .await
        .expect("close_agent should succeed");
    let (content, success) = expect_text_output(output);
    let result: close_agent::CloseAgentResult =
        serde_json::from_str(&content).expect("close_agent result should be json");
    assert_eq!(result.status, status_before);
    assert_eq!(success, Some(true));

    let ops = manager.captured_ops();
    let submitted_shutdown = ops
        .iter()
        .any(|(id, op)| *id == agent_id && matches!(op, Op::Shutdown));
    assert_eq!(submitted_shutdown, true);

    let status_after = manager.agent_control().get_status(agent_id).await;
    assert_eq!(status_after, AgentStatus::NotFound);
}

#[tokio::test]
async fn build_agent_spawn_config_uses_turn_context_values() {
    fn pick_allowed_sandbox_policy(
        constraint: &crate::config::Constrained<SandboxPolicy>,
        base: SandboxPolicy,
    ) -> SandboxPolicy {
        let candidates = [
            SandboxPolicy::new_read_only_policy(),
            SandboxPolicy::new_workspace_write_policy(),
            SandboxPolicy::RootAccess,
        ];
        candidates
            .into_iter()
            .find(|candidate| *candidate != base && constraint.can_set(candidate).is_ok())
            .unwrap_or(base)
    }

    let (_session, mut turn) = make_session_and_context().await;
    let base_instructions = BaseInstructions {
        text: "base".to_string(),
    };
    Arc::make_mut(&mut turn.config).minion_instructions = Some("child-defaults".to_string());
    turn.developer_instructions = Some("dev".to_string());
    turn.compact_prompt = Some("compact".to_string());
    turn.shell_environment_policy = ShellEnvironmentPolicy {
        use_profile: true,
        ..ShellEnvironmentPolicy::default()
    };
    let temp_dir = tempfile::tempdir().expect("temp dir");
    turn.cwd = temp_dir.path().to_path_buf();
    turn.alcatraz_exe = PathBuf::from("/bin/echo");
    let sandbox_policy = pick_allowed_sandbox_policy(
        &turn.config.permissions.sandbox_policy,
        turn.config.permissions.sandbox_policy.get().clone(),
    );
    let vfs_policy = VfsPolicy::from_sandbox_policy(&sandbox_policy, &turn.cwd);
    let socket_policy = SocketPolicy::from(&sandbox_policy);
    turn.vfs_policy = vfs_policy.clone();
    turn.socket_policy = socket_policy;
    turn.approval_policy
        .set(ApprovalPolicy::Interactive)
        .expect("approval policy set");

    let config = build_agent_spawn_config(&base_instructions, &turn).expect("spawn config");
    assert_eq!(
        config.minion_instructions.as_deref(),
        Some("child-defaults")
    );
    let mut expected = (*turn.config).clone();
    expected.base_instructions = Some(base_instructions.text);
    expected.model = Some(turn.model_info.slug.clone());
    expected.model_provider = turn.provider.clone();
    expected.model_reasoning_effort = turn.reasoning_effort;
    expected.model_reasoning_summary = Some(turn.reasoning_summary);
    expected.developer_instructions = turn.developer_instructions.clone();
    expected.compact_prompt = turn.compact_prompt.clone();
    expected.permissions.shell_environment_policy = turn.shell_environment_policy.clone();
    expected.alcatraz_exe = turn.alcatraz_exe.clone();
    expected.cwd = turn.cwd.clone();
    expected
        .permissions
        .approval_policy
        .set(ApprovalPolicy::Interactive)
        .expect("approval policy set");
    expected
        .permissions
        .sandbox_policy
        .set(
            turn.vfs_policy
                .to_sandbox_policy(turn.socket_policy, &turn.cwd)
                .expect("sandbox policy projection"),
        )
        .expect("sandbox policy set");
    expected.permissions.vfs_policy = vfs_policy;
    expected.permissions.socket_policy = socket_policy;
    assert_eq!(config, expected);
}

#[tokio::test]
async fn build_agent_spawn_config_preserves_base_user_instructions() {
    let (_session, mut turn) = make_session_and_context().await;
    let mut base_config = (*turn.config).clone();
    base_config.user_instructions = Some("base-user".to_string());
    turn.user_instructions = Some("resolved-user".to_string());
    turn.config = Arc::new(base_config.clone());
    let base_instructions = BaseInstructions {
        text: "base".to_string(),
    };

    let config = build_agent_spawn_config(&base_instructions, &turn).expect("spawn config");

    assert_eq!(config.user_instructions, base_config.user_instructions);
}

#[tokio::test]
async fn build_agent_resume_config_clears_base_instructions() {
    let (_session, mut turn) = make_session_and_context().await;
    let mut base_config = (*turn.config).clone();
    base_config.base_instructions = Some("caller-base".to_string());
    base_config.minion_instructions = Some("child-defaults".to_string());
    turn.config = Arc::new(base_config);
    turn.approval_policy
        .set(ApprovalPolicy::Interactive)
        .expect("approval policy set");

    let config = build_agent_resume_config(&turn, 0).expect("resume config");
    assert_eq!(
        config.minion_instructions.as_deref(),
        Some("child-defaults")
    );

    let mut expected = (*turn.config).clone();
    expected.base_instructions = None;
    expected.model = Some(turn.model_info.slug.clone());
    expected.model_provider = turn.provider.clone();
    expected.model_reasoning_effort = turn.reasoning_effort;
    expected.model_reasoning_summary = Some(turn.reasoning_summary);
    expected.developer_instructions = turn.developer_instructions.clone();
    expected.compact_prompt = turn.compact_prompt.clone();
    expected.permissions.shell_environment_policy = turn.shell_environment_policy.clone();
    expected.alcatraz_exe = turn.alcatraz_exe.clone();
    expected.cwd = turn.cwd.clone();
    expected
        .permissions
        .approval_policy
        .set(ApprovalPolicy::Interactive)
        .expect("approval policy set");
    expected
        .permissions
        .sandbox_policy
        .set(
            turn.vfs_policy
                .to_sandbox_policy(turn.socket_policy, &turn.cwd)
                .expect("sandbox policy projection"),
        )
        .expect("sandbox policy set");
    assert_eq!(config, expected);
}

/// The clamp model cache is process-global, so every assertion that depends
/// on its contents lives in this one test: parallel tests writing their own
/// fixtures would otherwise race each other between write and read.
#[tokio::test]
async fn clamped_claude_spawn_models_and_transport() {
    chaos_clamp::set_cached_models(json!([
        {"value": "default", "displayName": "Default"},
        {
            "value": "haiku",
            "displayName": "Haiku",
            "supportedEffortLevels": ["low", "medium", "high"]
        },
        {"value": "sonnet", "displayName": "Sonnet", "supportedEffortLevels": ["low", "medium"]}
    ]));
    assert_spawn_validates_models_against_clamp_init_list().await;
    assert_spawn_transport_follows_live_parent_and_explicit_provider().await;
}

async fn assert_spawn_validates_models_against_clamp_init_list() {
    use chaos_ipc::config_types::ClampBackend;

    let (session, turn) = make_session_and_context().await;
    session
        .services
        .model_client
        .set_clamped(true, ClampBackend::ClaudeCode)
        .await;

    for model in ["haiku", "HAIKU", " \tHaIkU\r\n"] {
        let mut config = (*turn.config).clone();
        apply_requested_spawn_agent_model_overrides(
            &session,
            &turn,
            &mut config,
            Some(model),
            Some(ReasoningEffort::Low),
        )
        .await
        .expect("haiku is advertised by Claude Code and should be accepted");
        assert_eq!(config.model.as_deref(), Some("haiku"));
        assert_eq!(config.model_reasoning_effort, Some(ReasoningEffort::Low));
        resolve_spawn_agent_transport(&session, &turn, &mut config).expect("canonical model");
    }

    let mut config = (*turn.config).clone();
    let err = apply_requested_spawn_agent_model_overrides(
        &session,
        &turn,
        &mut config,
        Some("gpt-6.1-sol"),
        None,
    )
    .await
    .expect_err("a model Claude Code did not advertise must fail closed");
    let FunctionCallError::RespondToModel(message) = err else {
        panic!("expected a respond-to-model error");
    };
    assert!(
        message.starts_with("Unknown model `gpt-6.1-sol` for spawn_agent"),
        "unexpected message: {message}"
    );

    let mut config = (*turn.config).clone();
    let err = apply_requested_spawn_agent_model_overrides(
        &session,
        &turn,
        &mut config,
        Some("sonnet"),
        Some(ReasoningEffort::High),
    )
    .await
    .expect_err("an effort level Claude Code did not advertise must be rejected");
    std::assert_matches!(err, FunctionCallError::RespondToModel(_));
}

async fn assert_spawn_transport_follows_live_parent_and_explicit_provider() {
    use chaos_ipc::config_types::ClampBackend;

    let (session, turn) = make_session_and_context().await;
    let client = &session.services.model_client;
    let base = |model: Option<&str>, clamp: bool| {
        let mut config = (*turn.config).clone();
        config.model = model.map(str::to_string);
        config.clamp = clamp;
        config
    };

    // Parent toggled direct at runtime, persisted config still says clamp:
    // the child must go direct, with or without a model.
    client.set_clamped(false, client.clamp_backend()).await;
    for model in [None, Some("haiku")] {
        let mut config = base(model, true);
        resolve_spawn_agent_transport(&session, &turn, &mut config).expect("direct");
        assert!(
            !config.clamp,
            "stale clamp flag must not survive (model {model:?})"
        );
    }

    // Parent toggled clamped at runtime, persisted config says direct: the
    // child inherits the live transport, with or without a model.
    client.set_clamped(true, ClampBackend::ClaudeCode).await;
    for model in [None, Some("haiku"), Some("claude-opus-5-5")] {
        let mut config = base(model, false);
        resolve_spawn_agent_transport(&session, &turn, &mut config).expect("clamped");
        assert!(
            config.clamp,
            "live clamp must be inherited (model {model:?})"
        );
        assert_eq!(config.clamp_backend, ClampBackend::ClaudeCode);
    }

    // Explicit binding to another provider is honoured on that provider's
    // own transport, never rerouted through the parent's subscription.
    let mut config = base(Some("gpt-6.1-sol"), true);
    config.model_provider_id = format!("{}-other", turn.config.model_provider_id);
    resolve_spawn_agent_transport(&session, &turn, &mut config).expect("direct other");
    assert!(!config.clamp);

    // Same provider, model Claude Code would not accept (e.g. set by a role):
    // refuse instead of silently running the subscription default.
    let mut config = base(Some("gpt-6.1-sol"), true);
    let err = resolve_spawn_agent_transport(&session, &turn, &mut config)
        .expect_err("non-Claude model on the Claude Code transport must fail closed");
    std::assert_matches!(err, FunctionCallError::RespondToModel(_));
}

/// An OAuth Antigravity session has no model catalog: the list lives inside
/// `agy`. A Gemini name the catalog lacks passes through to the child, the
/// way the parent's own model does; anything else is refused with a reason.
#[tokio::test]
async fn clamped_antigravity_spawn_passes_gemini_models_through() {
    let (session, turn) = make_session_and_context().await;
    session
        .services
        .model_client
        .set_clamped(true, ClampBackend::Antigravity)
        .await;

    for (requested, expected) in [
        ("gemini-4-hydrogen", "gemini-4-hydrogen"),
        (" Gemini-4-Neon \n", "gemini-4-neon"),
        ("google/gemini-4-neon", "gemini-4-neon"),
    ] {
        let mut config = (*turn.config).clone();
        config.antigravity.model = Some("gemini-4-carbon-high".to_string());
        apply_requested_spawn_agent_model_overrides(
            &session,
            &turn,
            &mut config,
            Some(requested),
            Some(ReasoningEffort::Low),
        )
        .await
        .unwrap_or_else(|err| panic!("{requested:?} should pass through: {err:?}"));
        assert_eq!(config.model.as_deref(), Some(expected));
        assert_eq!(
            config.antigravity.model, None,
            "an inherited [antigravity] model pin must not override {requested:?}"
        );
        assert_eq!(config.model_reasoning_effort, Some(ReasoningEffort::Low));
        resolve_spawn_agent_transport(&session, &turn, &mut config).expect("gemini transport");
        assert!(config.clamp);
        assert_eq!(config.clamp_backend, ClampBackend::Antigravity);
    }

    // Without a requested effort the child keeps the inherited one.
    let mut config = (*turn.config).clone();
    let inherited = config.model_reasoning_effort;
    apply_requested_spawn_agent_model_overrides(
        &session,
        &turn,
        &mut config,
        Some("gemini-4-hydrogen"),
        None,
    )
    .await
    .expect("gemini model without effort");
    assert_eq!(config.model_reasoning_effort, inherited);

    for requested in ["claude-opus-5-5", "gemini-", "  "] {
        let mut config = (*turn.config).clone();
        let err = apply_requested_spawn_agent_model_overrides(
            &session,
            &turn,
            &mut config,
            Some(requested),
            None,
        )
        .await
        .expect_err("a non-Gemini model must be refused on Antigravity");
        let FunctionCallError::RespondToModel(message) = err else {
            panic!("expected a respond-to-model error");
        };
        assert!(
            message.contains("clamped Antigravity transport"),
            "unexpected message for {requested:?}: {message}"
        );
    }

    // A non-Gemini model set some other way (a role, say) is refused at the
    // transport rather than handed to agy.
    let mut config = (*turn.config).clone();
    config.model = Some("claude-opus-5-5".to_string());
    let err = resolve_spawn_agent_transport(&session, &turn, &mut config)
        .expect_err("non-Gemini model on the Antigravity transport must fail closed");
    std::assert_matches!(err, FunctionCallError::RespondToModel(_));
}
