use std::sync::Arc;

use async_channel::Receiver;
use async_channel::Sender;
use chaos_ipc::ProcessId;
use chaos_ipc::dynamic_tools::DynamicToolSpec;
use chaos_ipc::protocol::Event;
use chaos_ipc::protocol::SessionSource;
use chaos_ipc::protocol::SubAgentSource;
use chaos_ipc::protocol::Submission;
use chaos_ipc::protocol::W3cTraceContext;
use chaos_ipc::user_input::UserInput;
use chaos_snitch::current_span_w3c_trace_context;
use chaos_snitch::set_parent_from_w3c_trace_context;
use rama::futures::FutureExt;
use rama::futures::future::BoxFuture;
use rama::futures::future::Shared;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing::Instrument;
use tracing::info_span;
use tracing::warn;
use uuid::Uuid;

use crate::AuthManager;
use crate::config::Config;
use crate::config::ConstraintResult;
use crate::error::ChaosErr;
use crate::error::Result as ChaosResult;
use crate::exec_policy::ExecPolicyManager;
use crate::file_watcher::FileWatcher;
use crate::minions::AgentControl;
use crate::minions::AgentStatus;
use crate::models_manager::manager::ModelsManager;
use crate::process::ProcessConfigSnapshot;
use crate::rollout::map_session_init_error;
use crate::runtime_db;
use crate::shell_environment::ShellEnvironment;

use super::Session;
use super::SessionConfiguration;
use super::SessionSettingsUpdate;
use super::SteerInputError;
use super::submission_loop::submission_loop;

pub(crate) type SessionLoopTermination = Shared<BoxFuture<'static, ()>>;

/// The high-level interface to the Chaos system.
/// It operates as a queue pair where you send submissions and receive events.
pub struct Chaos {
    /// Forwarding facades must not count the same native submission twice.
    pub(crate) tracks_submissions: bool,
    pub(crate) tx_sub: Sender<Submitted>,
    pub(crate) rx_event: Receiver<Event>,
    // Last known status of the agent.
    pub(crate) agent_status: watch::Receiver<AgentStatus>,
    pub(crate) session: Arc<Session>,
    // Shared future for the background submission loop completion so multiple
    // callers can wait for shutdown.
    pub(crate) session_loop_termination: SessionLoopTermination,
}

#[derive(Debug)]
pub(crate) struct TurnAdmission {
    pub(crate) new_only: bool,
    pub(crate) config: Option<Arc<Config>>,
    pub(crate) reply: tokio::sync::oneshot::Sender<ChaosResult<crate::TurnSubmission>>,
}

#[derive(Debug)]
pub(crate) struct Submitted {
    pub(crate) sub: Submission,
    pub(crate) scope: crate::TurnScope,
    pub(crate) admission: Option<TurnAdmission>,
}

impl Submitted {
    pub(crate) fn new(op: chaos_ipc::protocol::Op, trace: Option<W3cTraceContext>) -> Self {
        Submission {
            id: Uuid::now_v7().to_string(),
            op,
            trace,
        }
        .into()
    }
}

impl From<Submission> for Submitted {
    fn from(sub: Submission) -> Self {
        Self {
            sub,
            scope: crate::TurnScope::never(),
            admission: None,
        }
    }
}

/// Wrapper returned by [`Chaos::spawn`] containing the spawned [`Chaos`],
/// the submission id for the initial `ConfigureSession` request and the
/// unique session id.
pub struct ChaosSpawnOk {
    pub chaos: Chaos,
    pub process_id: ProcessId,
}

/// Only a complete journal read can be reused after acquiring the writer lease.
/// Caller-supplied history may be truncated or synthetic even at the same length.
pub(crate) enum SpawnHistory {
    Journal(chaos_ipc::protocol::InitialHistory, i64),
    Supplied(chaos_ipc::protocol::InitialHistory),
}

impl From<chaos_ipc::protocol::InitialHistory> for SpawnHistory {
    fn from(history: chaos_ipc::protocol::InitialHistory) -> Self {
        Self::Supplied(history)
    }
}

pub(crate) struct ChaosSpawnArgs {
    pub(crate) config: Config,
    pub(crate) auth_manager: Arc<AuthManager>,
    pub(crate) models_manager: Arc<ModelsManager>,
    pub(crate) file_watcher: Arc<FileWatcher>,
    pub(crate) conversation_history: SpawnHistory,
    pub(crate) session_source: SessionSource,
    pub(crate) agent_control: AgentControl,
    pub(crate) dynamic_tools: Vec<DynamicToolSpec>,
    pub(crate) persist_extended_history: bool,
    pub(crate) metrics_service_name: Option<String>,
    pub(crate) inherited_shell_environment: Option<Arc<ShellEnvironment>>,
    pub(crate) parent_trace: Option<W3cTraceContext>,
    pub(crate) invocation_parent: Option<crate::invocation::InvocationParent>,
    pub(crate) submission_activation: Option<tokio::sync::oneshot::Receiver<()>>,
}

pub(crate) const INITIAL_SUBMIT_ID: &str = "";
pub(crate) const SUBMISSION_CHANNEL_CAPACITY: usize = 512;

impl Chaos {
    /// Spawn a new [`Chaos`] and initialize the session.
    pub(crate) fn spawn(
        args: ChaosSpawnArgs,
    ) -> std::pin::Pin<Box<dyn Future<Output = ChaosResult<ChaosSpawnOk>> + Send>> {
        Box::pin(async move {
            let parent_trace = match args.parent_trace {
                Some(trace) => {
                    if chaos_snitch::context_from_w3c_trace_context(&trace).is_some() {
                        Some(trace)
                    } else {
                        warn!("ignoring invalid thread spawn trace carrier");
                        None
                    }
                }
                None => None,
            };
            let process_spawn_span = info_span!("process_spawn", otel.name = "process_spawn");
            if let Some(trace) = parent_trace.as_ref() {
                let _ = set_parent_from_w3c_trace_context(&process_spawn_span, trace);
            }
            Self::spawn_internal(ChaosSpawnArgs {
                parent_trace,
                ..args
            })
            .instrument(process_spawn_span)
            .await
        })
    }

    async fn spawn_internal(args: ChaosSpawnArgs) -> ChaosResult<ChaosSpawnOk> {
        use crate::models_manager::manager::RefreshStrategy;

        use chaos_ipc::config_types::CollaborationMode;
        use chaos_ipc::config_types::ModeKind;
        use chaos_ipc::config_types::Settings;

        use chaos_ipc::protocol::InitialHistory;
        use tracing::error;

        let ChaosSpawnArgs {
            mut config,
            auth_manager,
            models_manager,
            file_watcher,
            conversation_history,
            session_source,
            agent_control,
            dynamic_tools,
            persist_extended_history,
            metrics_service_name,
            inherited_shell_environment,
            parent_trace: _,
            invocation_parent,
            submission_activation,
        } = args;
        let (conversation_history, journal_snapshot) = match conversation_history {
            SpawnHistory::Journal(history, next_seq) => (history, Some(next_seq)),
            SpawnHistory::Supplied(history) => (history, None),
        };
        let (tx_sub, rx_sub) = async_channel::bounded(SUBMISSION_CHANNEL_CAPACITY);
        let (tx_event, rx_event) = async_channel::unbounded();

        if let SessionSource::SubAgent(SubAgentSource::ProcessSpawn { depth, .. }) = session_source
            && depth >= config.agent_max_depth
        {
            config.minion_jobs_allowed = false;
            config.collab_enabled = false;
        }

        let user_instructions = config.user_instructions.clone();

        let exec_policy = ExecPolicyManager::load(&config.config_layer_stack, &config.chaos_home)
            .await
            .map_err(|err| ChaosErr::Fatal(format!("failed to load rules: {err}")))?
            .with_storage(&config.chaos_home, &config.cwd);

        if let Some(notice) = models_manager
            .resolve_model_selection_or_fallback(&mut config)
            .await
        {
            config.startup_warnings.push(notice);
        }
        let config = Arc::new(config);
        let auth_manager = auth_manager.for_provider(&config.model_provider_id);
        // The host's manager is bound to whichever provider it started on. A
        // process that chose another one has to resolve its model from that
        // provider's catalog, or it inherits a model name the chosen provider
        // has never heard of.
        let models_manager =
            match models_manager.is_bound_to(&config.model_provider_id, &config.model_provider) {
                true => models_manager,
                false => Arc::new(
                    models_manager
                        .rebound_to(&config.model_provider_id, config.model_provider.clone())
                        .ok_or_else(|| {
                            ChaosErr::InvalidRequest(format!(
                                "models manager cannot rebind from provider `{}` to `{}`",
                                models_manager.provider_id(),
                                config.model_provider_id
                            ))
                        })?,
                ),
            };
        let refresh_strategy = match session_source {
            SessionSource::SubAgent(_) => RefreshStrategy::Offline,
            _ => RefreshStrategy::OnlineIfUncached,
        };
        if config.model.is_none() || !matches!(refresh_strategy, RefreshStrategy::Offline) {
            let _ = models_manager.list_models(refresh_strategy).await;
        }
        let model = models_manager
            .get_default_model(&config.model, refresh_strategy)
            .await;

        // Overrides win over the recorded snapshot. New sessions and imported
        // transcripts without a snapshot use the selected model's instructions.
        let model_info = models_manager.get_model_info(model.as_str(), &config).await;
        let base_instructions = config
            .base_instructions
            .as_ref()
            .or_else(|| conversation_history.base_instructions().map(|s| &s.text))
            .cloned()
            .unwrap_or_else(|| model_info.get_model_instructions(config.personality));

        // The protected context is read once per session, when it is
        // created. A resumed or forked session keeps the snapshot recorded in
        // its meta, so edits to the files after the session started never
        // change what it carries. Fresh sub-agents do not read the operator's files.
        let (protected_context, protected_context_warnings) = match &conversation_history {
            InitialHistory::Resumed(_) | InitialHistory::Forked(_) => {
                (conversation_history.get_protected_context(), Vec::new())
            }
            InitialHistory::New if matches!(session_source, SessionSource::SubAgent(_)) => {
                (None, Vec::new())
            }
            InitialHistory::New => crate::protected_context::load(&config).await?,
        };

        // Respect process-start tools. When missing (resumed/forked processes), read from the db
        // first, then fall back to rollout-file tools.
        let persisted_tools = if dynamic_tools.is_empty() {
            let process_id = match &conversation_history {
                InitialHistory::Resumed(resumed) => Some(resumed.conversation_id),
                InitialHistory::Forked(_) => conversation_history.forked_from_id(),
                InitialHistory::New => None,
            };
            match process_id {
                Some(process_id) => {
                    let runtime_db_ctx = runtime_db::get_runtime_db(&config);
                    runtime_db::get_dynamic_tools(
                        runtime_db_ctx.as_ref(),
                        process_id,
                        "codex_spawn",
                    )
                    .await
                }
                None => None,
            }
        } else {
            None
        };
        let reconnect_title_history = match &conversation_history {
            InitialHistory::Resumed(history) => Some(history.history.clone()),
            InitialHistory::New | InitialHistory::Forked(_) => None,
        };
        let dynamic_tools = if dynamic_tools.is_empty() {
            persisted_tools
                .or_else(|| conversation_history.get_dynamic_tools())
                .unwrap_or_default()
        } else {
            dynamic_tools
        };

        // TODO (aibrahim): Consolidate config.model and config.model_reasoning_effort into config.collaboration_mode
        // to avoid extracting these fields separately and constructing CollaborationMode here.
        let base_collaboration_mode = CollaborationMode {
            mode: ModeKind::Default,
            settings: Settings {
                model: model.clone(),
                reasoning_effort: config.model_reasoning_effort,
                developer_instructions: None,
            },
        };
        let mut collaboration_modes_config = models_manager.collaboration_modes_config();
        // A sub-agent is never offered `request_user_input`, whoever watches
        // its parent, so its modes must not recommend the tool either.
        collaboration_modes_config.request_user_input &=
            !matches!(session_source, SessionSource::SubAgent(_));
        let mode_registry = Arc::new(
            crate::modes::ModeRegistry::load(&config.chaos_home, collaboration_modes_config)
                .await
                .map_err(|err| ChaosErr::InvalidRequest(err.to_string()))?,
        );
        let mode_policy = config
            .mode_policy_override
            .clone()
            .unwrap_or_else(|| crate::modes::ModePolicy::root(&mode_registry));
        mode_policy
            .validate(&mode_registry)
            .map_err(ChaosErr::InvalidRequest)?;
        let collaboration_mode = mode_registry
            .apply_mode(&mode_policy.active_mode, &base_collaboration_mode)
            .map_err(ChaosErr::InvalidRequest)?;
        let session_configuration = SessionConfiguration {
            provider: config.model_provider.clone(),
            collaboration_mode,
            mode_registry,
            mode_policy,
            mode_base_reasoning_effort: config.model_reasoning_effort,
            model_reasoning_summary: config.model_reasoning_summary,
            service_tier: config.service_tier,
            developer_instructions: config.developer_instructions.clone(),
            user_instructions,
            personality: config.personality,
            base_instructions,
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
            metrics_service_name,
            app_server_client_name: None,
            session_source,
            dynamic_tools,
            persist_extended_history,
            inherited_shell_environment,
            protected_context,
            protected_context_warnings,
        };

        // Generate a unique ID for the lifetime of this Chaos session.
        let session_source_clone = session_configuration.session_source.clone();
        let (agent_status_tx, agent_status_rx) = watch::channel(AgentStatus::PendingInit);

        let session = Session::new(
            session_configuration,
            config.clone(),
            auth_manager.clone(),
            models_manager.clone(),
            exec_policy,
            tx_event.clone(),
            agent_status_tx.clone(),
            conversation_history,
            journal_snapshot,
            session_source_clone,
            file_watcher,
            agent_control,
            invocation_parent,
        )
        .await
        .map_err(|e| {
            error!("Failed to create session: {e:#}");
            map_session_init_error(&e, &config.chaos_home)
        })?;
        let process_id = session.conversation_id;

        // This task will run until Op::Shutdown is received.
        let session_for_loop = Arc::clone(&session);
        let session_loop_handle = tokio::spawn(async move {
            if let Some(activation) = submission_activation
                && activation.await.is_err()
            {
                super::submission_loop::handlers::shutdown(
                    &session_for_loop,
                    "descendant-not-activated".into(),
                )
                .await;
                session_for_loop
                    .services
                    .model_client
                    .clear_pending_submissions();
                return;
            }
            submission_loop(session_for_loop, config, rx_sub)
                .instrument(info_span!("session_loop", process_id = %process_id))
                .await;
        });
        if let Some(history) = reconnect_title_history {
            super::title_reflex::review_title_after_reconnect(Arc::clone(&session), history).await;
        }
        let chaos = Chaos {
            tracks_submissions: true,
            tx_sub,
            rx_event,
            agent_status: agent_status_rx,
            session,
            session_loop_termination: session_loop_termination_from_handle(session_loop_handle),
        };

        Ok(ChaosSpawnOk { chaos, process_id })
    }

    /// Submit the `op` wrapped in a `Submission` with a unique ID.
    pub async fn submit(&self, op: chaos_ipc::protocol::Op) -> ChaosResult<String> {
        self.submit_with_trace(op, /*trace*/ None).await
    }

    pub async fn submit_with_trace(
        &self,
        op: chaos_ipc::protocol::Op,
        trace: Option<W3cTraceContext>,
    ) -> ChaosResult<String> {
        let submitted = Submitted::new(op, trace);
        let id = submitted.sub.id.clone();
        self.submit_scoped(submitted).await?;
        Ok(id)
    }

    /// Use sparingly: prefer `submit()` so Chaos is responsible for generating
    /// unique IDs for each submission.
    pub async fn submit_with_id(&self, sub: Submission) -> ChaosResult<()> {
        self.submit_scoped(sub.into()).await
    }

    pub(crate) async fn submit_scoped(&self, mut submitted: Submitted) -> ChaosResult<()> {
        let sub = &mut submitted.sub;
        if sub.trace.is_none() {
            sub.trace = current_span_w3c_trace_context();
        }
        let reserved = self.tracks_submissions
            && self
                .session
                .services
                .model_client
                .reserve_submission(&sub.op)?;
        if self.tx_sub.send(submitted).await.is_err() {
            if reserved {
                self.session.services.model_client.release_submission();
            }
            return Err(ChaosErr::InternalAgentDied);
        }
        Ok(())
    }

    pub async fn shutdown_and_wait(&self) -> ChaosResult<()> {
        let session_loop_termination = self.session_loop_termination.clone();
        match self.submit(chaos_ipc::protocol::Op::Shutdown).await {
            Ok(_) => {}
            Err(ChaosErr::InternalAgentDied) => {}
            Err(err) => return Err(err),
        }
        session_loop_termination.await;
        Ok(())
    }

    pub async fn next_event(&self) -> ChaosResult<Event> {
        let event = self
            .rx_event
            .recv()
            .await
            .map_err(|_| ChaosErr::InternalAgentDied)?;
        Ok(event)
    }

    pub async fn steer_input(
        &self,
        input: Vec<UserInput>,
        expected_turn_id: Option<&str>,
    ) -> Result<String, SteerInputError> {
        self.session.steer_input(input, expected_turn_id).await
    }

    /// Replace (Some) or withdraw (None) the host notice for this session.
    pub fn set_host_notice(&self, notice: Option<crate::host_notice::HostNotice>) {
        self.session.host_notice.set(notice);
    }

    /// Offer a host notice from a retryable request (see `HostNoticeSlot::post`).
    pub fn post_host_notice(&self, notice: crate::host_notice::HostNotice) -> bool {
        self.session.host_notice.post(notice)
    }

    /// Withdraw the pending host notice, optionally only if it has this id.
    pub fn withdraw_host_notice(&self, id: Option<&str>) -> bool {
        self.session.host_notice.withdraw(id)
    }

    pub(crate) async fn set_app_server_client_name(
        &self,
        app_server_client_name: Option<String>,
    ) -> ConstraintResult<()> {
        self.session
            .update_settings(SessionSettingsUpdate {
                app_server_client_name,
                ..Default::default()
            })
            .await
    }

    pub(crate) async fn agent_status(&self) -> AgentStatus {
        self.agent_status.borrow().clone()
    }

    pub(crate) async fn process_config_snapshot(&self) -> ProcessConfigSnapshot {
        let state = self.session.state.lock().await;
        state.session_configuration.process_config_snapshot()
    }

    pub(crate) async fn user_turn(
        &self,
        items: Vec<UserInput>,
        final_output_json_schema: Option<serde_json::Value>,
    ) -> chaos_ipc::protocol::Op {
        let state = self.session.state.lock().await;
        state
            .session_configuration
            .user_turn(items, final_output_json_schema)
    }

    pub(crate) fn runtime_db(&self) -> Option<runtime_db::RuntimeDbHandle> {
        self.session.runtime_db()
    }
}

#[cfg(test)]
pub(crate) fn completed_session_loop_termination() -> SessionLoopTermination {
    futures::future::ready(()).boxed().shared()
}

pub(crate) fn session_loop_termination_from_handle(
    handle: JoinHandle<()>,
) -> SessionLoopTermination {
    async move {
        let _ = handle.await;
    }
    .boxed()
    .shared()
}
