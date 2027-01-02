use std::sync::Arc;

use async_channel::Receiver;
use chaos_ipc::ProcessId;
use chaos_ipc::protocol::ErrorEvent;
use chaos_ipc::protocol::Event;
use chaos_ipc::protocol::EventMsg;
use chaos_ipc::protocol::ItemCompletedEvent;
use chaos_ipc::protocol::RolloutItem;
use chaos_ipc::protocol::Submission;
use chaos_ipc::protocol::WarningEvent;

#[cfg(feature = "toolchain-access")]
async fn startup_toolchain_prompt(
    session: &Session,
    config: &Config,
) -> Option<(
    chaos_ipc::mcp::RequestId,
    tokio::time::Instant,
    Vec<std::path::PathBuf>,
)> {
    use crate::protocol::ApprovalPolicy;
    use chaos_ipc::approvals::{ElicitationRequest, ElicitationRequestEvent};
    if !match config.permissions.approval_policy.value() {
        ApprovalPolicy::Interactive | ApprovalPolicy::Supervised => true,
        ApprovalPolicy::Granular(policy) => policy.allows_sandbox_approval(),
        _ => false,
    } {
        return None;
    }
    let policy = &config.permissions.vfs_policy;
    let mut paths = Vec::new();
    let mut message = String::from("Allow these tool output directories for this session?");
    for candidate in session.toolchain_access.candidates_for(&config.cwd) {
        if policy.with_tool_output_write(&candidate.directory, &config.cwd) != *policy
            && !paths.contains(&candidate.directory)
        {
            message.push_str(&format!(
                "\n- {:?}: {:?}",
                candidate.tool, candidate.directory
            ));
            paths.push(candidate.directory.clone());
        }
    }
    if paths.is_empty() {
        return None;
    }
    let id = chaos_ipc::mcp::RequestId::String(format!("toolchain-{}", session.conversation_id));
    session
        .send_event_raw(Event {
            id: String::new(),
            msg: EventMsg::ElicitationRequest(ElicitationRequestEvent {
                turn_id: None,
                server_name: "toolchain-access".into(),
                id: id.clone(),
                request: ElicitationRequest::Form {
                    meta: None,
                    message,
                    requested_schema: serde_json::json!({
                        "type": "object",
                        "properties": {"approve": {"type": "boolean", "default": false}},
                        "required": ["approve"]
                    }),
                },
            }),
        })
        .await;
    Some((
        id,
        tokio::time::Instant::now() + std::time::Duration::from_secs(60),
        paths,
    ))
}
use tracing::Instrument;
use tracing::debug;
use tracing::warn;

use crate::config::Config;
use crate::error::ChaosErr;
use crate::parse_turn_item;
use crate::protocol::Op;
use crate::rollout::recorder::JournalWriterStatus;
use crate::tools::spec::ToolsConfig;
use crate::tools::spec::ToolsConfigParams;

use super::Session;
use super::SessionSettingsUpdate;
use super::Submitted;
use super::TurnContext;

pub(crate) mod handlers;

#[cfg(test)]
mod journal_recovery_tests;

#[cfg(test)]
mod model_listing_tests;

pub(crate) fn initial_replay_event_msgs(
    initial_history: &chaos_ipc::protocol::InitialHistory,
    process_id: ProcessId,
) -> Option<Vec<EventMsg>> {
    let mut events = Vec::new();
    for item in initial_history.get_rollout_items() {
        match item {
            RolloutItem::EventMsg(event) => events.push(event),
            RolloutItem::ResponseItem(response_item) => {
                if let Some(item) = parse_turn_item(&response_item) {
                    events.push(EventMsg::ItemCompleted(ItemCompletedEvent {
                        process_id,
                        turn_id: String::new(),
                        item,
                    }));
                }
            }
            RolloutItem::SessionMeta(_)
            | RolloutItem::TurnContext(_)
            | RolloutItem::BackgroundTask(_)
            | RolloutItem::GoalCheckpoint(_)
            | RolloutItem::ObservedModelContextWindow(_)
            | RolloutItem::CompactionControl(_)
            | RolloutItem::Compacted(_) => {}
        }
    }

    if events.is_empty() {
        None
    } else {
        Some(events)
    }
}

pub(crate) async fn submission_loop(
    sess: Arc<Session>,
    config: Arc<Config>,
    rx_sub: Receiver<Submitted>,
) {
    // To break out of this loop, send Op::Shutdown.
    sess.start_machine_recovery_monitor();
    let mut maintenance = tokio::time::interval(std::time::Duration::from_secs(10));
    maintenance.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut writer_status = sess
        .services
        .rollout
        .lock()
        .await
        .as_ref()
        .map(crate::rollout::RolloutRecorder::writer_status)
        .unwrap_or_else(|| tokio::sync::watch::channel(JournalWriterStatus::Ready).1);
    writer_status.mark_changed();
    let mut status_open = true;
    #[cfg(feature = "toolchain-access")]
    let mut toolchain_prompt = startup_toolchain_prompt(&sess, &config).await;
    let mut journal_paused = false;
    let mut interrupted_turn = None;
    loop {
        let Submitted {
            sub,
            scope,
            admission,
        } = tokio::select! {
            biased;
            changed = writer_status.changed(), if status_open => {
                status_open = changed.is_ok();
                let status = *writer_status.borrow_and_update();
                let was_paused = journal_paused;
                journal_paused = status != JournalWriterStatus::Ready;
                if journal_paused {
                    sess.services.internal_task_store.set_blocked(Some(
                        "background journal unavailable: lease unconfirmed".into()
                    )).await;
                    if !was_paused {
                        interrupted_turn = pause_for_journal_recovery(&sess).await;
                    }
                    if status == JournalWriterStatus::Fenced
                        && let Some(turn) = interrupted_turn.take()
                    {
                        turn.cancel(&sess, chaos_ipc::protocol::TurnAbortReason::Replaced).await;
                    }
                } else if was_paused {
                    match sess.checkpoint_background_tasks().await {
                        Ok(()) => sess.services.internal_task_store.clear_journal_block().await,
                        Err(error) => {
                            warn!(%error, "journal recovery checkpoint deferred");
                            journal_paused = true;
                            continue;
                        }
                    }
                } else {
                    continue;
                }
                let message = match status {
                    JournalWriterStatus::Ready if interrupted_turn.is_some() =>
                        "Journal recovered. Resuming the interrupted turn.",
                    JournalWriterStatus::Ready => "Journal recovered.",
                    JournalWriterStatus::Recovering =>
                        "Journal lease unavailable. Paused; retrying.",
                    JournalWriterStatus::Fenced =>
                        "Journal conflict. Paused; close other writers and resume.",
                };
                sess.send_event_raw(Event {
                    id: "journal-ownership".into(),
                    msg: EventMsg::Warning(WarningEvent { message: message.into() }),
                }).await;
                if !journal_paused
                    && let Some(context) = interrupted_turn.take()
                {
                    resume_after_journal_recovery(&sess, context).await;
                }
                continue;
            },
            sub = rx_sub.recv() => match sub {
                Ok(submitted) => submitted,
                Err(_) => {
                    if let Some(turn) = interrupted_turn.take() {
                        turn.cancel(&sess, chaos_ipc::protocol::TurnAbortReason::Interrupted)
                            .await;
                    }
                    // Dropping the last client is also a process exit. Session
                    // tasks can retain the recorder, so dropping `sess` alone
                    // does not stop lease heartbeats or release ownership.
                    handlers::shutdown(&sess, "client-disconnected".into()).await;
                    break;
                },
            },
            admission = sess.services.workflow_control.recv(),
                if !sess.services.workflow_control.is_closed() => {
                if let Ok(admission) = admission {
                    sess.finalize_finished_tasks().await;
                    admission.admit(&sess, journal_paused).await;
                }
                continue;
            },
            _ = sess.completions.changed.notified() => {
                sess.finalize_finished_tasks().await;
                if !journal_paused {
                    sess.admit_completion_turn_with_input(Some(&rx_sub)).await;
                }
                continue;
            },
            _ = sess.services.internal_task_store.changed.notified() => {
                if let Err(error) = sess.checkpoint_background_tasks().await {
                    warn!(%error, "background lifecycle checkpoint deferred");
                }
                if !journal_paused {
                    sess.admit_completion_turn_with_input(Some(&rx_sub)).await;
                }
                continue;
            },
            _ = maintenance.tick() => {
                sess.services.workflow_runs.collect_expired();
                if journal_paused && *writer_status.borrow() == JournalWriterStatus::Ready {
                    writer_status.mark_changed();
                }
                if let Err(error) = sess.checkpoint_background_tasks().await {
                    warn!(%error, "background lifecycle maintenance deferred");
                }
                if !journal_paused {
                    sess.admit_completion_turn_with_input(Some(&rx_sub)).await;
                }
                continue;
            },
        };
        let _pending_submission = sess.services.model_client.dispatch_submission(&sub.op);
        if journal_paused
            && matches!(
                &sub.op,
                Op::UserTurn { .. }
                    | Op::Compact
                    | Op::Review { .. }
                    | Op::ProcessRollback { .. }
                    | Op::RunUserShellCommand { .. }
            )
        {
            let message = "Journal unavailable. Retry after recovery.".to_string();
            if let Some(request) = admission {
                let _ = request.reply.send(Err(ChaosErr::InvalidRequest(message)));
                continue;
            }
            sess.send_event_raw(Event {
                id: sub.id,
                msg: EventMsg::Error(ErrorEvent {
                    message,
                    chaos_error_info: None,
                }),
            })
            .await;
            continue;
        }
        // Owner input wins over background admission, but must see completed
        // foreground work as idle rather than steering into a finished future.
        sess.finalize_finished_tasks().await;
        let admission = match admission {
            Some(request) if request.reply.is_closed() => continue,
            Some(request) if request.new_only && sess.has_steerable_or_waiting_turn().await => {
                let _ = request.reply.send(Err(ChaosErr::InvalidRequest(
                    "a turn is already running; this input needs a new turn".into(),
                )));
                continue;
            }
            request => request,
        };
        // Never change the startup grant set after work has been admitted.
        #[cfg(feature = "toolchain-access")]
        if matches!(
            &sub.op,
            Op::UserTurn { .. } | Op::RunUserShellCommand { .. } | Op::Review { .. } | Op::Compact
        ) {
            toolchain_prompt = None;
        }
        if matches!(
            &sub.op,
            Op::Interrupt
                | Op::Shutdown
                | Op::UserTurn { .. }
                | Op::Compact
                | Op::Review { .. }
                | Op::ProcessRollback { .. }
                | Op::RunUserShellCommand { .. }
        ) {
            sess.cancel_machine_recovery_wait().await;
        }
        debug!(?sub, "Submission");
        let dispatch_span = submission_dispatch_span(&sub);
        let should_exit = async {
            match sub.op {
                Op::Interrupt => {
                    if let Some(turn) = interrupted_turn.take() {
                        turn.cancel(&sess, chaos_ipc::protocol::TurnAbortReason::Interrupted)
                            .await;
                    }
                    handlers::interrupt(&sess).await;
                    false
                }
                Op::CleanBackgroundTerminals => {
                    handlers::clean_background_terminals(&sess).await;
                    false
                }
                Op::OverrideTurnContext {
                    cwd,
                    approval_policy,
                    approvals_reviewer,
                    sandbox_policy,
                    model,
                    effort,
                    summary,
                    service_tier,
                    collaboration_mode,
                    personality,
                } => {
                    let collaboration_mode = if let Some(collab_mode) = collaboration_mode {
                        collab_mode
                    } else {
                        let state = sess.state.lock().await;
                        state.session_configuration.collaboration_mode.with_updates(
                            model.clone(),
                            effort,
                            /*developer_instructions*/ None,
                        )
                    };
                    // Forward model changes to a persistent clamp subprocess, if any.
                    if sess.services.model_client.is_clamped()
                        && let Some(ref model_slug) = model
                        && let Err(e) = sess.services.model_client.set_clamp_model(model_slug).await
                    {
                        warn!("failed to set clamped model: {e}");
                    }
                    handlers::override_turn_context(
                        &sess,
                        sub.id.clone(),
                        SessionSettingsUpdate {
                            cwd,
                            approval_policy,
                            approvals_reviewer,
                            sandbox_policy,
                            collaboration_mode: Some(collaboration_mode),
                            reasoning_summary: summary,
                            service_tier,
                            personality,
                            ..Default::default()
                        },
                    )
                    .await;
                    false
                }
                Op::UpdatePermissions {
                    scope,
                    expected_revision,
                    approval_policy,
                    sandbox_policy,
                    grants,
                } => {
                    handlers::update_permissions(
                        &sess,
                        sub.id.clone(),
                        scope,
                        expected_revision,
                        approval_policy,
                        sandbox_policy,
                        grants,
                    )
                    .await;
                    false
                }
                Op::SetDynamicParentEffort { enabled } => {
                    handlers::set_dynamic_parent_effort(&sess, sub.id.clone(), enabled).await;
                    false
                }
                Op::SetClamped { enabled, backend } => {
                    sess.services
                        .model_client
                        .set_clamped(enabled, backend)
                        .await;
                    let mode = if enabled {
                        format!(
                            "clamped ({})",
                            sess.services.model_client.clamp_backend().display_name()
                        )
                    } else {
                        "direct API".to_string()
                    };
                    sess.send_event_raw(Event {
                        id: sub.id.clone(),
                        msg: EventMsg::AgentMessage(chaos_ipc::protocol::AgentMessageEvent {
                            message: format!("Transport switched to {mode}."),
                            phase: None,
                        }),
                    })
                    .await;
                    false
                }
                op @ Op::UserTurn { .. } => {
                    let (reply, config) = match admission {
                        Some(request) => (Some((request.reply, sub.id.clone())), request.config),
                        None => (None, None),
                    };
                    let result = handlers::user_turn(&sess, sub.id, op, scope, config).await;
                    if let Some((reply, id)) = reply {
                        let result = match result {
                            Ok(steered) => {
                                let (turn, recovery) =
                                    crate::TurnSubmission::new(steered.unwrap_or(id));
                                sess.track_recovery(&turn.id, recovery).await;
                                Ok(turn)
                            }
                            Err(err) => Err(err),
                        };
                        if let Err(Ok(_)) = reply.send(result) {
                            handlers::interrupt(&sess).await;
                        }
                    }
                    false
                }
                Op::ExecApproval {
                    id: approval_id,
                    turn_id,
                    decision,
                } => {
                    handlers::exec_approval(&sess, approval_id, turn_id, decision).await;
                    false
                }
                Op::PatchApproval { id, decision } => {
                    handlers::patch_approval(&sess, id, decision).await;
                    false
                }
                Op::UserInputAnswer {
                    id,
                    call_id,
                    response,
                } => {
                    handlers::request_user_input_response(&sess, id, call_id, response).await;
                    false
                }
                Op::RequestPermissionsResponse { id, response } => {
                    handlers::request_permissions_response(&sess, id, response).await;
                    false
                }
                Op::DynamicToolResponse { id, response } => {
                    handlers::dynamic_tool_response(&sess, id, response).await;
                    false
                }
                Op::AddToHistory { text } => {
                    handlers::add_to_history(&sess, text);
                    false
                }
                Op::GetHistoryEntryRequest { offset, log_id } => {
                    handlers::get_history_entry_request(&sess, sub.id.clone(), offset, log_id);
                    false
                }
                Op::ListMcpTools => {
                    handlers::list_mcp_tools(&sess, sub.id.clone()).await;
                    false
                }
                Op::ListAllTools => {
                    handlers::list_all_tools(&sess, sub.id.clone()).await;
                    false
                }
                Op::ListModels => {
                    handlers::list_models(&sess, sub.id.clone()).await;
                    false
                }
                Op::RefreshMcpServers { config } => {
                    handlers::refresh_mcp_servers(&sess, sub.id.clone(), config).await;
                    false
                }
                Op::ResetMcpServer { name } => {
                    handlers::reset_mcp_server(&sess, sub.id.clone(), name).await;
                    false
                }
                Op::ReloadUserConfig => {
                    handlers::reload_user_config(&sess).await;
                    false
                }
                Op::ListCustomPrompts => {
                    handlers::list_custom_prompts(&sess, sub.id.clone()).await;
                    false
                }
                Op::Compact => {
                    handlers::compact(&sess, sub.id.clone()).await;
                    false
                }
                Op::DropMemories | Op::UpdateMemories => {
                    // Memory subsystem evicted — these ops are now no-ops.
                    false
                }
                Op::ProcessRollback { num_turns } => {
                    handlers::process_rollback(&sess, sub.id.clone(), num_turns).await;
                    false
                }
                Op::SetProcessName { name } => {
                    handlers::set_process_name(&sess, sub.id.clone(), name).await;
                    false
                }
                Op::RunUserShellCommand { command } => {
                    handlers::run_user_shell_command(&sess, sub.id.clone(), command).await;
                    false
                }
                Op::ResolveElicitation {
                    server_name,
                    request_id,
                    decision,
                    content,
                    meta,
                } => {
                    #[cfg(feature = "toolchain-access")]
                    if server_name == "toolchain-access"
                        && toolchain_prompt
                            .as_ref()
                            .is_some_and(|(id, _, _)| id == &request_id)
                    {
                        if let Some((_, deadline, paths)) = toolchain_prompt.take()
                            && tokio::time::Instant::now() < deadline
                            && matches!(decision, chaos_ipc::approvals::ElicitationAction::Accept)
                            && content
                                .as_ref()
                                .and_then(|value| value.get("approve"))
                                .and_then(serde_json::Value::as_bool)
                                == Some(true)
                        {
                            let _ = sess.approved_toolchain_outputs.set(paths);
                        }
                        return false;
                    }
                    handlers::resolve_elicitation(
                        &sess,
                        server_name,
                        request_id,
                        decision,
                        content,
                        meta,
                    )
                    .await;
                    false
                }
                Op::Shutdown => {
                    if let Some(turn) = interrupted_turn.take() {
                        turn.cancel(&sess, chaos_ipc::protocol::TurnAbortReason::Interrupted)
                            .await;
                    }
                    handlers::shutdown(&sess, sub.id.clone()).await
                }
                Op::Review { review_request } => {
                    handlers::review(&sess, &config, sub.id.clone(), review_request).await;
                    false
                }
                _ => false, // Ignore unknown ops; enum is non_exhaustive to allow extensions.
            }
        }
        .instrument(dispatch_span)
        .await;
        if should_exit {
            break;
        }
    }

    debug!("Agent loop exited");
    sess.services.model_client.clear_pending_submissions();
}

pub(crate) struct JournalContinuation {
    id: String,
    recovery: Vec<tokio::sync::oneshot::Sender<crate::TurnSubmission>>,
    context: Arc<TurnContext>,
    input: Vec<chaos_ipc::user_input::UserInput>,
    pending: Vec<chaos_ipc::models::ResponseInputItem>,
    owner_waiting: bool,
}

impl JournalContinuation {
    pub(crate) async fn cancel(self, sess: &Session, reason: chaos_ipc::protocol::TurnAbortReason) {
        if self.owner_waiting {
            sess.abort_waiting_turn(
                crate::state::WaitingTurn {
                    context: self.context,
                    input: self.input,
                    recovery: self.recovery,
                },
                reason,
            )
            .await;
            return;
        }
        if !self.recovery.is_empty() {
            sess.deliver_client_event(Event {
                id: self.id.clone(),
                msg: EventMsg::TurnAborted(chaos_ipc::protocol::TurnAbortedEvent {
                    turn_id: self.id,
                    reason,
                }),
            })
            .await;
        }
    }
}

enum PausedTurn {
    Resumed {
        context: Arc<TurnContext>,
        unrecorded_input: Arc<tokio::sync::Mutex<Vec<chaos_ipc::user_input::UserInput>>>,
        id: String,
        recovery: Vec<tokio::sync::oneshot::Sender<crate::TurnSubmission>>,
    },
    Waiting(crate::state::WaitingTurn),
}

pub(crate) async fn pause_for_journal_recovery(sess: &Arc<Session>) -> Option<JournalContinuation> {
    let paused = loop {
        sess.finalize_finished_tasks().await;
        let mut active = sess.active_turn.lock().await;
        // A turn that closed to input has answered: it is finalized, never sampled again.
        if let Some(turn) = active.as_ref()
            && turn.tasks.values().any(crate::state::RunningTask::is_live)
            && turn.turn_state.lock().await.is_steering_closed()
        {
            continue;
        }
        break active.as_mut().and_then(|turn| {
            if let Some(task) = turn
                .tasks
                .values()
                .find(|task| task.task.resumes_after_journal_recovery() && task.is_live())
            {
                let id = sess.next_internal_sub_id_with_prefix("journal-recovery");
                let mut recovery = Vec::new();
                for sender in std::mem::take(&mut turn.recovery) {
                    let (next, next_recovery) = crate::TurnSubmission::new(id.clone());
                    if sender.send(next).is_ok() {
                        recovery.push(next_recovery);
                    }
                }
                return Some(PausedTurn::Resumed {
                    context: task.turn_context.clone(),
                    unrecorded_input: task.unrecorded_input.clone(),
                    id,
                    recovery,
                });
            }
            turn.waiting.take().map(PausedTurn::Waiting)
        });
    };
    let pending = sess
        .abort_all_tasks_and_take_pending(chaos_ipc::protocol::TurnAbortReason::Replaced)
        .await;
    match paused? {
        PausedTurn::Resumed {
            context,
            unrecorded_input,
            id,
            recovery,
        } => {
            sess.services
                .internal_task_store
                .continuation_finished(&context.sub_id)
                .await;
            let input = std::mem::take(&mut *unrecorded_input.lock().await);
            Some(JournalContinuation {
                id,
                recovery,
                context,
                input,
                pending,
                owner_waiting: false,
            })
        }
        PausedTurn::Waiting(waiting) => Some(JournalContinuation {
            id: waiting.context.sub_id.clone(),
            recovery: waiting.recovery,
            context: waiting.context,
            input: waiting.input,
            pending: Vec::new(),
            owner_waiting: true,
        }),
    }
}

pub(crate) async fn resume_after_journal_recovery(
    sess: &Arc<Session>,
    continuation: JournalContinuation,
) {
    if continuation.owner_waiting {
        sess.start_waiting_turn(crate::state::WaitingTurn {
            context: continuation.context,
            input: continuation.input,
            recovery: continuation.recovery,
        })
        .await;
        return;
    }
    let mut context = sess.new_default_turn_with_sub_id(continuation.id).await;
    Arc::make_mut(&mut context).final_output_json_schema =
        continuation.context.final_output_json_schema.clone();
    if !continuation.input.is_empty() {
        let recovered_input: Vec<chaos_ipc::user_input::UserInput> = continuation
            .input
            .iter()
            .map(|input| match input {
                chaos_ipc::user_input::UserInput::LocalAudio { path } => {
                    chaos_ipc::user_input::UserInput::Text {
                        text: chaos_audio::recovery_placeholder(path),
                        text_elements: Vec::new(),
                    }
                }
                other => other.clone(),
            })
            .collect();
        let item =
            crate::prompt_images::response_input_item_from_user_input(recovered_input.clone());
        sess.record_user_prompt_and_emit_turn_item(&context, &recovered_input, item.into())
            .await;
    }
    for input in continuation.pending {
        let item = chaos_ipc::models::ResponseItem::from(input);
        if let Some(chaos_ipc::items::TurnItem::UserMessage(message)) = parse_turn_item(&item) {
            sess.record_user_prompt_and_emit_turn_item(&context, &message.content, item)
                .await;
        } else {
            sess.record_conversation_items(&context, &[item]).await;
        }
    }
    sess.spawn_task(
        context.clone(),
        Vec::new(),
        crate::tasks::RegularTask::JournalRecovery,
    )
    .await;
    if !continuation.recovery.is_empty() {
        sess.track_recoveries(&context.sub_id, continuation.recovery)
            .await;
    }
}

pub(crate) fn submission_dispatch_span(sub: &Submission) -> tracing::Span {
    let op_name = sub.op.kind();
    let span_name = format!("op.dispatch.{op_name}");
    let dispatch_span = tracing::info_span!(
        "submission_dispatch",
        otel.name = span_name.as_str(),
        submission.id = sub.id.as_str(),
        chaos.op = op_name
    );
    if let Some(trace) = sub.trace.as_ref()
        && !chaos_snitch::set_parent_from_w3c_trace_context(&dispatch_span, trace)
    {
        warn!(
            submission.id = sub.id.as_str(),
            "ignoring invalid submission trace carrier"
        );
    }
    dispatch_span
}

/// Spawn a review thread using the given prompt.
pub(super) async fn spawn_review_thread(
    sess: Arc<Session>,
    config: Arc<Config>,
    parent_turn_context: Arc<TurnContext>,
    sub_id: String,
    resolved: crate::review_prompts::ResolvedReviewRequest,
) {
    use crate::models_manager::manager::RefreshStrategy;
    use crate::turn_metadata::TurnMetadataState;
    use crate::turn_timing::TurnTimingState;
    use chaos_ipc::config_types::WebSearchMode;
    use chaos_ipc::protocol::ReviewRequest;

    use chaos_snitch::current_span_trace_id;

    let model = config
        .review_model
        .clone()
        .unwrap_or_else(|| parent_turn_context.model_info.slug.clone());
    let review_model_info = sess
        .services
        .models_manager
        .get_model_info(&model, &config)
        .await;
    // For reviews, disable web_search and view_image regardless of global settings.
    let review_web_search_mode = WebSearchMode::Disabled;
    let tools_config = ToolsConfig::new(&ToolsConfigParams {
        model_info: &review_model_info,
        available_models: &sess
            .services
            .models_manager
            .list_models(RefreshStrategy::OnlineIfUncached)
            .await,
        approval_policy: parent_turn_context.approval_policy.value(),
        minion_jobs_allowed: config.minion_jobs_allowed,
        web_search_mode: Some(review_web_search_mode),
        session_source: parent_turn_context.session_source.clone(),
        collab_enabled: config.collab_enabled,
    })
    .with_agent_compaction_control(matches!(
        config.agent_compaction_control,
        crate::config::AgentCompactionControl::Bounded
    ))
    .with_web_search_config(/*web_search_config*/ None)
    .with_allow_login_shell(config.permissions.allow_login_shell)
    .with_agent_roles(config.agent_roles.clone());

    let review_prompt = resolved.prompt.clone();
    let provider = parent_turn_context.provider.clone();
    let auth_manager = parent_turn_context.auth_manager.clone();
    let model_info = review_model_info.clone();

    // Build per-turn client with the requested model/family.
    let mut per_turn_config = (*config).clone();
    per_turn_config.model = Some(model.clone());
    if let Err(err) = per_turn_config.web_search_mode.set(review_web_search_mode) {
        let fallback_value = per_turn_config.web_search_mode.value();
        tracing::warn!(
            error = %err,
            ?review_web_search_mode,
            ?fallback_value,
            "review web_search_mode is disallowed by requirements; keeping constrained value"
        );
    }

    let session_telemetry = parent_turn_context
        .session_telemetry
        .clone()
        .with_model(model.as_str(), review_model_info.slug.as_str());
    let auth_manager_for_context = auth_manager.clone();
    let provider_for_context = provider.clone();
    let session_telemetry_for_context = session_telemetry.clone();
    let reasoning_effort = per_turn_config.model_reasoning_effort;
    let reasoning_summary = per_turn_config
        .model_reasoning_summary
        .unwrap_or(model_info.default_reasoning_summary);
    let session_source = parent_turn_context.session_source.clone();

    let mut reviewer_applied = false;
    if let Some(ref reviewer) = resolved.reviewer {
        // Start from a clean slate so the parent agent's persona cannot bleed
        // into the review turn if the requested reviewer cannot be applied.
        per_turn_config.developer_instructions = None;
        match crate::minions::role::apply_builtin_persona_to_config(&mut per_turn_config, reviewer)
            .await
        {
            Ok(()) => {
                reviewer_applied = true;
                if let Some(catchphrase) = pick_catchphrase(reviewer) {
                    let instructions = per_turn_config
                        .developer_instructions
                        .get_or_insert_default();
                    instructions.push_str(&format!(
                        "\n\nLet this phrase inspire the spirit and tone of your review: \
                         \"{catchphrase}\""
                    ));
                }
            }
            Err(err) => {
                tracing::warn!(reviewer, error = %err, "failed to apply reviewer persona");
            }
        }
    }

    // Only carry reviewer persona instructions into the review turn context.
    // When no reviewer was selected, clear any inherited developer_instructions so
    // the parent agent's persona does not bleed into a default review. Also
    // clear inherited instructions when a requested reviewer failed to apply.
    if !reviewer_applied {
        per_turn_config.developer_instructions = None;
    }
    let reviewer_instructions = per_turn_config.developer_instructions.clone();
    // Reviews reuse their caller's session source, which may itself be a child.
    // Keep the review contract independent even when a child requested it.
    per_turn_config.minion_instructions = None;
    let per_turn_config = Arc::new(per_turn_config);
    let review_turn_id = sub_id.to_string();
    let turn_metadata_state = Arc::new(TurnMetadataState::new(
        review_turn_id.clone(),
        parent_turn_context.cwd.clone(),
        &parent_turn_context.vfs_policy,
    ));

    let review_turn_context = TurnContext {
        sub_id: review_turn_id,
        trace_id: current_span_trace_id(),
        config: per_turn_config,
        auth_manager: auth_manager_for_context,
        model_info: model_info.clone(),
        session_telemetry: session_telemetry_for_context,
        provider: provider_for_context,
        reasoning_effort,
        reasoning_summary,
        session_source,
        tools_config,
        current_date: parent_turn_context.current_date.clone(),
        timezone: parent_turn_context.timezone.clone(),
        app_server_client_name: parent_turn_context.app_server_client_name.clone(),
        developer_instructions: reviewer_instructions,
        user_instructions: None,
        compact_prompt: parent_turn_context.compact_prompt.clone(),
        collaboration_mode: parent_turn_context.collaboration_mode.clone(),
        mode_id: parent_turn_context.mode_id.clone(),
        mode_capabilities: parent_turn_context.mode_capabilities,
        mode_policy: parent_turn_context.mode_policy.clone(),
        personality: parent_turn_context.personality,
        approval_policy: parent_turn_context.approval_policy.clone(),
        vfs_policy: parent_turn_context.vfs_policy.clone(),
        socket_policy: parent_turn_context.socket_policy,
        network: parent_turn_context.network.clone(),
        shell_environment_policy: parent_turn_context.shell_environment_policy.clone(),
        cwd: parent_turn_context.cwd.clone(),
        final_output_json_schema: None,
        alcatraz_exe: parent_turn_context.alcatraz_exe.clone(),
        dynamic_tools: parent_turn_context.dynamic_tools.clone(),
        truncation_policy: model_info.truncation_policy.into(),
        turn_metadata_state,
        turn_timing_state: Arc::new(TurnTimingState::default()),
        scope: parent_turn_context.scope.clone(),
    };

    // Seed the child task with the review prompt as the initial user message.
    // If the diff is small enough, attach it as an embedded resource so the
    // model starts reviewing immediately without tool calls.
    const DIFF_TOKEN_LIMIT: usize = 32_000;
    let mut input: Vec<chaos_ipc::user_input::UserInput> =
        vec![chaos_ipc::user_input::UserInput::Text {
            text: review_prompt,
            text_elements: Vec::new(),
        }];
    if let Some(diff) = crate::review_prompts::fetch_review_diff(
        &resolved.target,
        &parent_turn_context.cwd,
        resolved.merge_base_sha.as_deref(),
    )
    .await
        && crate::truncate::approx_token_count(&diff) <= DIFF_TOKEN_LIMIT
    {
        input.push(chaos_ipc::user_input::UserInput::EmbeddedResource {
            uri: format!("diff://review/{sub_id}"),
            name: "changes.diff".to_string(),
            mime_type: "text/x-diff".to_string(),
            text: diff,
        });
    }
    let tc = Arc::new(review_turn_context);
    tc.turn_metadata_state.spawn_git_enrichment_task();
    // TODO(ccunningham): Review turns currently rely on `spawn_task` for TurnComplete but do not
    // emit a parent TurnStarted. Consider giving review a full parent turn lifecycle
    // (TurnStarted + TurnComplete) for consistency with other standalone tasks.
    sess.spawn_task(tc.clone(), input, crate::tasks::ReviewTask::new())
        .await;

    // Announce entering review mode so UIs can switch modes.
    let review_request = ReviewRequest {
        target: resolved.target,
        user_facing_hint: Some(resolved.user_facing_hint),
        reviewer: resolved.reviewer,
        instructions: resolved.instructions,
    };
    sess.send_event(&tc, EventMsg::EnteredReviewMode(review_request))
        .await;
}

fn pick_catchphrase(reviewer: &str) -> Option<String> {
    use rand::seq::IndexedRandom;
    let phrases = crate::minions::role::built_in::personas()
        .get(reviewer)?
        .catchphrases
        .as_deref()?;
    phrases.choose(&mut rand::rng()).cloned()
}
