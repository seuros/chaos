use crate::error::ChaosErr;
use crate::error::Result as ChaosResult;
use crate::minions::AgentStatus;
use crate::minions::guards::Guards;
use crate::minions::guards::SpawnReservation;
use crate::minions::role::DEFAULT_ROLE_NAME;
use crate::minions::role::resolve_role_config;
use crate::minions::router::ForkArgs;
use crate::minions::router::ProcessTableOp;
use crate::minions::router::ResumeArgs;
use crate::minions::router::SpawnArgs;
use crate::models_manager::catalog::ModelSelection;
use crate::process_table::NewProcess;
use crate::process_table::ProcessTableState;
use crate::rollout::RolloutRecorder;
use crate::runtime_db;
use crate::session_prefix::format_subagent_context_line;
use crate::shell_environment::ShellEnvironment;
use chaos_ipc::ProcessId;
use chaos_ipc::models::FunctionCallOutputPayload;
use chaos_ipc::models::MessagePhase;
use chaos_ipc::models::ResponseItem;
use chaos_ipc::protocol::InitialHistory;
use chaos_ipc::protocol::Op;
use chaos_ipc::protocol::RolloutItem;
use chaos_ipc::protocol::SessionSource;
use chaos_ipc::protocol::SubAgentSource;
use chaos_ipc::user_input::UserInput;
use chaos_traits::Adapter;
use serde_json::Value;
use std::future::Future;
use std::sync::Arc;
use std::sync::Weak;
use tokio::sync::oneshot;
use tokio::sync::watch;
use tracing::warn;

const FORKED_SPAWN_AGENT_OUTPUT_MESSAGE: &str = "You are the newly spawned agent. The prior \
    conversation history was forked from your parent agent. Treat the next user message as your \
    new task, and use the forked history only as background context.";

#[derive(Clone, Debug, Default)]
pub(crate) struct SpawnAgentOptions {
    pub(crate) fork_parent_spawn_call_id: Option<String>,
    pub(crate) suppress_parent_completion_notification: bool,
    pub(crate) final_output_json_schema: Option<Value>,
    pub(crate) completion_call_id: Option<String>,
    /// Explicit attachment; never inferred from a parent or forked transcript.
    pub(crate) plan: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EffectiveSpawnProvenance {
    pub(crate) account_subject: Option<String>,
    pub(crate) model_family_subject: Option<String>,
    pub(crate) effective_model: String,
    pub(crate) effective_model_provider: String,
}

#[derive(Clone, Debug)]
pub(crate) struct SpawnedAgent {
    pub(crate) process_id: ProcessId,
    pub(crate) provenance: EffectiveSpawnProvenance,
}

/// An agent that exists but has not been given its first input.
pub(crate) struct CreatedAgent {
    spawned: SpawnedAgent,
    session: Arc<crate::chaos::Session>,
    notification_source: Option<SessionSource>,
}

impl CreatedAgent {
    pub(crate) fn process_id(&self) -> ProcessId {
        self.spawned.process_id
    }
}

/// Apply only the caller's explicit attachment, after either fresh or forked
/// session creation and before the initial user turn is submitted.
async fn attach_spawn_plan(
    session: &crate::chaos::Session,
    options: &SpawnAgentOptions,
) -> ChaosResult<()> {
    if let Some(plan) = options.plan.as_deref() {
        let db = session
            .runtime_db()
            .ok_or_else(|| ChaosErr::Fatal("child planning database unavailable".into()))?;
        db.planning_attach(&session.conversation_id.to_string(), Some(plan))
            .await
            .map_err(|error| ChaosErr::Fatal(format!("child plan attachment failed: {error}")))?;
        session
            .send_attached_plan()
            .await
            .map_err(|error| ChaosErr::Fatal(format!("child plan read failed: {error}")))?;
    }
    Ok(())
}

fn verify_effective_spawn_binding(
    expected_provider: &str,
    expected_model: Option<&str>,
    effective_provider: &str,
    effective_model: &str,
) -> ChaosResult<()> {
    if effective_provider != expected_provider {
        return Err(ChaosErr::InvalidRequest(format!(
            "spawned agent provider mismatch: requested `{expected_provider}`, effective \
             `{effective_provider}`"
        )));
    }
    // Config can hold a picker ID; the child reports the account and wire slug separately.
    if let Some(expected_model) = expected_model
        && ModelSelection::resolve(expected_model, expected_provider).is_none_or(|selection| {
            selection.provider_id != effective_provider || selection.model != effective_model
        })
    {
        return Err(ChaosErr::InvalidRequest(format!(
            "spawned agent model mismatch for provider `{expected_provider}`: requested \
             `{expected_model}`, effective `{effective_model}`"
        )));
    }
    Ok(())
}

/// Strip tool traffic and interim narration from a forked child's history so it
/// starts from conversational context only. The parent's `spawn_agent` call is
/// retained: the orientation message appended afterwards is its output, and an
/// unmatched output would be dropped as an orphan during history normalization.
pub(super) fn sanitize_forked_history(items: &mut Vec<RolloutItem>, spawn_call_id: &str) {
    items.retain(|item| match item {
        RolloutItem::ResponseItem(response_item) => match response_item {
            ResponseItem::Message { role, phase, .. } => {
                role != "assistant" || !matches!(phase, Some(MessagePhase::Commentary))
            }
            ResponseItem::FunctionCall { call_id, .. } => call_id == spawn_call_id,
            // Inline compaction summaries stand in for the history they
            // replaced; dropping them would erase the parent's summarized
            // context.
            ResponseItem::Compaction { .. } => true,
            _ => false,
        },
        _ => true,
    });
}

fn agent_nickname_candidates(
    config: &crate::config::Config,
    role_name: Option<&str>,
) -> Vec<String> {
    let role_name = role_name.unwrap_or(DEFAULT_ROLE_NAME);
    let role_candidates =
        resolve_role_config(config, role_name).and_then(|role| role.nickname_candidates.clone());
    chaos_minions::nickname_candidates(role_candidates)
}

/// Restore a resumed child's identity before starting its session. Other sources
/// must not load stored sub-agent metadata.
async fn restore_resume_session_source(
    config: &crate::config::Config,
    session_source: SessionSource,
    reservation: &mut SpawnReservation,
    stored_identity: impl Future<Output = (Option<String>, Option<String>)>,
) -> ChaosResult<SessionSource> {
    let SessionSource::SubAgent(SubAgentSource::ProcessSpawn {
        parent_process_id,
        depth,
        ..
    }) = session_source
    else {
        return Ok(session_source);
    };
    // Resume callers supply placeholders; stored identity is authoritative.
    let (resumed_agent_nickname, resumed_agent_role) = stored_identity.await;
    let reserved_agent_nickname = resumed_agent_nickname
        .as_deref()
        .map(|agent_nickname| {
            let candidate_names = agent_nickname_candidates(config, resumed_agent_role.as_deref());
            let candidate_name_refs: Vec<&str> =
                candidate_names.iter().map(String::as_str).collect();
            reservation
                .reserve_agent_nickname_with_preference(&candidate_name_refs, Some(agent_nickname))
        })
        .transpose()?;
    Ok(SessionSource::SubAgent(SubAgentSource::ProcessSpawn {
        parent_process_id,
        depth,
        agent_nickname: reserved_agent_nickname,
        agent_role: resumed_agent_role,
    }))
}

/// Control-plane handle for multi-agent operations.
/// `AgentControl` is held by each session (via `SessionServices`). It provides capability to
/// spawn new agents and the inter-agent communication layer.
/// An `AgentControl` instance is shared per "user session" which means the same `AgentControl`
/// is used for every sub-agent spawned by Chaos. By doing so, we make sure the guards are
/// scoped to a user session.
#[derive(Clone)]
pub(crate) struct AgentControl {
    /// Weak handle back to the global process registry/state.
    /// This is `Weak` to avoid reference cycles and shadow persistence of the form
    /// `ProcessTableState -> Process -> Session -> SessionServices -> ProcessTableState`.
    manager: Weak<ProcessTableState>,
    /// Typed mailbox for process-table mutation ingress (spawn / resume / fork).
    router: Adapter<ProcessTableOp>,
    state: Arc<Guards>,
}

impl AgentControl {
    pub(crate) fn pending_inline_delegate(
        &self,
        parent: ProcessId,
    ) -> ChaosResult<crate::process_table::PendingAdmission> {
        self.upgrade()?.pending_admission(parent)
    }

    pub(crate) async fn register_inline_delegate(
        &self,
        parent: ProcessId,
        chaos: &crate::chaos::Chaos,
    ) -> ChaosResult<()> {
        self.upgrade()?
            .register_inline_delegate(parent, chaos)
            .await
    }

    /// Deliver an authoritative child status to its direct parent's live stream.
    /// No task or subscription outlives this call, and no parent/model-facing
    /// completion notification is involved. Production event queues are unbounded.
    pub(crate) async fn publish_child_status(
        &self,
        update: chaos_ipc::protocol::CollabAgentStatusChangedEvent,
    ) {
        let Some(state) = self.manager.upgrade() else {
            return;
        };
        let Ok(parent) = state.get_process(update.parent_process_id).await else {
            return;
        };
        if matches!(parent.agent_status().await, AgentStatus::Shutdown) {
            return;
        }
        // Send directly, bypassing rollout persistence and model-facing result
        // delivery. The update describes the child, never the parent's status.
        parent
            .chaos
            .session
            .deliver_client_event(chaos_ipc::protocol::Event {
                id: String::new(),
                msg: chaos_ipc::protocol::EventMsg::CollabAgentStatusChanged(update),
            })
            .await;
    }

    /// Construct a new `AgentControl` wired to the given state plus its
    /// process-table router adapter.
    pub(crate) fn new(manager: Weak<ProcessTableState>, router: Adapter<ProcessTableOp>) -> Self {
        Self {
            manager,
            router,
            state: Arc::default(),
        }
    }

    /// Construct a detached `AgentControl` for tests that never exercise
    /// the spawn paths. The router adapter's receiver is dropped, so any
    /// accidental mutation call surfaces as an error rather than silently
    /// succeeding.
    #[cfg(test)]
    pub(crate) fn for_tests() -> Self {
        let (router, _rx) = Adapter::<ProcessTableOp>::bounded(1);
        drop(_rx);
        Self {
            manager: Weak::new(),
            router,
            state: Arc::default(),
        }
    }

    async fn call_router(
        &self,
        trace: Option<chaos_ipc::protocol::W3cTraceContext>,
        make_op: impl FnOnce(oneshot::Sender<ChaosResult<NewProcess>>) -> ProcessTableOp,
    ) -> ChaosResult<NewProcess> {
        let (tx, rx) = oneshot::channel();
        let op = make_op(tx);
        self.router.send_traced(op, trace).await.map_err(|err| {
            ChaosErr::UnsupportedOperation(format!("process-table router unreachable: {err}"))
        })?;
        rx.await.map_err(|_| {
            ChaosErr::UnsupportedOperation("process-table router dropped reply".to_string())
        })?
    }

    /// Issue a `Drain` packet and wait for every currently-dispatched
    /// spawn / resume / fork body to complete. Scope matches
    /// `ProcessTableOp::Drain`: only the routed state mutation is
    /// awaited. Post-reply work performed by the caller after the
    /// reply lands (slot commit, process-created notification,
    /// initial `Op::UserTurn` submission, completion-watcher spawn)
    /// is *not* covered; turn-boundary handlers that need a stronger
    /// barrier must join that work separately.
    pub(crate) async fn drain(&self) -> ChaosResult<()> {
        let (tx, rx) = oneshot::channel();
        self.router
            .send_traced(
                ProcessTableOp::Drain { reply: tx },
                chaos_snitch::current_span_w3c_trace_context(),
            )
            .await
            .map_err(|err| {
                ChaosErr::UnsupportedOperation(format!("process-table router unreachable: {err}"))
            })?;
        rx.await.map_err(|_| {
            ChaosErr::UnsupportedOperation("process-table router dropped drain reply".to_string())
        })
    }

    /// Spawn a new agent thread and submit the initial prompt.
    pub(crate) async fn spawn_agent(
        &self,
        config: crate::config::Config,
        items: Vec<UserInput>,
        session_source: Option<SessionSource>,
    ) -> ChaosResult<ProcessId> {
        self.spawn_agent_with_options(config, items, session_source, SpawnAgentOptions::default())
            .await
            .map(|spawned| spawned.process_id)
    }

    pub(crate) async fn spawn_agent_with_options(
        &self,
        config: crate::config::Config,
        items: Vec<UserInput>,
        session_source: Option<SessionSource>,
        options: SpawnAgentOptions,
    ) -> ChaosResult<SpawnedAgent> {
        let created = self.create_agent(config, session_source, &options).await?;
        self.start_agent(created, items, options).await
    }

    /// Create an agent thread without submitting anything to it, so a caller can
    /// record who owns it before its first turn can report back.
    pub(crate) async fn create_agent(
        &self,
        config: crate::config::Config,
        session_source: Option<SessionSource>,
        options: &SpawnAgentOptions,
    ) -> ChaosResult<CreatedAgent> {
        let state = self.upgrade()?;
        let expected_provider = config.model_provider_id.clone();
        let expected_model = config.model.clone();
        let mut reservation = self.state.reserve_spawn_slot(config.agent_max_threads)?;
        let inherited_shell_environment = self
            .inherited_shell_environment_for_source(&state, session_source.as_ref())
            .await;
        let session_source = match session_source {
            Some(SessionSource::SubAgent(SubAgentSource::ProcessSpawn {
                parent_process_id,
                depth,
                agent_role,
                ..
            })) => {
                let candidate_names = agent_nickname_candidates(&config, agent_role.as_deref());
                let candidate_name_refs: Vec<&str> =
                    candidate_names.iter().map(String::as_str).collect();
                let agent_nickname = reservation.reserve_agent_nickname(&candidate_name_refs)?;
                Some(SessionSource::SubAgent(SubAgentSource::ProcessSpawn {
                    parent_process_id,
                    depth,
                    agent_nickname: Some(agent_nickname),
                    agent_role,
                }))
            }
            other => other,
        };
        let notification_source = session_source.clone();

        // The same `AgentControl` is sent to spawn the process.
        let new_process = match session_source {
            Some(session_source) => {
                if let Some(call_id) = options.fork_parent_spawn_call_id.as_ref() {
                    let SessionSource::SubAgent(SubAgentSource::ProcessSpawn {
                        parent_process_id,
                        ..
                    }) = session_source.clone()
                    else {
                        return Err(ChaosErr::Fatal(
                            "spawn_agent fork requires a thread-spawn session source".to_string(),
                        ));
                    };
                    let parent_thread = state.get_process(parent_process_id).await.ok();
                    if let Some(parent_thread) = parent_thread.as_ref() {
                        // `record_conversation_items` only queues rollout writes asynchronously.
                        // Flush the live parent before snapshotting history for a fork.
                        parent_thread
                            .chaos
                            .session
                            .ensure_rollout_materialized()
                            .await;
                        parent_thread.chaos.session.flush_rollout().await;
                    }
                    let mut forked_rollout_items =
                        match RolloutRecorder::get_rollout_history_for_process(
                            &config.storage_home,
                            parent_process_id,
                        )
                        .await
                        {
                            Ok(history) => history.get_rollout_items(),
                            Err(err) => {
                                let Some(parent_thread) = parent_thread.as_ref() else {
                                    return Err(err.into());
                                };
                                warn!(
                                    process_id = %parent_process_id,
                                    error = %err,
                                    "falling back to live parent history for forked spawn"
                                );
                                parent_thread
                                    .chaos
                                    .session
                                    .clone_history()
                                    .await
                                    .raw_items()
                                    .iter()
                                    .cloned()
                                    .map(RolloutItem::ResponseItem)
                                    .collect()
                            }
                        };
                    sanitize_forked_history(&mut forked_rollout_items, call_id);
                    let mut output = FunctionCallOutputPayload::from_text(
                        FORKED_SPAWN_AGENT_OUTPUT_MESSAGE.to_string(),
                    );
                    output.success = Some(true);
                    forked_rollout_items.push(RolloutItem::ResponseItem(
                        ResponseItem::FunctionCallOutput {
                            call_id: call_id.clone(),
                            output,
                            tool_name: None,
                        },
                    ));
                    let initial_history = InitialHistory::Forked(forked_rollout_items);
                    let agent_control = self.clone();
                    self.call_router(
                        chaos_snitch::current_span_w3c_trace_context(),
                        move |reply| ProcessTableOp::Fork {
                            args: Box::new(ForkArgs {
                                config,
                                initial_history,
                                agent_control,
                                session_source,
                                persist_extended_history: false,
                                inherited_shell_environment,
                            }),
                            reply,
                        },
                    )
                    .await?
                } else {
                    let agent_control = self.clone();
                    let auth_manager = Arc::clone(state.auth_manager());
                    self.call_router(
                        chaos_snitch::current_span_w3c_trace_context(),
                        move |reply| ProcessTableOp::Spawn {
                            args: Box::new(SpawnArgs {
                                config,
                                auth_manager,
                                agent_control,
                                session_source,
                                persist_extended_history: false,
                                metrics_service_name: None,
                                inherited_shell_environment,
                                parent_trace: None,
                            }),
                            reply,
                        },
                    )
                    .await?
                }
            }
            None => {
                let agent_control = self.clone();
                let auth_manager = Arc::clone(state.auth_manager());
                let session_source = state.session_source();
                self.call_router(
                    chaos_snitch::current_span_w3c_trace_context(),
                    move |reply| ProcessTableOp::Spawn {
                        args: Box::new(SpawnArgs {
                            config,
                            auth_manager,
                            agent_control,
                            session_source,
                            persist_extended_history: false,
                            metrics_service_name: None,
                            inherited_shell_environment: None,
                            parent_trace: None,
                        }),
                        reply,
                    },
                )
                .await?
            }
        };
        let process_id = new_process.process_id();
        if let Err(error) = verify_effective_spawn_binding(
            &expected_provider,
            expected_model.as_deref(),
            &new_process.session_configured.model_provider_id,
            &new_process.session_configured.model,
        ) {
            warn!(
                process_id = %process_id,
                requested_provider = %expected_provider,
                requested_model = expected_model.as_deref(),
                effective_provider = %new_process.session_configured.model_provider_id,
                effective_model = %new_process.session_configured.model,
                error = %error,
                "rejecting spawned agent with mismatched effective binding"
            );
            if let Err(shutdown_error) = state.send_op(process_id, Op::Shutdown {}).await {
                warn!(
                    process_id = %process_id,
                    error = %shutdown_error,
                    "failed to submit shutdown for rejected spawned agent"
                );
            }
            if state.remove_process(&process_id).await.is_none() {
                warn!(
                    process_id = %process_id,
                    "rejected spawned agent was already absent during cleanup"
                );
            }
            return Err(error);
        }
        let effective_turn = new_process.process.chaos.session.new_default_turn().await;
        let provenance = EffectiveSpawnProvenance {
            account_subject: state
                .auth_manager()
                .credential_subject_fingerprint_for_provider(
                    &new_process.session_configured.model_provider_id,
                    crate::review_provenance::REVIEW_ACCOUNT_SUBJECT_DOMAIN,
                )
                .map(crate::auth::CredentialSubjectFingerprint::into_string),
            model_family_subject: crate::review_provenance::model_family_subject(
                &effective_turn.model_info.model_family,
            ),
            effective_model: new_process.session_configured.model.clone(),
            effective_model_provider: new_process.session_configured.model_provider_id.clone(),
        };
        reservation.commit(process_id);

        // Notify a new process has been created. This notification will be processed by clients
        // to subscribe or drain this newly created process.
        // TODO(jif) add helper for drain
        state.notify_process_created(process_id);

        Ok(CreatedAgent {
            spawned: SpawnedAgent {
                process_id,
                provenance,
            },
            session: Arc::clone(&new_process.process.chaos.session),
            notification_source,
        })
    }

    /// Submit the initial prompt to an agent from [`Self::create_agent`].
    pub(crate) async fn start_agent(
        &self,
        created: CreatedAgent,
        items: Vec<UserInput>,
        mut options: SpawnAgentOptions,
    ) -> ChaosResult<SpawnedAgent> {
        let CreatedAgent {
            spawned,
            session,
            notification_source,
        } = created;
        let process_id = spawned.process_id;
        let final_output_json_schema = options.final_output_json_schema.take();
        let submitted = async {
            attach_spawn_plan(&session, &options).await?;
            self.send_input_with_schema(process_id, items, final_output_json_schema)
                .await
        }
        .await;
        let execution_id = match submitted {
            Ok(id) => id,
            Err(error) => {
                // Once the spawn reservation is committed, callers only learn the process ID after
                // the initial prompt is accepted. Clean up here so an input failure cannot leave an
                // unreachable child process behind.
                if !matches!(&error, ChaosErr::InternalAgentDied) {
                    let _ = self.shutdown_agent(process_id).await;
                }
                return Err(error);
            }
        };
        if !options.suppress_parent_completion_notification {
            self.maybe_start_completion_watcher(
                process_id,
                notification_source,
                options.completion_call_id.as_deref(),
                Some(&execution_id),
            )
            .await;
        }

        Ok(spawned)
    }

    /// Resume an existing agent thread from persisted journal history.
    pub(crate) async fn resume_agent_from_rollout(
        &self,
        config: crate::config::Config,
        process_id: ProcessId,
        session_source: SessionSource,
    ) -> ChaosResult<ProcessId> {
        self.resume_agent_from_rollout_with_options(
            config,
            process_id,
            session_source,
            SpawnAgentOptions::default(),
        )
        .await
    }

    pub(crate) async fn resume_agent_from_rollout_with_options(
        &self,
        config: crate::config::Config,
        process_id: ProcessId,
        session_source: SessionSource,
        _options: SpawnAgentOptions,
    ) -> ChaosResult<ProcessId> {
        let state = self.upgrade()?;
        let mut reservation = self.state.reserve_spawn_slot(config.agent_max_threads)?;
        let session_source =
            restore_resume_session_source(&config, session_source, &mut reservation, async {
                if let Some(runtime_db_ctx) = runtime_db::get_runtime_db(&config) {
                    match runtime_db_ctx.get_process(process_id).await {
                        Ok(Some(metadata)) => (metadata.agent_nickname, metadata.agent_role),
                        Ok(None) | Err(_) => (None, None),
                    }
                } else {
                    (None, None)
                }
            })
            .await?;
        let inherited_shell_environment = self
            .inherited_shell_environment_for_source(&state, Some(&session_source))
            .await;
        let agent_control = self.clone();
        let resumed_process = self
            .call_router(
                chaos_snitch::current_span_w3c_trace_context(),
                move |reply| ProcessTableOp::Resume {
                    args: Box::new(ResumeArgs {
                        config,
                        process_id,
                        agent_control,
                        session_source,
                        inherited_shell_environment,
                    }),
                    reply,
                },
            )
            .await?;
        let process_id = resumed_process.process_id();
        reservation.commit(process_id);
        // Resumed processes are re-registered in-memory and need the same listener
        // attachment path as freshly spawned processes.
        state.notify_process_created(process_id);
        // Reopening a child is not a new execution generation. Its next input
        // enrolls new work; replaying its previous final status would duplicate
        // a completion already owned by the parent.

        Ok(process_id)
    }

    /// Send rich user input items to an existing agent thread.
    pub(crate) async fn send_input(
        &self,
        agent_id: ProcessId,
        items: Vec<UserInput>,
    ) -> ChaosResult<String> {
        self.send_input_with_schema(agent_id, items, None).await
    }

    pub(crate) async fn send_supervisor_message(
        &self,
        parent_id: ProcessId,
        sender_id: ProcessId,
        items: Vec<UserInput>,
    ) -> ChaosResult<String> {
        let state = self.upgrade()?;
        let parent = state.get_process(parent_id).await?;
        let id = format!("agent-message:{}", uuid::Uuid::new_v4());
        let now = jiff::Timestamp::now().to_string();
        parent
            .chaos
            .session
            .services
            .internal_task_store
            .register(chaos_ipc::background_tasks::BackgroundTask {
                id: id.clone(),
                source: Some(chaos_ipc::background_tasks::TaskSource::AgentMessage {
                    process_id: sender_id,
                }),
                state: chaos_ipc::background_tasks::TaskState::Succeeded,
                status_message: None,
                created_at: now.clone(),
                updated_at: now,
                result: Some(serde_json::json!({ "sender_id": sender_id, "items": items })),
                origin_call_id: None,
                ready: true,
                notify: true,
                delivered: false,
                origin_turn_id: None,
                execution_id: None,
            })
            .await;
        // Contextual data never clears an interrupt or creates a fake user turn.
        Ok(id)
    }

    async fn send_input_with_schema(
        &self,
        agent_id: ProcessId,
        items: Vec<UserInput>,
        final_output_json_schema: Option<Value>,
    ) -> ChaosResult<String> {
        let state = self.upgrade()?;
        let process = state.get_process(agent_id).await?;
        let op = process.user_turn(items, final_output_json_schema).await;
        let result = state.send_op(agent_id, op).await;
        if matches!(result, Err(ChaosErr::InternalAgentDied)) {
            let _ = state.remove_process(&agent_id).await;
            self.state.release_spawned_thread(agent_id);
        }
        result
    }

    /// Interrupt the current task for an existing agent thread.
    pub(crate) async fn interrupt_agent(&self, agent_id: ProcessId) -> ChaosResult<String> {
        let state = self.upgrade()?;
        state.send_op(agent_id, Op::Interrupt).await
    }

    /// Shut down an agent and release its journal writer before removing it.
    pub(crate) async fn shutdown_agent(&self, agent_id: ProcessId) -> ChaosResult<String> {
        let state = self.upgrade()?;
        let process = state.get_process(agent_id).await?;
        let result = state.send_op(agent_id, Op::Shutdown {}).await;
        if result.is_ok() {
            process.chaos.session_loop_termination.clone().await;
        }
        let _ = state.remove_process(&agent_id).await;
        self.state.release_spawned_thread(agent_id);
        result
    }

    /// Fetch the last known status for `agent_id`, returning `NotFound` when unavailable.
    pub(crate) async fn get_status(&self, agent_id: ProcessId) -> AgentStatus {
        let Ok(state) = self.upgrade() else {
            // No agent available if upgrade fails.
            return AgentStatus::NotFound;
        };
        let Ok(thread) = state.get_process(agent_id).await else {
            return AgentStatus::NotFound;
        };
        thread.agent_status().await
    }

    pub(crate) async fn get_agent_nickname_and_role(
        &self,
        agent_id: ProcessId,
    ) -> Option<(Option<String>, Option<String>)> {
        let Ok(state) = self.upgrade() else {
            return None;
        };
        let Ok(thread) = state.get_process(agent_id).await else {
            return None;
        };
        let session_source = thread.config_snapshot().await.session_source;
        Some((
            session_source.get_nickname(),
            session_source.get_agent_role(),
        ))
    }

    pub(crate) async fn find_direct_child_by_role(
        &self,
        parent_process_id: ProcessId,
        agent_role: &str,
    ) -> ChaosResult<Option<SpawnedAgent>> {
        let state = self.upgrade()?;
        let mut matched_process_id = None;
        for process_id in state.list_process_ids().await {
            let Ok(thread) = state.get_process(process_id).await else {
                continue;
            };
            let snapshot = thread.config_snapshot().await;
            let SessionSource::SubAgent(SubAgentSource::ProcessSpawn {
                parent_process_id: candidate_parent,
                agent_role: Some(candidate_role),
                ..
            }) = snapshot.session_source
            else {
                continue;
            };
            if candidate_parent != parent_process_id || candidate_role != agent_role {
                continue;
            }
            if matched_process_id.replace(process_id).is_some() {
                return Err(ChaosErr::InvalidRequest(format!(
                    "multiple direct minions use role `{agent_role}`"
                )));
            }
        }

        let Some(process_id) = matched_process_id else {
            return Ok(None);
        };
        let provenance = self.effective_spawn_provenance(process_id).await?;
        Ok(Some(SpawnedAgent {
            process_id,
            provenance,
        }))
    }

    pub(crate) async fn effective_spawn_provenance(
        &self,
        process_id: ProcessId,
    ) -> ChaosResult<EffectiveSpawnProvenance> {
        let state = self.upgrade()?;
        let thread = state.get_process(process_id).await?;
        let snapshot = thread.config_snapshot().await;
        let effective_turn = thread.chaos.session.new_default_turn().await;
        Ok(EffectiveSpawnProvenance {
            account_subject: state
                .auth_manager()
                .credential_subject_fingerprint_for_provider(
                    &snapshot.model_provider_id,
                    crate::review_provenance::REVIEW_ACCOUNT_SUBJECT_DOMAIN,
                )
                .map(crate::auth::CredentialSubjectFingerprint::into_string),
            model_family_subject: crate::review_provenance::model_family_subject(
                &effective_turn.model_info.model_family,
            ),
            effective_model: snapshot.model,
            effective_model_provider: snapshot.model_provider_id,
        })
    }

    /// Subscribe to status updates for `agent_id`, yielding the latest value and changes.
    pub(crate) async fn subscribe_status(
        &self,
        agent_id: ProcessId,
    ) -> ChaosResult<watch::Receiver<AgentStatus>> {
        let state = self.upgrade()?;
        let thread = state.get_process(agent_id).await?;
        Ok(thread.subscribe_status())
    }

    pub(crate) async fn format_environment_context_subagents(
        &self,
        parent_process_id: ProcessId,
    ) -> String {
        let Ok(state) = self.upgrade() else {
            return String::new();
        };

        let mut agents = Vec::new();
        for process_id in state.list_process_ids().await {
            let Ok(thread) = state.get_process(process_id).await else {
                continue;
            };
            let snapshot = thread.config_snapshot().await;
            if crate::minions::is_internal_process_spawn(&snapshot.session_source) {
                continue;
            }
            let SessionSource::SubAgent(SubAgentSource::ProcessSpawn {
                parent_process_id: agent_parent_process_id,
                agent_nickname,
                ..
            }) = snapshot.session_source
            else {
                continue;
            };
            if agent_parent_process_id != parent_process_id {
                continue;
            }
            agents.push(format_subagent_context_line(
                &process_id.to_string(),
                agent_nickname.as_deref(),
            ));
        }
        agents.sort();
        agents.join("\n")
    }

    /// Starts a detached watcher for sub-agents spawned from another thread.
    ///
    /// This is only enabled for `SubAgentSource::ProcessSpawn`, where a parent thread exists and
    /// can receive completion notifications.
    async fn maybe_start_completion_watcher(
        &self,
        child_process_id: ProcessId,
        session_source: Option<SessionSource>,
        call_id: Option<&str>,
        execution_id: Option<&str>,
    ) {
        let Some(SessionSource::SubAgent(SubAgentSource::ProcessSpawn {
            parent_process_id, ..
        })) = session_source
        else {
            return;
        };
        let Ok(state) = self.upgrade() else { return };
        let Ok(parent) = state.get_process(parent_process_id).await else {
            return;
        };
        let task = crate::internal_tasks::register_agent_task(
            Arc::clone(&parent.chaos.session),
            child_process_id,
            None,
            self.get_status(child_process_id).await,
            call_id,
        )
        .await;
        parent
            .chaos
            .session
            .services
            .internal_task_store
            .correlate(&task.task_id, None, execution_id.map(str::to_owned))
            .await;
    }

    fn upgrade(&self) -> ChaosResult<Arc<ProcessTableState>> {
        self.manager
            .upgrade()
            .ok_or_else(|| ChaosErr::UnsupportedOperation("thread manager dropped".to_string()))
    }

    async fn inherited_shell_environment_for_source(
        &self,
        state: &Arc<ProcessTableState>,
        session_source: Option<&SessionSource>,
    ) -> Option<Arc<ShellEnvironment>> {
        let Some(SessionSource::SubAgent(SubAgentSource::ProcessSpawn {
            parent_process_id, ..
        })) = session_source
        else {
            return None;
        };

        let parent_thread = state.get_process(*parent_process_id).await.ok()?;
        parent_thread.chaos.session.user_shell().shell_environment()
    }
}
#[cfg(test)]
mod tests;
