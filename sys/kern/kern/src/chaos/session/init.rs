use std::sync::Arc;
use std::sync::atomic::AtomicU64;

use anyhow::Context;
use async_channel::Sender;
use chaos_dtrace::Hooks;
use chaos_ipc::ProcessId;
use chaos_ipc::models::BaseInstructions;
use chaos_ipc::protocol::Event;
use chaos_ipc::protocol::EventMsg;
use chaos_ipc::protocol::InitialHistory;
use chaos_ipc::protocol::SessionSource;
use chaos_ipc::protocol::SubAgentSource;
use chaos_ipc::protocol::WarningEvent;
use chaos_mcp_runtime::manager::McpConnectionManager;
use chaos_pf::NetworkProxyAuditMetadata;
use chaos_snitch::SessionTelemetry;
use chaos_snitch::TelemetryAuthMode;
use chaos_snitch::metrics::names::THREAD_STARTED_METRIC;
use tokio::sync::Mutex;
use tokio::sync::RwLock;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;
use tracing::error;
use tracing::info_span;
use tracing::instrument;
use tracing::warn;

use crate::AuthManager;
use crate::ChaosAuth;
use crate::SandboxState;
use crate::config::Config;
use crate::config::StartedNetworkProxy;
use crate::config::resolve_web_search_mode_for_turn;
use crate::exec_policy::ExecPolicyManager;
use crate::file_watcher::FileWatcher;
use crate::git_info::get_git_repo_root;
use crate::mcp::auth::compute_auth_statuses;
use crate::minions::AgentControl;
use crate::minions::AgentStatus;
use crate::models_manager::manager::ModelsManager;
use crate::rollout::RolloutRecorder;
use crate::rollout::RolloutRecorderParams;
use crate::rollout::policy::EventPersistenceMode;
use crate::rollout::process_names;
use crate::runtime_db;
use crate::shell;
use crate::shell_environment::ShellEnvironmentActor;
use crate::shell_environment::ShellEnvironmentStartup;
use crate::state::SessionServices;
use crate::state::SessionState;
use crate::tools::network_approval::NetworkApprovalService;
use crate::tools::network_approval::build_blocked_request_observer;
use crate::tools::network_approval::build_network_policy_decider;
use crate::tools::sandboxing::ApprovalStore;

use super::Session;
use crate::chaos::INITIAL_SUBMIT_ID;
use crate::chaos::SessionConfiguration;
use crate::chaos::submission_loop;

impl Session {
    /// Builds the `x-chaos-beta-features` header value for this session.
    pub(crate) fn build_model_client_beta_features_header(_config: &Config) -> Option<String> {
        None
    }

    pub(crate) async fn start_managed_network_proxy(
        spec: &crate::config::NetworkProxySpec,
        exec_policy: &chaos_selinux::Policy,
        vfs_policy: &chaos_ipc::permissions::VfsPolicy,
        network_policy_decider: Option<Arc<dyn chaos_pf::NetworkPolicyDecider>>,
        blocked_request_observer: Option<Arc<dyn chaos_pf::BlockedRequestObserver>>,
        managed_network_requirements_enabled: bool,
        audit_metadata: NetworkProxyAuditMetadata,
    ) -> anyhow::Result<(
        StartedNetworkProxy,
        crate::protocol::SessionNetworkProxyRuntime,
    )> {
        let spec = spec
            .with_exec_policy_network_rules(exec_policy)
            .map_err(|err| {
                tracing::warn!(
                    "failed to apply execpolicy network rules to managed proxy; \
                     continuing with configured network policy: {err}"
                );
                err
            })
            .unwrap_or_else(|_| spec.clone());
        let network_proxy = spec
            .start_proxy(
                vfs_policy,
                network_policy_decider,
                blocked_request_observer,
                managed_network_requirements_enabled,
                audit_metadata,
            )
            .await
            .map_err(|err| anyhow::anyhow!("failed to start managed network proxy: {err}"))?;
        let session_network_proxy = {
            let proxy = network_proxy.proxy();
            crate::protocol::SessionNetworkProxyRuntime {
                http_addr: proxy.http_addr().to_string(),
                socks_addr: proxy.socks_addr().to_string(),
            }
        };
        Ok((network_proxy, session_network_proxy))
    }

    /// Don't expand the number of mutated arguments on config. We are in the
    /// process of getting rid of it.
    pub(crate) fn build_per_turn_config(session_configuration: &SessionConfiguration) -> Config {
        let config = session_configuration.original_config_do_not_use.clone();
        let mut per_turn_config = (*config).clone();
        per_turn_config.model = Some(session_configuration.collaboration_mode.model().to_string());
        per_turn_config.cwd = session_configuration.cwd.clone();
        per_turn_config.model_reasoning_effort =
            session_configuration.collaboration_mode.reasoning_effort();
        per_turn_config.model_reasoning_summary = session_configuration.model_reasoning_summary;
        per_turn_config.service_tier = session_configuration.service_tier;
        per_turn_config.personality = session_configuration.personality;
        per_turn_config.approvals_reviewer = session_configuration.approvals_reviewer;
        per_turn_config.mode_policy_override = Some(session_configuration.mode_policy.clone());
        let resolved_web_search_mode = resolve_web_search_mode_for_turn(
            &per_turn_config.web_search_mode,
            &session_configuration.vfs_policy,
        );
        if let Err(err) = per_turn_config
            .web_search_mode
            .set(resolved_web_search_mode)
        {
            let fallback_value = per_turn_config.web_search_mode.value();
            tracing::warn!(
                error = %err,
                ?resolved_web_search_mode,
                ?fallback_value,
                "resolved web_search_mode is disallowed by requirements; keeping constrained value"
            );
        }
        per_turn_config
    }

    pub(super) fn start_file_watcher_listener(self: &Arc<Self>) {
        let mut rx = self.services.file_watcher.subscribe();
        tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Ok(_) => continue,
                }
            }
        });
    }

    #[instrument(name = "session_init", level = "info", skip_all)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn new(
        mut session_configuration: SessionConfiguration,
        config: Arc<Config>,
        auth_manager: Arc<AuthManager>,
        models_manager: Arc<ModelsManager>,
        exec_policy: ExecPolicyManager,
        tx_event: Sender<Event>,
        agent_status: watch::Sender<AgentStatus>,
        mut initial_history: InitialHistory,
        journal_snapshot: Option<i64>,
        session_source: SessionSource,
        file_watcher: Arc<FileWatcher>,
        agent_control: AgentControl,
        invocation_parent: Option<crate::invocation::InvocationParent>,
    ) -> anyhow::Result<Arc<Self>> {
        let startup = chaos_snitch::startup::StartupTimeline::new("kernel_session");
        startup.enable_logging();
        startup.mark("session_entry");
        tracing::debug!(
            "Configuring session: model={}; provider={:?}",
            session_configuration.collaboration_mode.model(),
            session_configuration.provider
        );
        if !session_configuration.cwd.is_absolute() {
            return Err(anyhow::anyhow!(
                "cwd is not absolute: {:?}",
                session_configuration.cwd
            ));
        }

        let forked_from_id = initial_history.forked_from_id();
        if invocation_parent.is_some() && matches!(&initial_history, InitialHistory::Resumed(_)) {
            anyhow::bail!("metered descendants cannot adopt stored process history");
        }

        let (conversation_id, rollout_params) = match &initial_history {
            InitialHistory::New | InitialHistory::Forked(_) => {
                let conversation_id = ProcessId::default();
                (
                    conversation_id,
                    RolloutRecorderParams::new(
                        conversation_id,
                        forked_from_id,
                        session_source,
                        BaseInstructions {
                            text: session_configuration.base_instructions.clone(),
                        },
                        session_configuration.dynamic_tools.clone(),
                        if session_configuration.persist_extended_history {
                            EventPersistenceMode::Extended
                        } else {
                            EventPersistenceMode::Limited
                        },
                    )
                    .with_protected_context(session_configuration.protected_context.clone()),
                )
            }
            InitialHistory::Resumed(resumed_history) => (
                resumed_history.conversation_id,
                RolloutRecorderParams::resume(
                    resumed_history.conversation_id,
                    session_source,
                    if session_configuration.persist_extended_history {
                        EventPersistenceMode::Extended
                    } else {
                        EventPersistenceMode::Limited
                    },
                ),
            ),
        };
        let invocation_sink =
            match invocation_parent {
                Some(parent) => Some(parent.admit(conversation_id).await.map_err(|_| {
                    anyhow::anyhow!("provider invocation lineage admission failed")
                })?),
                None => None,
            };
        let state_builder = match &initial_history {
            InitialHistory::Resumed(resumed) => {
                crate::rollout::metadata::builder_from_items(&resumed.history)
            }
            InitialHistory::New | InitialHistory::Forked(_) => None,
        };

        let startup_probe =
            crate::machine_recovery::StartupProbe::start(&config, &session_configuration.cwd);
        let rollout_fut = async {
            if config.ephemeral {
                Ok::<_, anyhow::Error>((None, None))
            } else {
                let runtime_db_ctx = runtime_db::init(&config).await?;
                let rollout_recorder = RolloutRecorder::new(
                    &config,
                    rollout_params,
                    runtime_db_ctx.clone(),
                    state_builder.clone(),
                )
                .await?;
                Ok((Some(rollout_recorder), runtime_db_ctx))
            }
        }
        .instrument(info_span!(
            "session_init.rollout",
            otel.name = "session_init.rollout",
            session_init.ephemeral = config.ephemeral,
        ));

        let is_subagent = matches!(
            session_configuration.session_source,
            SessionSource::SubAgent(_)
        );
        let mcp_servers = config.mcp_servers.get();
        let auth_and_mcp_fut = async {
            let auth = auth_manager.auth().await;
            let auth_statuses = compute_auth_statuses(mcp_servers.iter(), &config.chaos_home).await;
            (auth, auth_statuses)
        }
        .instrument(info_span!(
            "session_init.auth_mcp",
            otel.name = "session_init.auth_mcp",
        ));

        let (rollout_recorder_and_state_db, (auth, auth_statuses)) =
            tokio::join!(rollout_fut, auth_and_mcp_fut);
        startup.mark("journal_and_auth_ready");

        let (rollout_recorder, state_db_ctx) = rollout_recorder_and_state_db.map_err(|e| {
            error!("failed to initialize rollout recorder: {e:#}");
            e
        })?;
        // Reload only after acquiring the writer lease. ACP restores conversation
        // context, never old background executors or goal recovery state.
        if session_configuration.session_source == SessionSource::Acp
            && matches!(&initial_history, InitialHistory::Resumed(_))
        {
            let restored = if rollout_recorder.is_some() {
                crate::rollout::acp::restore(&config, conversation_id, &initial_history).await
            } else {
                Err(std::io::Error::other(
                    "ACP resume requires a durable journal",
                ))
            };
            match restored {
                Ok(history) => initial_history = history,
                Err(error) => {
                    if let Some(recorder) = rollout_recorder {
                        let _ = recorder.shutdown().await;
                    }
                    return Err(error.into());
                }
            }
        }
        Arc::make_mut(&mut session_configuration.mode_registry).configure_planning(
            state_db_ctx
                .as_ref()
                .map(chaos_proc::RuntimeDbHandle::planning_capabilities)
                .unwrap_or_default(),
        );
        session_configuration.collaboration_mode = session_configuration
            .mode_registry
            .apply_mode(
                &session_configuration.mode_policy.active_mode,
                &session_configuration.collaboration_mode,
            )
            .map_err(anyhow::Error::msg)?;
        if config.unattended_recovery
            && config.model_provider.requires_managed_auth()
            && auth.is_none()
            && config.model_provider.api_key().ok().flatten().is_none()
        {
            if let Some(recorder) = rollout_recorder {
                let _ = recorder.shutdown().await;
            }
            anyhow::bail!("background recovery requires current provider credentials");
        }
        let message_history = if is_subagent {
            None
        } else {
            crate::message_history::MessageHistory::for_session(
                state_db_ctx.as_ref(),
                &config,
                &session_configuration.cwd,
                conversation_id,
            )
        };
        let (history_log_id, history_entry_count) = async {
            match &message_history {
                Some(history) => history.metadata().await,
                None => (0, 0),
            }
        }
        .instrument(info_span!(
            "session_init.history_metadata",
            otel.name = "session_init.history_metadata",
            session_init.is_subagent = is_subagent,
        ))
        .await;
        let mut post_session_configured_events = Vec::<Event>::new();
        #[cfg(target_os = "freebsd")]
        {
            let vfs = session_configuration.vfs_policy.clone();
            let network = session_configuration.socket_policy;
            let cwd = session_configuration.cwd.clone();
            let proxy = config.managed_network_requirements_enabled()
                || config.permissions.network.is_some();
            if (proxy || crate::get_platform_sandbox() == crate::exec::SandboxType::FreeBSDGulag)
                && let Err(error) = tokio::task::spawn_blocking(move || {
                    alcatraz::gulag_client::preflight(&vfs, network, &cwd, proxy)
                })
                .await?
            {
                post_session_configured_events.push(Event {
                    id: String::new(),
                    msg: EventMsg::Warning(WarningEvent {
                        message: format!(
                            "GULAG policy unavailable: {error}. \
                             Run `chaos gulag status` for details."
                        ),
                    }),
                });
            }
        }

        let auth_warning = session_configuration
            .provider
            .supports_account_auth()
            .then(|| auth_manager.refresh_failure(&config.model_provider_id))
            .flatten()
            .map(|failed| failed.message);
        for message in config
            .startup_warnings
            .iter()
            .chain(&session_configuration.protected_context_warnings)
            .chain(&auth_warning)
        {
            post_session_configured_events.push(Event {
                id: "".to_owned(),
                msg: EventMsg::Warning(WarningEvent {
                    message: message.clone(),
                }),
            });
        }

        let auth = auth.as_ref();
        let provider_owns_auth = session_configuration.provider.requires_managed_auth();
        let auth_mode = if provider_owns_auth {
            auth.map(ChaosAuth::auth_mode).map(TelemetryAuthMode::from)
        } else {
            Some(TelemetryAuthMode::ApiKey)
        };
        let originator = crate::default_client::originator().value.as_str();
        #[cfg(feature = "tui")]
        let terminal_type = chaos_sysinfo::terminal::user_agent();
        #[cfg(not(feature = "tui"))]
        let terminal_type = String::from("unknown");
        let session_model = session_configuration.collaboration_mode.model().to_string();
        let mut session_telemetry = SessionTelemetry::new(
            conversation_id,
            session_model.as_str(),
            session_model.as_str(),
            auth_mode,
            originator,
            config.otel.log_user_prompt,
            terminal_type.as_str(),
            session_configuration.session_source.clone(),
        );
        if let Some(service_name) = session_configuration.metrics_service_name.as_deref() {
            session_telemetry = session_telemetry.with_metrics_service_name(service_name);
        }
        let network_proxy_audit_metadata = NetworkProxyAuditMetadata {
            conversation_id: Some(conversation_id.to_string()),
            app_version: Some(chaos_ipc::product::CHAOS_VERSION.to_string()),
            auth_mode: auth_mode.map(|mode| mode.to_string()),
            originator: Some(originator.to_string()),
            terminal_type: Some(terminal_type),
            model: Some(session_model.clone()),
            slug: Some(session_model),
        };
        session_telemetry.counter(
            THREAD_STARTED_METRIC,
            /*inc*/ 1,
            &[(
                "is_git",
                if get_git_repo_root(&session_configuration.cwd).is_some() {
                    "true"
                } else {
                    "false"
                },
            )],
        );

        session_telemetry.conversation_starts(
            config.model_provider.name.as_str(),
            session_configuration.collaboration_mode.reasoning_effort(),
            config
                .model_reasoning_summary
                .unwrap_or(chaos_ipc::config_types::ReasoningSummary::Auto),
            config.model_context_window,
            config.model_auto_compact_token_limit,
            config.permissions.approval_policy.value(),
            config.permissions.sandbox_policy.get().clone(),
            mcp_servers.keys().map(String::as_str).collect(),
            config.active_profile.clone(),
        );

        let mut default_shell = shell::default_user_shell();
        let shell_environment_startup =
            match session_configuration.inherited_shell_environment.clone() {
                Some(environment) => ShellEnvironmentStartup::Inherited(environment),
                None => ShellEnvironmentStartup::Capture(session_configuration.cwd.clone()),
            };
        let shell_environment = ShellEnvironmentActor::spawn(
            conversation_id,
            shell_environment_startup,
            &mut default_shell,
            session_telemetry.clone(),
        );
        let process_name =
            match process_names::find_process_name_by_id(&config.storage_home, &conversation_id)
                .instrument(info_span!(
                    "session_init.process_name_lookup",
                    otel.name = "session_init.process_name_lookup",
                ))
                .await
            {
                Ok(name) => name,
                Err(err) => {
                    warn!("Failed to read session index for process name: {err}");
                    None
                }
            };
        session_configuration.process_name = process_name.clone();
        let mut state = SessionState::new(session_configuration.clone());
        state.pressure = chaos_context::pressure::Window::for_process(conversation_id);
        if let Some(probe) = startup_probe {
            state.machine_recovery.attach_startup_probe(probe);
        }
        let managed_network_requirements_enabled = config.managed_network_requirements_enabled();
        let network_approval = Arc::new(NetworkApprovalService::default());
        let network_policy_decider_session = if managed_network_requirements_enabled {
            config
                .permissions
                .network
                .as_ref()
                .map(|_| Arc::new(RwLock::new(std::sync::Weak::<Session>::new())))
        } else {
            None
        };
        let blocked_request_observer = if managed_network_requirements_enabled {
            config
                .permissions
                .network
                .as_ref()
                .map(|_| build_blocked_request_observer(Arc::clone(&network_approval)))
        } else {
            None
        };
        let network_policy_decider =
            network_policy_decider_session
                .as_ref()
                .map(|network_policy_decider_session| {
                    build_network_policy_decider(
                        Arc::clone(&network_approval),
                        Arc::clone(network_policy_decider_session),
                    )
                });
        let (network_proxy, session_network_proxy) =
            if let Some(spec) = config.permissions.network.as_ref() {
                let current_exec_policy = exec_policy.current();
                let (network_proxy, session_network_proxy) = Self::start_managed_network_proxy(
                    spec,
                    current_exec_policy.as_ref(),
                    &config.permissions.vfs_policy,
                    network_policy_decider.as_ref().map(Arc::clone),
                    blocked_request_observer.as_ref().map(Arc::clone),
                    managed_network_requirements_enabled,
                    network_proxy_audit_metadata,
                )
                .instrument(info_span!(
                    "session_init.network_proxy",
                    otel.name = "session_init.network_proxy",
                    session_init.managed_network_requirements_enabled =
                        managed_network_requirements_enabled,
                ))
                .await?;
                (Some(network_proxy), Some(session_network_proxy))
            } else {
                (None, None)
            };

        // Lifecycle hooks are loaded from the authoritative database at each event.
        let hooks = Hooks::default();

        // User scripts come from the runtime database; project scripts are
        // repository code and only run once the project is trusted.
        let user_scripts = if config.disable_user_scripts {
            Vec::new()
        } else {
            match crate::user_documents::enabled(
                &config.chaos_home,
                crate::user_documents::DocumentKind::Script,
            )
            .await
            {
                Ok(documents) => documents
                    .into_iter()
                    .map(|document| chaos_halluacinate::ScriptSource {
                        name: document.name,
                        source: document.source,
                    })
                    .collect(),
                Err(err) => {
                    tracing::warn!("stored halluacinate scripts unavailable: {err:#}");
                    Vec::new()
                }
            }
        };
        let halluacinate = match chaos_halluacinate::spawn(chaos_halluacinate::SessionInfo {
            session_id: conversation_id.to_string(),
            cwd: session_configuration.cwd.to_string_lossy().to_string(),
            provider: session_configuration.provider.name.clone(),
            user_scripts,
            project_scripts_enabled: config.active_project_trust.is_trusted(),
        }) {
            Ok(handle) => {
                // A guard script that did not load must not go unnoticed.
                for error in handle.load_errors() {
                    post_session_configured_events.push(Event {
                        id: INITIAL_SUBMIT_ID.to_owned(),
                        msg: EventMsg::Warning(WarningEvent {
                            message: format!("Lua script failed to load: {error}"),
                        }),
                    });
                }
                Some(handle)
            }
            Err(e) => {
                tracing::warn!("halluacinate engine failed to start: {e}");
                None
            }
        };

        let recall = crate::recall::for_session(config.chaos_home.clone(), &config.storage_home);
        if let Some(recall) = &recall {
            recall.warm(&config.chaos_home);
        }

        let tool_group_catalog = crate::tools::groups::build_session_catalog(recall.is_some())
            .context("failed to build tool group catalog")?;
        // Clamp harnesses already own tool gating. Starting their bridge with operational
        // groups hidden leaves clients unable to discover tools they need for the turn.
        let tool_group_state = crate::tools::groups::new_state(
            &tool_group_catalog,
            config.clamp || crate::test_support::all_tool_groups_enabled_for_tests(),
        )
        .context("failed to initialize tool groups for session")?;
        let (mcp_notification_tx, mcp_notification_rx) = async_channel::bounded(256);
        let services = SessionServices {
            editor_files: Default::default(),
            workflow_runs: chaos_synopsis::runs::RunRegistry::default(),
            external_workflow_owner: std::sync::OnceLock::new(),
            workflow_control: crate::process::workflows::WorkflowControl::default(),
            tool_scheduler: crate::tools::parallel::ToolSchedulerActor::spawn(),
            catalog: Arc::new(crate::catalog::CatalogSink::new(
                crate::catalog::Catalog::from_inventory(),
            )),
            tool_group_catalog,
            tool_group_state,
            mcp_registry: crate::mcp_registry::McpRegistryActor::spawn_for_session(
                McpConnectionManager::new_uninitialized(&config.permissions.approval_policy),
                CancellationToken::new(),
                conversation_id,
            ),
            mcp_refresh: crate::mcp_registry::McpRefreshActor::spawn(),
            mcp_logins_tried: Default::default(),
            internal_task_store: crate::internal_tasks::InternalTaskStore::default(),
            exec_manager: crate::exec::ExecProcessManager::new(
                config.background_terminal_max_timeout,
            ),
            hooks,
            rollout: Mutex::new(rollout_recorder),
            user_shell: Arc::new(default_shell),
            shell_environment,
            exec_policy,
            auth_manager: Arc::clone(&auth_manager),
            session_telemetry,
            models_manager: Arc::clone(&models_manager),
            tool_approvals: Mutex::new(ApprovalStore::default()),
            file_watcher,
            agent_control,
            network_proxy,
            network_approval: Arc::clone(&network_approval),
            runtime_db: state_db_ctx.clone(),
            message_history,
            recall,
            halluacinate,
            model_client: crate::client::ModelClient::new(
                Some(Arc::clone(&auth_manager)),
                conversation_id,
                session_configuration
                    .original_config_do_not_use
                    .model_provider_id
                    .clone(),
                session_configuration.provider.clone(),
                session_configuration.session_source.clone(),
                session_configuration.approval_policy.value(),
                config.model_verbosity,
                true,
                Self::build_model_client_beta_features_header(config.as_ref()),
                config.clamp && clamp_eligible_source(&session_configuration.session_source),
                config.clamp_settings(),
            ),
        };
        let (out_of_band_elicitation_paused, _out_of_band_elicitation_paused_rx) =
            watch::channel(false);
        let permission_actor =
            crate::chaos::permissions::PermissionActor::spawn(&session_configuration);

        #[cfg(feature = "toolchain-access")]
        let toolchain_access = if config.active_project_trust.is_trusted()
            && let Some(root) =
                crate::git_info::resolve_root_git_project_for_trust(&session_configuration.cwd)
        {
            toolchain_access::Snapshot::discover(&root).await
        } else {
            toolchain_access::Snapshot::default()
        };
        #[cfg(feature = "toolchain-access")]
        startup.mark("session_toolchain_discovery");
        #[cfg(feature = "toolchain-access")]
        tracing::debug!(
            candidates = toolchain_access
                .candidates_for(&session_configuration.cwd)
                .count(),
            "Discovered startup toolchain access candidates"
        );
        let sess = Arc::new(Session {
            #[cfg(feature = "toolchain-access")]
            toolchain_access,
            #[cfg(feature = "toolchain-access")]
            approved_toolchain_outputs: std::sync::OnceLock::new(),
            conversation_id,
            tx_event: tx_event.clone(),
            mcp_notification_tx: mcp_notification_tx.clone(),
            agent_status,
            agent_status_publication: Mutex::new(()),
            out_of_band_elicitation_paused,
            state: Mutex::new(state),
            active_turn: Mutex::new(None),
            completions: Default::default(),
            permission_actor,
            services,
            next_internal_sub_id: AtomicU64::new(0),
            host_notice: Default::default(),
        });
        if let Some(sink) = invocation_sink {
            sess.services.model_client.set_invocation_sink(sink)?;
        }
        sess.services.model_client.bind_session(&sess);
        crate::mcp_admin::follow(Arc::downgrade(&sess), config.chaos_home.clone());
        if let Some(network_policy_decider_session) = network_policy_decider_session {
            let mut guard = network_policy_decider_session.write().await;
            *guard = Arc::downgrade(&sess);
        }
        tracing::debug!(
            provider = %session_configuration.provider.name,
            model = %session_configuration.collaboration_mode.model(),
            vfs_policy = ?session_configuration.vfs_policy,
            socket_policy = ?session_configuration.socket_policy,
            approval_policy = ?session_configuration.approval_policy.value(),
            reasoning_effort = ?session_configuration.collaboration_mode.reasoning_effort(),
            cwd = %session_configuration.cwd.display(),
            "session configured",
        );

        // Validate under the writer lease before publishing any replay events.
        // A materialized prefix is sparse: its length is not the journal cursor.
        if session_configuration.session_source != SessionSource::Acp
            && let InitialHistory::Resumed(resumed) = &mut initial_history
            && sess.services.rollout.lock().await.is_some()
        {
            let current = match journal_snapshot {
                Some(next_seq) => {
                    RolloutRecorder::snapshot_is_current(
                        &config.storage_home,
                        conversation_id,
                        next_seq,
                    )
                    .await?
                }
                None => false,
            };
            if !current {
                let InitialHistory::Resumed(fresh) =
                    RolloutRecorder::get_rollout_history_for_process(
                        &config.storage_home,
                        conversation_id,
                    )
                    .await?
                else {
                    anyhow::bail!("journal reload did not return resumed history");
                };
                *resumed = fresh;
            }
        }
        let initial_messages =
            submission_loop::initial_replay_event_msgs(&initial_history, conversation_id);
        let events = std::iter::once(Event {
            id: INITIAL_SUBMIT_ID.to_owned(),
            msg: EventMsg::SessionConfigured(crate::protocol::SessionConfiguredEvent {
                session_id: conversation_id,
                forked_from_id,
                process_name: session_configuration.process_name.clone(),
                model: session_configuration.collaboration_mode.model().to_string(),
                model_provider_id: config.model_provider_id.clone(),
                service_tier: session_configuration.service_tier,
                approval_policy: session_configuration.approval_policy.value(),
                approvals_reviewer: session_configuration.approvals_reviewer,
                vfs_policy: session_configuration.vfs_policy.clone(),
                socket_policy: session_configuration.socket_policy,
                cwd: session_configuration.cwd.clone(),
                reasoning_effort: session_configuration.collaboration_mode.reasoning_effort(),
                history_log_id,
                history_entry_count,
                initial_messages,
                network_proxy: session_network_proxy,
            }),
        })
        .chain(post_session_configured_events.into_iter());
        for event in events {
            sess.send_event_raw(event).await;
        }
        sess.send_attached_plan().await?;

        if session_configuration.session_source != SessionSource::Acp
            && let InitialHistory::Resumed(resumed) = &mut initial_history
        {
            crate::goal::recover(&sess, &resumed.history)
                .await
                .map_err(anyhow::Error::msg)?;
        }
        let (mcp_replay_ready, mcp_replay_rx) = tokio::sync::oneshot::channel();
        sess.start_mcp_notification_listener(mcp_notification_rx, mcp_replay_rx);
        sess.start_file_watcher_listener();
        let sandbox_state = SandboxState {
            vfs_policy: session_configuration.vfs_policy.clone(),
            socket_policy: session_configuration.socket_policy,
            alcatraz_exe: config.alcatraz_exe.clone(),
            sandbox_cwd: session_configuration.cwd.clone(),
        };
        let mut required_mcp_servers: Vec<String> = mcp_servers
            .iter()
            .filter(|(_, server)| server.enabled && server.required)
            .map(|(name, _)| name.clone())
            .collect();
        required_mcp_servers.sort();
        let enabled_mcp_server_count = mcp_servers.values().filter(|server| server.enabled).count();
        let required_mcp_server_count = required_mcp_servers.len();
        let mcp_catalog_gate = Arc::new(crate::catalog::McpCatalogGate::staging(Arc::clone(
            &sess.services.catalog,
        )));
        let mcp_client_identities = sess
            .services
            .mcp_registry
            .client_identities_for(mcp_servers.keys().cloned());
        let (mcp_connection_manager, cancel_token) = McpConnectionManager::new(
            mcp_servers,
            &mcp_client_identities,
            auth_statuses.clone(),
            &session_configuration.approval_policy,
            sess.mcp_tx_event(),
            Some(mcp_notification_tx),
            sandbox_state,
            config.chaos_home.clone(),
            Arc::clone(&mcp_catalog_gate) as Arc<dyn chaos_traits::McpCatalogSink>,
        )
        .instrument(info_span!(
            "session_init.mcp_manager_init",
            otel.name = "session_init.mcp_manager_init",
            session_init.enabled_mcp_server_count = enabled_mcp_server_count,
            session_init.required_mcp_server_count = required_mcp_server_count,
        ))
        .await;
        startup.mark("mcp_connections_scheduled");
        if !required_mcp_servers.is_empty() {
            let failures = mcp_connection_manager
                .required_startup_failures(&required_mcp_servers)
                .instrument(info_span!(
                    "session_init.required_mcp_wait",
                    otel.name = "session_init.required_mcp_wait",
                    session_init.required_mcp_server_count = required_mcp_server_count,
                ))
                .await;
            if !failures.is_empty() {
                cancel_token.cancel();
                let shutdown_error = mcp_connection_manager.shutdown().await.err();
                let details = failures
                    .iter()
                    .map(|failure| format!("{}: {}", failure.server, failure.error))
                    .collect::<Vec<_>>()
                    .join("; ");
                let shutdown_details = shutdown_error
                    .map(|error| format!("; cleanup failed: {error:#}"))
                    .unwrap_or_default();
                return Err(anyhow::anyhow!(
                    "required MCP servers failed to initialize: {details}{shutdown_details}"
                ));
            }
        }
        let mcp_tools = mcp_connection_manager
            .list_all_tools()
            .instrument(info_span!("session_init.mcp_tools"))
            .await;
        let catalog_tools = mcp_tools
            .values()
            .map(|tool_info| {
                (
                    tool_info.server_name.clone(),
                    chaos_mcp_runtime::catalog_conv::mcp_tool_info_to_catalog_tool(tool_info),
                )
            })
            .collect();
        sess.services
            .mcp_registry
            .bootstrap(
                mcp_connection_manager,
                mcp_servers.clone(),
                cancel_token,
                mcp_catalog_gate,
                catalog_tools,
            )
            .instrument(info_span!("session_init.mcp_registry"))
            .await
            .context("failed to bootstrap MCP registry actor")?;
        let session_start_source = match &initial_history {
            InitialHistory::Resumed(_) => chaos_dtrace::SessionStartSource::Resume,
            InitialHistory::New | InitialHistory::Forked(_) => {
                chaos_dtrace::SessionStartSource::Startup
            }
        };

        if session_configuration.session_source != SessionSource::Acp
            && let InitialHistory::Resumed(resumed) = &initial_history
        {
            if config.unattended_recovery
                && let Err(error) =
                    crate::background_recovery::validate_claimed(&config, &resumed.history).await
            {
                let _ = sess.services.mcp_registry.shutdown().await;
                if let Some(recorder) = sess.services.rollout.lock().await.take() {
                    let _ = recorder.shutdown().await;
                }
                return Err(error);
            }
            sess.recover_background_tasks(&resumed.history).await;
        }
        sess.record_initial_history(initial_history)
            .instrument(info_span!("session_init.initial_history"))
            .await;
        // Restore wake dedup/delivery markers before accepting reconnect hints.
        let _ = mcp_replay_ready.send(());
        {
            let mut state = sess.state.lock().await;
            state.set_pending_session_start_source(Some(session_start_source));
        }

        // SessionConfigured precedes fallible startup (notably required MCP
        // servers). Publish only once startup succeeds, so failed spawns cannot
        // leave an unregistered child stuck in PendingInit on the parent stream.
        Box::pin(sess.publish_agent_status(None)).await;
        startup.mark("session_ready");
        Ok(sess)
    }
}

/// Session sources that may ride a clamped first-party CLI transport.
///
/// A spawned child of a clamped parent rides the same subscription transport;
/// without it the child silently falls back to the direct API and asks for an
/// API key the clamped host doesn't have. Review and compaction sub-sessions
/// stay on the direct path.
pub(crate) fn clamp_eligible_source(source: &SessionSource) -> bool {
    matches!(
        source,
        SessionSource::Cli
            | SessionSource::Exec
            | SessionSource::SubAgent(SubAgentSource::ProcessSpawn { .. })
    )
}

#[cfg(test)]
mod tests;
