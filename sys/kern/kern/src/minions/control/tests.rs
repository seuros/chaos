use super::*;
use crate::ChaosAuth;
use crate::Process;
use crate::ProcessTable;
use crate::config::AgentRoleConfig;
use crate::config::Config;
use crate::config::ConfigBuilder;
use crate::config_loader::LoaderOverrides;
use crate::minions::agent_status_from_event;
use chaos_ipc::config_types::ModeKind;
use chaos_ipc::models::ContentItem;
use chaos_ipc::models::ResponseItem;
use chaos_ipc::protocol::ErrorEvent;
use chaos_ipc::protocol::EventMsg;
use chaos_ipc::protocol::SessionSource;
use chaos_ipc::protocol::SubAgentSource;
use chaos_ipc::protocol::TurnAbortReason;
use chaos_ipc::protocol::TurnAbortedEvent;
use chaos_ipc::protocol::TurnCompleteEvent;
use chaos_ipc::protocol::TurnStartedEvent;
use chaos_test_support::responses::sse_completed;
use pretty_assertions::assert_eq;
use std::assert_matches;
use tempfile::TempDir;
use tokio::time::Duration;
use tokio::time::sleep;
use tokio::time::timeout;
use toml::Value as TomlValue;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

async fn test_config_with_cli_overrides(
    cli_overrides: Vec<(String, TomlValue)>,
) -> (TempDir, Config) {
    let home = TempDir::new().expect("create temp dir");
    crate::test_support::bootstrap_sqlite(home.path()).expect("bootstrap sqlite");
    let mut config = ConfigBuilder::default()
        .chaos_home(home.path().to_path_buf())
        .cli_overrides(cli_overrides)
        .loader_overrides(LoaderOverrides::default())
        .build()
        .await
        .expect("load default test config");
    // A speculative connection would contact the real provider with dummy
    // credentials at startup.
    config.model_provider.supports_websockets = false;
    for provider in config.model_providers.values_mut() {
        provider.supports_websockets = false;
    }
    (home, config)
}

async fn test_config() -> (TempDir, Config) {
    test_config_with_cli_overrides(Vec::new()).await
}

fn text_input(text: &str) -> Vec<UserInput> {
    vec![UserInput::Text {
        text: text.to_string(),
        text_elements: Vec::new(),
    }]
}

struct AgentControlHarness {
    _home: TempDir,
    _model: MockServer,
    config: Config,
    manager: ProcessTable,
    control: AgentControl,
}

impl AgentControlHarness {
    async fn new() -> Self {
        let (home, mut config) = test_config().await;
        // Submitted ops still start real turns; answer them locally instead of
        // dialing the provider over TLS with dummy credentials.
        let model = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(sse_completed("mock-response")),
            )
            .mount(&model)
            .await;
        config.model_provider.base_url = Some(model.uri());
        for provider in config.model_providers.values_mut() {
            provider.base_url = Some(model.uri());
        }
        let manager = ProcessTable::with_models_provider_and_home_for_tests(
            ChaosAuth::from_api_key("dummy"),
            config.model_provider.clone(),
            config.chaos_home.clone(),
        );
        let control = manager.agent_control();
        Self {
            _home: home,
            _model: model,
            config,
            manager,
            control,
        }
    }

    async fn start_process(&self) -> (ProcessId, Arc<Process>) {
        let new_thread = self
            .manager
            .start_process(self.config.clone())
            .await
            .expect("start thread");
        (new_thread.process_id, new_thread.process)
    }
}

/// Returns true when any message item contains `needle` in a text span.
fn history_contains_text(history_items: &[ResponseItem], needle: &str) -> bool {
    history_items.iter().any(|item| {
        let ResponseItem::Message { content, .. } = item else {
            return false;
        };
        content.iter().any(|content_item| match content_item {
            ContentItem::InputText { text } | ContentItem::OutputText { text } => {
                text.contains(needle)
            }
            ContentItem::InputImage { .. } | ContentItem::Document { .. } => false,
        })
    })
}

async fn wait_for_subagent_notification(parent_thread: &Arc<Process>) -> bool {
    let wait = async {
        loop {
            if parent_thread
                .chaos
                .session
                .services
                .internal_task_store
                .list()
                .await
                .iter()
                .any(|task| task.state.is_terminal() && task.notify)
            {
                return true;
            }
            sleep(Duration::from_millis(25)).await;
        }
    };
    timeout(Duration::from_secs(5), wait).await.is_ok()
}

async fn attach_test_plan(
    db: &crate::runtime_db::RuntimeDbHandle,
    parent_id: ProcessId,
) -> anyhow::Result<chaos_proc::planning::Plan> {
    use chaos_proc::planning::{PlanChange, PlanMutation, PlanningActor};

    let workspace = db.planning_create_workspace("delegation").await?;
    let plan = db
        .planning_mutate(
            &PlanningActor {
                session: parent_id.to_string(),
                installation: "test".into(),
            },
            &PlanMutation {
                request_id: "create".into(),
                plan: None,
                expected_revision: None,
                change: PlanChange::Create {
                    workspace: workspace.id,
                    title: "Shared plan".into(),
                    body: String::new(),
                },
            },
        )
        .await?
        .plan;
    db.planning_attach(&parent_id.to_string(), Some(&plan.id))
        .await?;
    Ok(plan)
}

#[tokio::test]
async fn send_input_errors_when_manager_dropped() {
    let control = AgentControl::for_tests();
    let err = control
        .send_input(
            ProcessId::new(),
            vec![UserInput::Text {
                text: "hello".to_string(),
                text_elements: Vec::new(),
            }],
        )
        .await
        .expect_err("send_input should fail without a manager");
    assert_eq!(
        err.to_string(),
        "unsupported operation: thread manager dropped"
    );
}

#[tokio::test]
async fn get_status_returns_not_found_without_manager() {
    let control = AgentControl::for_tests();
    let got = control.get_status(ProcessId::new()).await;
    assert_eq!(got, AgentStatus::NotFound);
}

#[test]
fn event_status_covers_turn_completion_errors_interrupts_and_shutdown() {
    let status = agent_status_from_event(&EventMsg::TurnStarted(TurnStartedEvent {
        turn_id: "turn-1".to_string(),
        model_context_window: None,
        collaboration_mode_kind: ModeKind::Default,
    }));
    assert_eq!(status, Some(AgentStatus::Running));

    let status = agent_status_from_event(&EventMsg::TurnComplete(TurnCompleteEvent {
        turn_id: "turn-1".to_string(),
        last_agent_message: Some("done".to_string()),
    }));
    let expected = AgentStatus::Completed(Some("done".to_string()));
    assert_eq!(status, Some(expected));

    let status = agent_status_from_event(&EventMsg::Error(ErrorEvent {
        message: "boom".to_string(),
        chaos_error_info: None,
    }));

    let expected = AgentStatus::Errored("boom".to_string());
    assert_eq!(status, Some(expected));

    let status = agent_status_from_event(&EventMsg::TurnAborted(TurnAbortedEvent {
        turn_id: "turn-1".to_string(),
        reason: TurnAbortReason::Interrupted,
    }));

    let expected = AgentStatus::Interrupted;
    assert_eq!(status, Some(expected));

    let status = agent_status_from_event(&EventMsg::ShutdownComplete);
    assert_eq!(status, Some(AgentStatus::Shutdown));
}

#[tokio::test]
async fn spawn_agent_errors_when_manager_dropped() {
    let control = AgentControl::for_tests();
    let (_home, config) = test_config().await;
    let err = control
        .spawn_agent(config, text_input("hello"), None)
        .await
        .expect_err("spawn_agent should fail without a manager");
    assert_eq!(
        err.to_string(),
        "unsupported operation: thread manager dropped"
    );
}

#[tokio::test]
async fn resume_agent_errors_when_manager_dropped() {
    let control = AgentControl::for_tests();
    let (_home, config) = test_config().await;
    let err = control
        .resume_agent_from_rollout(config, ProcessId::new(), SessionSource::Exec)
        .await
        .expect_err("resume_agent should fail without a manager");
    assert_eq!(
        err.to_string(),
        "unsupported operation: thread manager dropped"
    );
}

#[tokio::test]
async fn send_input_errors_when_thread_missing() {
    let harness = AgentControlHarness::new().await;
    let process_id = ProcessId::new();
    let err = harness
        .control
        .send_input(
            process_id,
            vec![UserInput::Text {
                text: "hello".to_string(),
                text_elements: Vec::new(),
            }],
        )
        .await
        .expect_err("send_input should fail for missing thread");
    assert_matches!(err, ChaosErr::ProcessNotFound(id) if id == process_id);
}

#[tokio::test]
async fn get_status_returns_not_found_for_missing_thread() {
    let harness = AgentControlHarness::new().await;
    let status = harness.control.get_status(ProcessId::new()).await;
    assert_eq!(status, AgentStatus::NotFound);
}

#[tokio::test]
async fn get_status_returns_pending_init_for_new_thread() {
    let harness = AgentControlHarness::new().await;
    let (process_id, _) = harness.start_process().await;
    let status = harness.control.get_status(process_id).await;
    assert_eq!(status, AgentStatus::PendingInit);
}

#[tokio::test]
async fn subscribe_status_errors_for_missing_thread() {
    let harness = AgentControlHarness::new().await;
    let process_id = ProcessId::new();
    let err = harness
        .control
        .subscribe_status(process_id)
        .await
        .expect_err("subscribe_status should fail for missing thread");
    assert_matches!(err, ChaosErr::ProcessNotFound(id) if id == process_id);
}

#[tokio::test]
async fn subscribe_status_updates_on_shutdown() {
    let harness = AgentControlHarness::new().await;
    let (process_id, thread) = harness.start_process().await;
    let mut status_rx = harness
        .control
        .subscribe_status(process_id)
        .await
        .expect("subscribe_status should succeed");
    assert_eq!(status_rx.borrow().clone(), AgentStatus::PendingInit);

    let _ = thread
        .submit(Op::Shutdown {})
        .await
        .expect("shutdown should submit");

    let _ = status_rx.changed().await;
    assert_eq!(status_rx.borrow().clone(), AgentStatus::Shutdown);
}

#[tokio::test]
async fn send_input_submits_user_message() {
    let harness = AgentControlHarness::new().await;
    let (process_id, _thread) = harness.start_process().await;

    let submission_id = harness
        .control
        .send_input(
            process_id,
            vec![UserInput::Text {
                text: "hello from tests".to_string(),
                text_elements: Vec::new(),
            }],
        )
        .await
        .expect("send_input should succeed");
    assert!(!submission_id.is_empty());
    let expected = (
        process_id,
        _thread
            .user_turn(
                vec![UserInput::Text {
                    text: "hello from tests".to_string(),
                    text_elements: Vec::new(),
                }],
                None,
            )
            .await,
    );
    let captured = harness
        .manager
        .captured_ops()
        .into_iter()
        .find(|entry| *entry == expected);
    assert_eq!(captured, Some(expected));
}

#[tokio::test]
async fn spawn_agent_creates_process_and_sends_prompt() {
    let harness = AgentControlHarness::new().await;
    let process_id = harness
        .control
        .spawn_agent(harness.config.clone(), text_input("spawned"), None)
        .await
        .expect("spawn_agent should succeed");
    let _thread = harness
        .manager
        .get_process(process_id)
        .await
        .expect("thread should be registered");
    let expected = (
        process_id,
        _thread
            .user_turn(
                vec![UserInput::Text {
                    text: "spawned".to_string(),
                    text_elements: Vec::new(),
                }],
                None,
            )
            .await,
    );
    let captured = harness
        .manager
        .captured_ops()
        .into_iter()
        .find(|entry| *entry == expected);
    assert_eq!(captured, Some(expected));
}

#[tokio::test]
async fn unmetered_historical_parent_absence_does_not_block_fresh_child_creation() {
    let harness = AgentControlHarness::new().await;
    let child = harness
        .control
        .spawn_agent(
            harness.config.clone(),
            text_input("historical lineage"),
            Some(SessionSource::SubAgent(SubAgentSource::ProcessSpawn {
                parent_process_id: ProcessId::new(),
                depth: 1,
                agent_nickname: None,
                agent_role: None,
            })),
        )
        .await
        .expect("unmetered historical parent need not remain in memory");
    let process = harness.manager.get_process(child).await.unwrap();
    assert!(
        !process
            .chaos
            .session
            .services
            .model_client
            .has_invocation_sink()
            .unwrap()
    );
    harness.control.shutdown_agent(child).await.unwrap();
}

#[tokio::test]
async fn planning_child_attachment_is_explicit_even_when_forking_history() -> anyhow::Result<()> {
    // Attachment is a database/session policy, not a model turn or a shutdown
    // test. Exercise the production post-spawn seam without live child loops.
    // The adjacent spawn_agent_can_fork_parent_thread_history test owns the
    // actual fork transport; here we retain its history/attachment distinction.
    let home = TempDir::new()?;
    let db = crate::runtime_db::RuntimeDbHandle::from(
        chaos_proc::StateRuntime::init(home.path().into(), "test".into()).await?,
    );
    let (parent, parent_turn) = crate::chaos::make_session_and_context_with_home(home.path()).await;
    let parent_id = parent.conversation_id;
    let plan = attach_test_plan(&db, parent_id).await?;
    parent
        .record_conversation_items(
            &parent_turn,
            &[ResponseItem::Message {
                id: None,
                role: "user".into(),
                content: vec![ContentItem::InputText {
                    text: "parent planning context".into(),
                }],
                end_turn: None,
                phase: None,
            }],
        )
        .await;

    for fork in [false, true] {
        for attached in [false, true] {
            let (mut child, base) =
                crate::chaos::make_session_and_context_with_home(home.path()).await;
            child.services.runtime_db = Some(db.clone());
            if fork {
                let history = parent.clone_history().await;
                child
                    .record_conversation_items(&base, history.raw_items())
                    .await;
            }
            let (tx, rx) = async_channel::unbounded();
            child.tx_event = tx;
            let options = SpawnAgentOptions {
                plan: attached.then(|| plan.id.clone()),
                fork_parent_spawn_call_id: fork.then(|| format!("spawn-{attached}")),
                ..Default::default()
            };
            attach_spawn_plan(&child, &options).await?;
            assert_eq!(
                db.planning_attachment(&child.conversation_id.to_string())
                    .await?,
                attached.then(|| plan.id.clone()),
            );
            let effective = child.effective_turn_context(&Arc::new(base)).await;
            assert_eq!(effective.tools_config.attached_plan.is_some(), attached);
            assert_eq!(
                history_contains_text(
                    child.clone_history().await.raw_items(),
                    "parent planning context"
                ),
                fork,
            );
            if attached {
                let event = rx.try_recv()?;
                assert_matches!(
                    event.msg,
                    EventMsg::PlanUpdate(snapshot) if snapshot.plan_id == plan.id
                );
            }
            assert!(
                rx.is_empty(),
                "only an explicit attachment emits a plan update"
            );
        }
    }
    assert_eq!(
        db.planning_attachment(&parent_id.to_string()).await?,
        Some(plan.id)
    );
    Ok(())
}

#[tokio::test]
async fn spawn_agent_options_attach_the_final_output_schema_to_initial_input() {
    let harness = AgentControlHarness::new().await;
    let schema = serde_json::json!({
        "type": "object",
        "properties": {
            "verdict": {"type": "string"}
        },
        "required": ["verdict"],
        "additionalProperties": false
    });
    let process_id = harness
        .control
        .spawn_agent_with_options(
            harness.config.clone(),
            text_input("review"),
            None,
            SpawnAgentOptions {
                final_output_json_schema: Some(schema.clone()),
                ..Default::default()
            },
        )
        .await
        .expect("spawn_agent should succeed")
        .process_id;
    let expected = (
        process_id,
        harness
            .manager
            .get_process(process_id)
            .await
            .unwrap()
            .user_turn(
                vec![UserInput::Text {
                    text: "review".to_string(),
                    text_elements: Vec::new(),
                }],
                Some(schema),
            )
            .await,
    );

    assert!(
        harness
            .manager
            .captured_ops()
            .into_iter()
            .any(|entry| entry == expected)
    );
}

#[tokio::test]
async fn started_process_has_the_window_id_a_resume_would_rebuild() {
    use chaos_context::pressure::window_id_for_process;

    let harness = AgentControlHarness::new().await;
    let (process_id, process) = harness.start_process().await;
    let state = process.chaos.session.state.lock().await;
    assert_eq!(
        state.pressure.window_id(),
        window_id_for_process(process_id, 0)
    );
}

#[tokio::test]
async fn spawn_agent_can_fork_parent_thread_history() {
    let harness = AgentControlHarness::new().await;
    let (parent_process_id, parent_thread) = harness.start_process().await;
    let db = parent_thread.runtime_db().expect("parent database");
    let plan = attach_test_plan(&db, parent_process_id)
        .await
        .expect("attach parent plan");
    parent_thread
        .inject_user_message_without_turn("parent seed context".to_string())
        .await;
    let turn_context = parent_thread.chaos.session.new_default_turn().await;
    let parent_spawn_call_id = "spawn-call-history".to_string();
    let parent_spawn_call = ResponseItem::FunctionCall {
        id: None,
        name: "spawn_agent".to_string(),
        namespace: None,
        arguments: "{}".to_string(),
        call_id: parent_spawn_call_id.clone(),
        provider_metadata: None,
    };
    parent_thread
        .chaos
        .session
        .record_conversation_items(turn_context.as_ref(), &[parent_spawn_call])
        .await;
    parent_thread
        .chaos
        .session
        .ensure_rollout_materialized()
        .await;
    parent_thread.chaos.session.flush_rollout().await;

    let child_process_id = harness
        .control
        .spawn_agent_with_options(
            harness.config.clone(),
            text_input("child task"),
            Some(SessionSource::SubAgent(SubAgentSource::ProcessSpawn {
                parent_process_id,
                depth: 1,
                agent_nickname: None,
                agent_role: None,
            })),
            SpawnAgentOptions {
                fork_parent_spawn_call_id: Some(parent_spawn_call_id),
                ..SpawnAgentOptions::default()
            },
        )
        .await
        .expect("forked spawn should succeed")
        .process_id;

    let child_thread = harness
        .manager
        .get_process(child_process_id)
        .await
        .expect("child thread should be registered");
    assert_ne!(child_process_id, parent_process_id);
    let history = child_thread.chaos.session.clone_history().await;
    assert!(history_contains_text(
        history.raw_items(),
        "parent seed context"
    ));

    let expected = (
        child_process_id,
        child_thread
            .user_turn(
                vec![UserInput::Text {
                    text: "child task".to_string(),
                    text_elements: Vec::new(),
                }],
                None,
            )
            .await,
    );
    let captured = harness
        .manager
        .captured_ops()
        .into_iter()
        .find(|entry| *entry == expected);
    assert_eq!(captured, Some(expected));

    let _ = harness
        .control
        .shutdown_agent(child_process_id)
        .await
        .expect("child shutdown should submit");
    parent_thread
        .shutdown_and_wait()
        .await
        .expect("parent shutdown should complete");

    // Forking real history must not copy the parent's database attachment.
    // Explicit attachment and effective tool configuration are covered at the
    // production post-spawn seam above, without starting extra model turns.
    // Both session loops have stopped, so no turn is writing while we read.
    assert_eq!(
        db.planning_attachment(&child_process_id.to_string())
            .await
            .expect("child attachment"),
        None,
    );
    assert_eq!(
        db.planning_attachment(&parent_process_id.to_string())
            .await
            .expect("parent attachment"),
        Some(plan.id),
    );
}

#[tokio::test]
async fn spawn_agent_fork_injects_output_for_parent_spawn_call() {
    let harness = AgentControlHarness::new().await;
    let (parent_process_id, parent_thread) = harness.start_process().await;
    let turn_context = parent_thread.chaos.session.new_default_turn().await;
    let parent_spawn_call_id = "spawn-call-1".to_string();
    let parent_spawn_call = ResponseItem::FunctionCall {
        id: None,
        name: "spawn_agent".to_string(),
        namespace: None,
        arguments: "{}".to_string(),
        call_id: parent_spawn_call_id.clone(),
        provider_metadata: None,
    };
    parent_thread
        .chaos
        .session
        .record_conversation_items(turn_context.as_ref(), &[parent_spawn_call])
        .await;
    parent_thread
        .chaos
        .session
        .ensure_rollout_materialized()
        .await;
    parent_thread.chaos.session.flush_rollout().await;

    let child_process_id = harness
        .control
        .spawn_agent_with_options(
            harness.config.clone(),
            text_input("child task"),
            Some(SessionSource::SubAgent(SubAgentSource::ProcessSpawn {
                parent_process_id,
                depth: 1,
                agent_nickname: None,
                agent_role: None,
            })),
            SpawnAgentOptions {
                fork_parent_spawn_call_id: Some(parent_spawn_call_id.clone()),
                ..SpawnAgentOptions::default()
            },
        )
        .await
        .expect("forked spawn should succeed")
        .process_id;

    let child_thread = harness
        .manager
        .get_process(child_process_id)
        .await
        .expect("child thread should be registered");
    let history = child_thread.chaos.session.clone_history().await;
    let injected_output = history.raw_items().iter().find_map(|item| match item {
        ResponseItem::FunctionCallOutput {
            call_id, output, ..
        } if call_id == &parent_spawn_call_id => Some(output),
        _ => None,
    });
    let injected_output =
        injected_output.expect("forked child should contain synthetic tool output");
    assert_eq!(
        injected_output.text_content(),
        Some(FORKED_SPAWN_AGENT_OUTPUT_MESSAGE)
    );
    assert_eq!(injected_output.success, Some(true));

    let _ = harness
        .control
        .shutdown_agent(child_process_id)
        .await
        .expect("child shutdown should submit");
    let _ = parent_thread
        .submit(Op::Shutdown {})
        .await
        .expect("parent shutdown should submit");
}

#[tokio::test]
async fn spawn_agent_fork_flushes_parent_rollout_before_loading_history() {
    let harness = AgentControlHarness::new().await;
    let (parent_process_id, parent_thread) = harness.start_process().await;
    let turn_context = parent_thread.chaos.session.new_default_turn().await;
    let parent_spawn_call_id = "spawn-call-unflushed".to_string();
    let parent_spawn_call = ResponseItem::FunctionCall {
        id: None,
        name: "spawn_agent".to_string(),
        namespace: None,
        arguments: "{}".to_string(),
        call_id: parent_spawn_call_id.clone(),
        provider_metadata: None,
    };
    parent_thread
        .chaos
        .session
        .record_conversation_items(turn_context.as_ref(), &[parent_spawn_call])
        .await;

    let child_process_id = harness
        .control
        .spawn_agent_with_options(
            harness.config.clone(),
            text_input("child task"),
            Some(SessionSource::SubAgent(SubAgentSource::ProcessSpawn {
                parent_process_id,
                depth: 1,
                agent_nickname: None,
                agent_role: None,
            })),
            SpawnAgentOptions {
                fork_parent_spawn_call_id: Some(parent_spawn_call_id.clone()),
                ..SpawnAgentOptions::default()
            },
        )
        .await
        .expect("forked spawn should flush parent rollout before loading history")
        .process_id;

    let child_thread = harness
        .manager
        .get_process(child_process_id)
        .await
        .expect("child thread should be registered");

    // The fork flushes the parent rollout and loads history asynchronously after
    // spawn_agent_with_options returns.  Poll until both the FunctionCall and its
    // synthetic FunctionCallOutput appear in the child's history.
    let (parent_call_index, injected_output_index) = {
        let wait = async {
            loop {
                let history = child_thread.chaos.session.clone_history().await;
                let mut call_idx = None;
                let mut out_idx = None;
                for (idx, item) in history.raw_items().iter().enumerate() {
                    match item {
                        ResponseItem::FunctionCall { call_id, .. }
                            if call_id == &parent_spawn_call_id =>
                        {
                            call_idx = Some(idx);
                        }
                        ResponseItem::FunctionCallOutput { call_id, .. }
                            if call_id == &parent_spawn_call_id =>
                        {
                            out_idx = Some(idx);
                        }
                        _ => {}
                    }
                }
                if let (Some(c), Some(o)) = (call_idx, out_idx) {
                    return (c, o);
                }
                sleep(Duration::from_millis(25)).await;
            }
        };
        timeout(Duration::from_secs(5), wait)
            .await
            .expect("timed out waiting for forked child history to include parent spawn call")
    };

    assert!(parent_call_index < injected_output_index);

    let _ = harness
        .control
        .shutdown_agent(child_process_id)
        .await
        .expect("child shutdown should submit");
    let _ = parent_thread
        .submit(Op::Shutdown {})
        .await
        .expect("parent shutdown should submit");
}

#[tokio::test]
async fn spawn_child_completion_notifies_parent_history() {
    let harness = AgentControlHarness::new().await;
    let (parent_process_id, parent_thread) = harness.start_process().await;

    let child_process_id = harness
        .control
        .spawn_agent(
            harness.config.clone(),
            text_input("hello child"),
            Some(SessionSource::SubAgent(SubAgentSource::ProcessSpawn {
                parent_process_id,
                depth: 1,
                agent_nickname: None,
                agent_role: Some("scout".to_string()),
            })),
        )
        .await
        .expect("child spawn should succeed");

    let child_thread = harness
        .manager
        .get_process(child_process_id)
        .await
        .expect("child thread should exist");
    child_thread
        .shutdown_and_wait()
        .await
        .expect("child shutdown should complete");

    assert_eq!(wait_for_subagent_notification(&parent_thread).await, true);
}

#[tokio::test]
async fn completion_watcher_notifies_parent_when_child_is_missing() {
    let harness = AgentControlHarness::new().await;
    let (parent_process_id, parent_thread) = harness.start_process().await;
    let child_process_id = ProcessId::new();

    harness
        .control
        .maybe_start_completion_watcher(
            child_process_id,
            Some(SessionSource::SubAgent(SubAgentSource::ProcessSpawn {
                parent_process_id,
                depth: 1,
                agent_nickname: None,
                agent_role: Some("scout".to_string()),
            })),
            None,
            None,
        )
        .await;

    assert_eq!(wait_for_subagent_notification(&parent_thread).await, true);

    let task = parent_thread
        .chaos
        .session
        .services
        .internal_task_store
        .find_source(&chaos_ipc::background_tasks::TaskSource::Agent {
            process_id: child_process_id,
        })
        .await
        .expect("owned completion");
    assert!(task.state.is_terminal());
    assert_eq!(task.result.unwrap()["status"], "not_found");
}

#[tokio::test]
async fn spawn_process_subagent_gets_random_nickname_in_session_source() {
    let harness = AgentControlHarness::new().await;
    let (parent_process_id, _parent_thread) = harness.start_process().await;

    let child_process_id = harness
        .control
        .spawn_agent(
            harness.config.clone(),
            text_input("hello child"),
            Some(SessionSource::SubAgent(SubAgentSource::ProcessSpawn {
                parent_process_id,
                depth: 1,
                agent_nickname: None,
                agent_role: Some("scout".to_string()),
            })),
        )
        .await
        .expect("child spawn should succeed");

    let child_thread = harness
        .manager
        .get_process(child_process_id)
        .await
        .expect("child thread should be registered");
    let snapshot = child_thread.config_snapshot().await;

    let SessionSource::SubAgent(SubAgentSource::ProcessSpawn {
        parent_process_id: seen_parent_process_id,
        depth,
        agent_nickname,
        agent_role,
    }) = snapshot.session_source
    else {
        panic!("expected thread-spawn sub-agent source");
    };
    assert_eq!(seen_parent_process_id, parent_process_id);
    assert_eq!(depth, 1);
    assert!(agent_nickname.is_some());
    assert_eq!(agent_role, Some("scout".to_string()));
}

#[tokio::test]
async fn spawn_process_subagent_uses_role_specific_nickname_candidates() {
    let mut harness = AgentControlHarness::new().await;
    harness.config.agent_roles.insert(
        "researcher".to_string(),
        AgentRoleConfig {
            description: Some("Research role".to_string()),
            source: None,
            nickname_candidates: Some(vec!["Atlas".to_string()]),
            topics: None,
            catchphrases: None,
        },
    );
    let (parent_process_id, _parent_thread) = harness.start_process().await;

    let child_process_id = harness
        .control
        .spawn_agent(
            harness.config.clone(),
            text_input("hello child"),
            Some(SessionSource::SubAgent(SubAgentSource::ProcessSpawn {
                parent_process_id,
                depth: 1,
                agent_nickname: None,
                agent_role: Some("researcher".to_string()),
            })),
        )
        .await
        .expect("child spawn should succeed");

    let child_thread = harness
        .manager
        .get_process(child_process_id)
        .await
        .expect("child thread should be registered");
    let snapshot = child_thread.config_snapshot().await;

    let SessionSource::SubAgent(SubAgentSource::ProcessSpawn { agent_nickname, .. }) =
        snapshot.session_source
    else {
        panic!("expected thread-spawn sub-agent source");
    };
    assert_eq!(agent_nickname, Some("Atlas".to_string()));
}

#[tokio::test]
async fn resume_process_subagent_restores_stored_nickname_and_role() {
    let config = crate::config::test_config();
    let guards = Arc::new(Guards::default());
    let parent_process_id = ProcessId::new();
    let child_process_id = ProcessId::new();
    // Keep the real reservation lifecycle, but not a running child, journal,
    // model turn, metadata polling loop, or session restart.
    let mut original = guards.reserve_spawn_slot(Some(1)).unwrap();
    let nickname = original.reserve_agent_nickname(&["StoredScout"]).unwrap();
    original.commit(child_process_id);
    guards.release_spawned_thread(child_process_id);

    let mut reservation = guards.reserve_spawn_slot(Some(1)).unwrap();
    let source = restore_resume_session_source(
        &config,
        SessionSource::SubAgent(SubAgentSource::ProcessSpawn {
            parent_process_id,
            depth: 1,
            agent_nickname: None,
            agent_role: None,
        }),
        &mut reservation,
        std::future::ready((Some(nickname.clone()), Some("scout".into()))),
    )
    .await
    .expect("restore stored identity");
    assert_eq!(
        source,
        SessionSource::SubAgent(SubAgentSource::ProcessSpawn {
            parent_process_id,
            depth: 1,
            agent_nickname: Some(nickname),
            agent_role: Some("scout".into()),
        })
    );
    assert_matches!(
        guards.reserve_spawn_slot(Some(1)).err(),
        Some(ChaosErr::AgentLimitReached { max_threads: 1 })
    );
}

#[tokio::test]
async fn resume_process_subagent_uses_only_available_stored_identity() {
    let config = crate::config::test_config();
    let guards = Arc::new(Guards::default());
    let parent_process_id = ProcessId::new();
    for (nickname, role) in [
        (None, None),
        (Some("StoredScout"), None),
        (None, Some("scout")),
    ] {
        let nickname = nickname.map(str::to_string);
        let role = role.map(str::to_string);
        let mut reservation = guards.reserve_spawn_slot(Some(1)).unwrap();
        let source = restore_resume_session_source(
            &config,
            SessionSource::SubAgent(SubAgentSource::ProcessSpawn {
                parent_process_id,
                depth: 2,
                agent_nickname: Some("placeholder".into()),
                agent_role: Some("placeholder".into()),
            }),
            &mut reservation,
            std::future::ready((nickname.clone(), role.clone())),
        )
        .await
        .expect("restore available identity");
        assert_eq!(
            source,
            SessionSource::SubAgent(SubAgentSource::ProcessSpawn {
                parent_process_id,
                depth: 2,
                agent_nickname: nickname,
                agent_role: role,
            })
        );
    }
}

#[tokio::test]
async fn resume_other_session_sources_do_not_load_subagent_identity() {
    let config = crate::config::test_config();
    let guards = Arc::new(Guards::default());
    let mut reservation = guards.reserve_spawn_slot(Some(1)).unwrap();
    let source =
        restore_resume_session_source(&config, SessionSource::Exec, &mut reservation, async {
            panic!("non-process-spawn sources must not load sub-agent metadata")
        })
        .await
        .unwrap();
    assert_eq!(source, SessionSource::Exec);
}

#[test]
fn sanitize_forked_history_keeps_conversation_and_spawn_call() {
    use chaos_ipc::models::FunctionCallOutputPayload;
    use chaos_ipc::models::MessagePhase;
    use chaos_ipc::protocol::CompactedItem;
    use chaos_ipc::protocol::RolloutItem;

    let message = |role: &str, text: &str, phase: Option<MessagePhase>| {
        RolloutItem::ResponseItem(ResponseItem::Message {
            id: None,
            role: role.to_string(),
            content: vec![ContentItem::OutputText {
                text: text.to_string(),
            }],
            end_turn: None,
            phase,
        })
    };
    let function_call = |call_id: &str| {
        RolloutItem::ResponseItem(ResponseItem::FunctionCall {
            id: None,
            name: "shell".to_string(),
            namespace: None,
            arguments: "{}".to_string(),
            call_id: call_id.to_string(),
            provider_metadata: None,
        })
    };

    let mut items = vec![
        message("user", "task", None),
        message("assistant", "let me look", Some(MessagePhase::Commentary)),
        RolloutItem::ResponseItem(ResponseItem::Reasoning {
            id: "r1".to_string(),
            summary: vec![],
            content: None,
            encrypted_content: None,
        }),
        function_call("call-shell"),
        RolloutItem::ResponseItem(ResponseItem::FunctionCallOutput {
            call_id: "call-shell".to_string(),
            output: FunctionCallOutputPayload::from_text("ok".to_string()),
            tool_name: None,
        }),
        message("assistant", "done", Some(MessagePhase::FinalAnswer)),
        message("assistant", "legacy no-phase", None),
        message("user", "odd-phase user", Some(MessagePhase::Commentary)),
        RolloutItem::ResponseItem(ResponseItem::Compaction {
            encrypted_content: "opaque".to_string(),
        }),
        RolloutItem::Compacted(CompactedItem {
            message: "summary".to_string(),
            replacement_history: Vec::new(),
        }),
        function_call("call-spawn"),
    ];

    crate::minions::control::sanitize_forked_history(&mut items, "call-spawn");

    let kept: Vec<String> = items
        .iter()
        .map(|item| match item {
            RolloutItem::ResponseItem(ResponseItem::Message { role, phase, .. }) => {
                format!("{role}:{phase:?}")
            }
            RolloutItem::ResponseItem(ResponseItem::FunctionCall { call_id, .. }) => {
                format!("call:{call_id}")
            }
            RolloutItem::ResponseItem(ResponseItem::Compaction { .. }) => "compaction".to_string(),
            RolloutItem::Compacted(_) => "compacted".to_string(),
            other => format!("unexpected:{other:?}"),
        })
        .collect();
    assert_eq!(
        kept,
        vec![
            "user:None",
            "assistant:Some(FinalAnswer)",
            "assistant:None",
            "user:Some(Commentary)",
            "compaction",
            "compacted",
            "call:call-spawn",
        ]
    );
}

#[test]
fn effective_spawn_binding_resolves_qualified_selection_on_the_requested_account() {
    let verify = |requested| {
        verify_effective_spawn_binding("account-a", Some(requested), "account-a", "model-a")
    };
    verify(r#"chaos:model:["account-a","model-a"]"#).expect("same account and wire model");
    for invalid in [
        r#"chaos:model:["account-b","model-a"]"#,
        r#"chaos:model:["account-a","model-b"]"#,
        "chaos:model:invalid",
    ] {
        assert!(verify(invalid).is_err(), "accepted {invalid}");
    }
}

#[test]
fn effective_spawn_binding_mismatch_fails_closed() {
    let provider_error =
        verify_effective_spawn_binding("account-a", Some("model-a"), "account-b", "model-a")
            .expect_err("provider mismatch must fail");
    assert!(
        provider_error
            .to_string()
            .contains("requested `account-a`, effective `account-b`")
    );

    let model_error =
        verify_effective_spawn_binding("account-a", Some("model-a"), "account-a", "model-b")
            .expect_err("model mismatch must fail");
    assert!(
        model_error
            .to_string()
            .contains("requested `model-a`, effective `model-b`")
    );
}
