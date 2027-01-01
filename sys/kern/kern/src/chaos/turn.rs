use std::collections::HashMap;
use std::io;
use std::io::Write;
use std::sync::Arc;

use chaos_dtrace::HookEvent;
use chaos_dtrace::HookEventAfterAgent;
use chaos_dtrace::HookPayload;
use chaos_dtrace::HookResult;
use chaos_epoll::OrCancelExt;
use chaos_ipc::items::TurnItem;
use chaos_ipc::models::DeveloperInstructions;
use chaos_ipc::models::ResponseItem;
use chaos_ipc::protocol::ApprovalPolicy;
use chaos_ipc::protocol::EventMsg;
use chaos_ipc::protocol::HookCompletedEvent;
use chaos_ipc::protocol::HookRunSummary;
use chaos_ipc::protocol::RolloutItem;
use chaos_ipc::protocol::SessionSource;
use chaos_ipc::protocol::SubAgentSource;
use chaos_ipc::protocol::TurnStartedEvent;
use chaos_ipc::protocol::WarningEvent;
use chaos_ipc::user_input::UserInput;
use jiff::Timestamp;
use tokio_util::sync::CancellationToken;
use tracing::error;
use tracing::info;
use tracing::warn;

use tempfile::NamedTempFile;

use crate::client::ModelClientSession;
use crate::distill::InitialContextInjection;
use crate::error::ChaosErr;
use crate::error::Result as ChaosResult;
use crate::parse_turn_item;
use crate::prompt_images::PreparedUserInput;
use crate::prompt_images::prepare_user_input_for_turn;
use crate::prompt_images::response_input_item_from_user_input;
use crate::stream_events_utils::last_assistant_message_from_item;
use crate::tools::ToolRouter;
use crate::tools::router::ToolRouterParams;
use crate::turn_diff_tracker::TurnDiffTracker;

use super::PreviousTurnSettings;
use super::Session;
use super::TurnContext;

mod execution;
mod lifecycle;
mod preparation;
mod progress;
mod sampling;

use lifecycle::TurnControlEvent;
use lifecycle::TurnLifecycle;
use preparation::compact_before_follow_up;
use preparation::run_auto_compact;
use preparation::run_pre_sampling_compact;
use progress::TurnProgressTracker;
use sampling::run_sampling_request;

#[derive(Debug)]
pub(super) struct SamplingRequestResult {
    pub(super) needs_follow_up: bool,
    pub(super) last_agent_message: Option<String>,
}

/// Outcome bundle for hooks that can inject `additionalContext` and stop the
/// turn (currently SessionStart and BeforeTurn). Both `chaos_dtrace` outcome
/// types flatten into this so the kernel-side emit/inject loop can be shared.
struct ContextHookOutcome {
    completed_events: Vec<HookCompletedEvent>,
    should_stop: bool,
    additional_context: Option<String>,
}

fn keep_delivered_audio(same_route: bool, input: &[ResponseItem], nonce: &str) -> bool {
    if !same_route {
        return false;
    }
    let suffix = format!(", id {nonce}]");
    input.iter().any(|item| {
        let ResponseItem::Message { role, content, .. } = item else {
            return false;
        };
        role == "user"
            && content.iter().any(|part| {
                matches!(
                    part, chaos_ipc::models::ContentItem::InputText { text }
                    if text.starts_with("[audio clip: ") && text.ends_with(&suffix)
                )
            })
    })
}

fn write_stop_hook_transcript_snapshot(items: &[ResponseItem]) -> io::Result<NamedTempFile> {
    let mut file = tempfile::Builder::new()
        .prefix("chaos-stop-transcript-")
        .suffix(".json")
        .tempfile()?;
    let rollout_items = items
        .iter()
        .cloned()
        .map(RolloutItem::ResponseItem)
        .collect::<Vec<_>>();
    serde_json::to_writer(file.as_file_mut(), &rollout_items).map_err(|err| {
        io::Error::other(format!("failed to serialize transcript snapshot: {err}"))
    })?;
    file.as_file_mut().flush()?;
    Ok(file)
}

fn hook_agent_context(
    session_id: chaos_ipc::ProcessId,
    session_source: &SessionSource,
) -> chaos_dtrace::HookAgentContext {
    let SessionSource::SubAgent(source) = session_source else {
        return chaos_dtrace::HookAgentContext::default();
    };

    let mut context = chaos_dtrace::HookAgentContext {
        is_subagent: true,
        agent_id: Some(session_id.to_string()),
        ..Default::default()
    };

    match source {
        SubAgentSource::Review => context.agent_type = Some("review".to_string()),
        SubAgentSource::Compact => context.agent_type = Some("compact".to_string()),
        SubAgentSource::ProcessSpawn {
            parent_process_id,
            depth,
            agent_nickname: _,
            agent_role,
        } => {
            context.parent_session_id = Some(parent_process_id.to_string());
            context.agent_depth = Some(*depth);
            context.agent_type = agent_role
                .clone()
                .or_else(|| Some("process_spawn".to_string()));
        }
        SubAgentSource::MemoryConsolidation => {
            context.agent_type = Some("memory_consolidation".to_string());
        }
        SubAgentSource::Other(agent_type) => {
            context.agent_type = Some(agent_type.clone());
        }
    }

    context
}

impl From<chaos_dtrace::SessionStartOutcome> for ContextHookOutcome {
    fn from(value: chaos_dtrace::SessionStartOutcome) -> Self {
        Self {
            completed_events: value.hook_events,
            should_stop: value.should_stop,
            additional_context: value.additional_context,
        }
    }
}

impl From<chaos_halluacinate::HookVerdict> for ContextHookOutcome {
    fn from(value: chaos_halluacinate::HookVerdict) -> Self {
        Self {
            completed_events: Vec::new(),
            should_stop: value.stop.is_some(),
            additional_context: (!value.context.is_empty()).then(|| value.context.join("\n\n")),
        }
    }
}

impl From<chaos_dtrace::BeforeTurnOutcome> for ContextHookOutcome {
    fn from(value: chaos_dtrace::BeforeTurnOutcome) -> Self {
        Self {
            completed_events: value.hook_events,
            should_stop: value.should_stop,
            additional_context: value.additional_context,
        }
    }
}

/// Emit `HookStarted` events for every preview entry. Kept as a helper so
/// callers can dispatch any number of hook types through the same channel.
async fn emit_hook_started_events(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    previews: Vec<HookRunSummary>,
) {
    for run in previews {
        sess.send_event(
            turn_context,
            EventMsg::HookStarted(crate::protocol::HookStartedEvent {
                turn_id: Some(turn_context.sub_id.clone()),
                run,
            }),
        )
        .await;
    }
}

/// Emit completed events for a context-injecting hook outcome, fold any
/// `additionalContext` into the conversation as developer instructions, and
/// report whether the caller should break out of the turn loop.
async fn finalize_context_hook(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    outcome: ContextHookOutcome,
    lifecycle: &mut TurnLifecycle,
) -> bool {
    for completed in outcome.completed_events {
        sess.send_event(turn_context, EventMsg::HookCompleted(completed))
            .await;
    }
    if outcome.should_stop {
        lifecycle.apply(TurnControlEvent::Stop);
        return true;
    }
    if let Some(additional_context) = outcome.additional_context {
        let developer_message: ResponseItem = DeveloperInstructions::new(additional_context).into();
        sess.record_conversation_items(turn_context, std::slice::from_ref(&developer_message))
            .await;
    }
    false
}

async fn maybe_inject_session_title_reminder(sess: &Arc<Session>, turn_context: &Arc<TurnContext>) {
    let instructions = {
        let mut state = sess.state.lock().await;
        if !super::title_reflex::title_review_enabled(
            turn_context.config.terminal_title,
            &state.session_configuration.session_source,
        ) {
            return;
        }
        let active_tokens = state.get_total_token_usage(state.server_reasoning_included());
        let resumed = matches!(
            state.pending_session_start_source,
            Some(chaos_dtrace::SessionStartSource::Resume)
        );
        let process_name = state.session_configuration.process_name.clone();
        state
            .session_title_reflex
            .claim_for_turn(active_tokens, resumed)
            .map(|trigger| {
                super::title_reflex::title_review_instructions(process_name.as_deref(), trigger)
            })
    };
    if let Some(instructions) = instructions {
        let item: ResponseItem = DeveloperInstructions::new(instructions).into();
        sess.record_conversation_items(turn_context, &[item]).await;
    }
}

/// Map the active approval policy onto the `permission_mode` string surfaced
/// to hook scripts. There are only two execution modes: headless (no
/// operator, nothing to approve) and interactive (operator on the wheel).
/// `acceptEdits`, `plan`, and `dontAsk` are operator profiles layered on top
/// of interactive mode, not flow-changing modes, so they never appear here.
pub(crate) fn hook_permission_mode(policy: ApprovalPolicy) -> &'static str {
    match policy {
        ApprovalPolicy::Headless => "bypassPermissions",
        ApprovalPolicy::Supervised | ApprovalPolicy::Interactive | ApprovalPolicy::Granular(_) => {
            "default"
        }
    }
}

pub(crate) fn get_last_assistant_message_from_turn(responses: &[ResponseItem]) -> Option<String> {
    for item in responses.iter().rev() {
        if let Some(message) = last_assistant_message_from_item(item, /*plan_mode*/ false) {
            return Some(message);
        }
    }
    None
}

/// Takes a user message as input and runs a loop where, at each sampling
/// request, the model replies with either:
///
/// - requested function calls
/// - an assistant message
///
/// While it is possible for the model to return multiple of these items in a
/// single sampling request, in practice, we generally one item per sampling
/// request:
///
/// - If the model requests a function call, we execute it and send the output
///   back to the model in the next sampling request.
/// - If the model sends only an assistant message, we record it in the
///   conversation history and consider the turn complete.
///
pub(crate) async fn run_turn(
    task_context: Arc<crate::tasks::SessionTaskContext>,
    turn_context: Arc<TurnContext>,
    input: Vec<UserInput>,
    origin: crate::tasks::RegularTask,
    prewarmed_client_session: Option<ModelClientSession>,
    cancellation_token: CancellationToken,
) -> Option<String> {
    let mut lifecycle = TurnLifecycle::default();
    let result = run_turn_inner(
        task_context,
        turn_context,
        input,
        origin,
        prewarmed_client_session,
        cancellation_token.clone(),
        &mut lifecycle,
    )
    .await;
    lifecycle.close(cancellation_token.is_cancelled());
    result
}

async fn run_turn_inner(
    task_context: Arc<crate::tasks::SessionTaskContext>,
    mut turn_context: Arc<TurnContext>,
    input: Vec<UserInput>,
    origin: crate::tasks::RegularTask,
    prewarmed_client_session: Option<ModelClientSession>,
    cancellation_token: CancellationToken,
    lifecycle: &mut TurnLifecycle,
) -> Option<String> {
    let sess = task_context.clone_session();
    let completion_turn = origin == crate::tasks::RegularTask::Completion;
    let owner_turn = origin == crate::tasks::RegularTask::Owner;
    if input.is_empty() && owner_turn {
        lifecycle.apply(TurnControlEvent::Stop);
        return None;
    }

    let event = EventMsg::TurnStarted(TurnStartedEvent {
        turn_id: turn_context.sub_id.clone(),
        model_context_window: turn_context.model_context_window(),
        collaboration_mode_kind: turn_context.collaboration_mode.mode,
    });
    sess.send_event(&turn_context, event).await;
    let _mcp_tools = if turn_context.apps_enabled() {
        match sess
            .services
            .mcp_registry
            .current_manager()
            .list_all_tools()
            .or_cancel(&cancellation_token)
            .await
        {
            Ok(mcp_tools) => mcp_tools,
            Err(_) => return None,
        }
    } else {
        HashMap::new()
    };
    if input
        .iter()
        .any(|item| matches!(item, UserInput::LocalAudio { .. }))
    {
        let binding = sess.services.model_client.for_provider(
            &turn_context.config.model_provider_id,
            &turn_context.provider,
        );
        let rejection = match binding {
            Err(error) => Some(error.to_string()),
            Ok(client) if !client.supports_local_audio_route() => Some(
                "local audio requires Antigravity (Gemini) clamp or OpenAI ChatGPT Responses"
                    .to_string(),
            ),
            Ok(_)
                if !turn_context
                    .model_info
                    .input_modalities
                    .contains(&chaos_ipc::openai_models::InputModality::Audio) =>
            {
                Some(format!(
                    "model `{}` does not advertise audio input support",
                    turn_context.model_info.slug
                ))
            }
            Ok(_) => None,
        };
        if let Some(message) = rejection {
            sess.send_event(
                turn_context.as_ref(),
                EventMsg::Error(crate::protocol::ErrorEvent {
                    message,
                    chaos_error_info: Some(chaos_ipc::protocol::ChaosErrorInfo::BadRequest),
                }),
            )
            .await;
            return None;
        }
    }
    let PreparedUserInput {
        item: initial_input_for_turn,
        audio_attachments: mut turn_audio_attachments,
    } = match prepare_user_input_for_turn(input.clone()) {
        Ok(prepared) => prepared,
        Err(err) => {
            sess.send_event(
                turn_context.as_ref(),
                EventMsg::Error(crate::protocol::ErrorEvent {
                    message: err.to_string(),
                    chaos_error_info: Some(chaos_ipc::protocol::ChaosErrorInfo::BadRequest),
                }),
            )
            .await;
            return None;
        }
    };
    let mut audio_delivered = false;
    let response_item: ResponseItem = initial_input_for_turn.clone().into();
    lifecycle.apply(TurnControlEvent::Compact);
    let Ok(mut compaction_held) = Box::pin(preparation::prepare_turn_context(
        &sess,
        &turn_context,
        owner_turn.then_some(&response_item),
    ))
    .await
    else {
        error!("Failed to run pre-sampling compact");
        if completion_turn {
            // Nothing was delivered, so the same wake would be admitted again, and fail again,
            // forever. Hold automatic work until the owner is back.
            sess.suspend_completion_wakes(chaos_ipc::background_tasks::WakePolicy::Interrupted)
                .await;
        }
        return None;
    };
    lifecycle.apply(TurnControlEvent::Compacted);
    let before_turn_input_messages = parse_turn_item(&response_item)
        .and_then(|item| match item {
            TurnItem::UserMessage(user_message) => Some(vec![user_message.message()]),
            _ => None,
        })
        .unwrap_or_default();
    let agent_context = hook_agent_context(sess.conversation_id, &sess.session_source().await);
    if owner_turn {
        sess.state
            .lock()
            .await
            .goal
            .begin_turn(&turn_context.sub_id, &before_turn_input_messages.join("\n"));
        sess.record_initial_user_prompt(
            turn_context.as_ref(),
            &input,
            response_item,
            &task_context.unrecorded_input,
        )
        .await;
        maybe_inject_session_title_reminder(&sess, &turn_context).await;
    }
    // Track the previous-turn baseline from the regular user-turn path only so
    // standalone tasks (compact/shell/review) cannot suppress future
    // model injections.
    if owner_turn {
        sess.set_previous_turn_settings(Some(PreviousTurnSettings {
            model: turn_context.model_info.slug.clone(),
        }))
        .await;
    }

    let mut recall_input = owner_turn.then(|| before_turn_input_messages.join("\n"));
    let mut before_turn_request = owner_turn.then_some(chaos_dtrace::BeforeTurnRequest {
        session_id: sess.conversation_id,
        turn_id: turn_context.sub_id.clone(),
        cwd: turn_context.cwd.clone(),
        transcript_path: None,
        model: turn_context.model_info.slug.clone(),
        permission_mode: hook_permission_mode(turn_context.approval_policy.value()).to_string(),
        input_messages: before_turn_input_messages,
        agent_context: agent_context.clone(),
    });

    let mut last_agent_message: Option<String> = None;
    let mut stop_hook_active = false;
    let mut recovered_overflow = false;
    let mut continued_output = false;
    let mut continuation_pending = false;
    // Although from the perspective of chaos.rs, TurnDiffTracker has the lifecycle of a Task
    // which contains many turns, from the perspective of the user, it is a single turn.
    let turn_diff_tracker = Arc::new(tokio::sync::Mutex::new(TurnDiffTracker::new()));
    let mut server_model_warning_emitted_for_turn = false;
    // Keep the approximate live progress scoped to the whole user-visible turn,
    // not to an individual Responses API request. Tool calls, hook continuations,
    // and other follow-up sampling requests should advance the same counter; the
    // UI clears it when the turn completes.
    let mut turn_progress = TurnProgressTracker::new();

    // `ModelClientSession` is turn-scoped and caches WebSocket + sticky routing state, so we
    // reuse one instance across retries within this turn.
    let mut client_session =
        prewarmed_client_session.unwrap_or_else(|| sess.services.model_client.new_session());

    if completion_turn && let Err(error) = sess.deliver_continuation_wakes(&turn_context).await {
        error!(%error, "wake delivery could not be committed");
        return None;
    }

    loop {
        if cancellation_token.is_cancelled() {
            lifecycle.cancel();
            break;
        }
        if sess.machine_recovery_parked().await {
            lifecycle.apply(TurnControlEvent::Park);
            break;
        }
        let pending_session_start = sess.take_pending_session_start_source().await;
        let hooks = if pending_session_start.is_none() && before_turn_request.is_none() {
            chaos_dtrace::Hooks::default()
        } else {
            // Database-backed hook resolution is a large future; keep it out of
            // the turn task's inline state to fit normal worker-thread stacks.
            match Box::pin(crate::hooks::for_turn(&sess, &turn_context)).await {
                Ok(hooks) => hooks,
                Err(error) => {
                    sess.send_event(
                        &turn_context,
                        EventMsg::Warning(WarningEvent {
                            message: format!(
                                "Cannot load authoritative hooks; turn stopped: {error}"
                            ),
                        }),
                    )
                    .await;
                    break;
                }
            }
        };
        if let Some(session_start_source) = pending_session_start {
            let session_start_request = chaos_dtrace::SessionStartRequest {
                session_id: sess.conversation_id,
                cwd: turn_context.cwd.clone(),
                transcript_path: None,
                model: turn_context.model_info.slug.clone(),
                permission_mode: hook_permission_mode(turn_context.approval_policy.value())
                    .to_string(),
                source: session_start_source,
                agent_context: agent_context.clone(),
            };
            let previews = hooks.preview_session_start(&session_start_request);
            emit_hook_started_events(&sess, &turn_context, previews).await;
            let outcome = hooks
                .run_session_start(session_start_request, Some(turn_context.sub_id.clone()))
                .await;
            if finalize_context_hook(&sess, &turn_context, outcome.into(), lifecycle).await {
                break;
            }
            let verdict = crate::lua_hooks::run(&sess, &turn_context, "session_start", || {
                serde_json::json!({
                    "source": session_start_source.as_str(),
                    "model": turn_context.model_info.slug,
                })
            })
            .await;
            if finalize_context_hook(&sess, &turn_context, verdict.into(), lifecycle).await {
                break;
            }
        }

        if let Some(before_turn_request) = before_turn_request.take() {
            let lua_payload = crate::lua_hooks::listens(&sess, "before_turn").then(|| {
                serde_json::json!({
                    "input": before_turn_request.input_messages,
                    "model": before_turn_request.model,
                })
            });
            let previews = hooks.preview_before_turn(&before_turn_request);
            emit_hook_started_events(&sess, &turn_context, previews).await;
            let outcome = hooks.run_before_turn(before_turn_request).await;
            if finalize_context_hook(&sess, &turn_context, outcome.into(), lifecycle).await {
                break;
            }
            if let Some(payload) = lua_payload {
                let verdict =
                    crate::lua_hooks::run(&sess, &turn_context, "before_turn", || payload).await;
                if finalize_context_hook(&sess, &turn_context, verdict.into(), lifecycle).await {
                    break;
                }
            }
        }

        if let Some(input) = recall_input.take() {
            crate::recall::inject(&sess, &turn_context, input, cancellation_token.clone()).await;
        }

        // Note that pending_input would be something like a message the user
        // submitted through the UI while the model was running. Though the UI
        // may support this, the model might not.
        let mut pending_response_items = sess
            .get_pending_input()
            .await
            .into_iter()
            .map(ResponseItem::from)
            .collect::<Vec<ResponseItem>>();
        // A host notice is checked for validity here, at the boundary itself,
        // so one that expired or was withdrawn during the last sample or tool
        // call never reaches the model.
        if let Some(text) = sess.host_notice.take(crate::host_notice::now_unix()) {
            pending_response_items.push(ResponseItem::from(response_input_item_from_user_input(
                vec![UserInput::Text {
                    text,
                    text_elements: Vec::new(),
                }],
            )));
        }

        if !pending_response_items.is_empty() {
            for response_item in pending_response_items {
                if let Some(TurnItem::UserMessage(user_message)) = parse_turn_item(&response_item) {
                    // TODO: move pending input to be UserInput only to keep TextElements.
                    sess.record_user_prompt_and_emit_turn_item(
                        turn_context.as_ref(),
                        &user_message.content,
                        response_item,
                    )
                    .await;
                } else {
                    sess.record_conversation_items(
                        &turn_context,
                        std::slice::from_ref(&response_item),
                    )
                    .await;
                }
            }
        }

        if let Err(error) = sess.deliver_task_completions(&turn_context).await {
            error!(%error, "completion delivery could not be committed");
            break;
        }

        // A tool call can switch the session mode during this user turn. Re-read
        // the mutable session policy before every sample so the immediate
        // follow-up request receives the new instructions and tool surface.
        let sampling_turn_context = sess.effective_turn_context(&turn_context).await;
        let compaction_held = std::mem::take(&mut compaction_held);
        if sampling_turn_context.model_info.slug != turn_context.model_info.slug {
            lifecycle.apply(TurnControlEvent::Compact);
            // Distillation carries a large future; keep the extra boundary
            // check out of the turn task's inline stack state.
            if Box::pin(run_pre_sampling_compact(
                &sess,
                &sampling_turn_context,
                Some(&turn_context),
                InitialContextInjection::BeforeLastUserMessage,
                0,
            ))
            .await
            .is_err()
            {
                error!("Failed to compact at model-change sampling boundary");
                return None;
            }
            lifecycle.apply(TurnControlEvent::Compacted);
        } else if compaction_held
            && sess
                .should_run_pre_sampling_compact(&sampling_turn_context, 0)
                .await
        {
            // What was added since preparation took the step past its ceiling.
            compact_before_follow_up(&sess, &sampling_turn_context, lifecycle)
                .await
                .ok()?;
        }
        let same_audio_route = audio_delivered
            && sampling_turn_context.config.model_provider_id
                == turn_context.config.model_provider_id
            && sampling_turn_context.provider == turn_context.provider
            && sampling_turn_context.model_info.slug == turn_context.model_info.slug
            && sampling_turn_context
                .model_info
                .input_modalities
                .contains(&chaos_ipc::openai_models::InputModality::Audio);
        // Subsequent allotment checks and compaction must use the model that
        // actually sampled, including across repeated model switches.
        turn_context = sampling_turn_context;

        // Construct the input that we will send to the model.
        let mut sampling_request_input: Vec<ResponseItem> = {
            sess.clone_history()
                .await
                .for_prompt(&turn_context.model_info.input_modalities)
        };
        if continuation_pending {
            sampling_request_input.push(
                DeveloperInstructions::new(
                    "The previous response reached its output limit. Continue concisely from the \
                     recorded results and partial answer. Do not repeat completed actions or text.",
                )
                .into(),
            );
        }

        // After a successful sample, compaction may have replaced the user
        // message with a summary. Do not send the clip again without its note.
        // On first delivery the adapter must still reject any missing note.
        if audio_delivered {
            turn_audio_attachments.retain(|clip| {
                keep_delivered_audio(same_audio_route, &sampling_request_input, &clip.nonce)
            });
        }
        let sampling_request_input_messages = sampling_request_input
            .iter()
            .filter_map(|item| match parse_turn_item(item) {
                Some(TurnItem::UserMessage(user_message)) => Some(user_message),
                _ => None,
            })
            .map(|user_message| user_message.message())
            .collect::<Vec<String>>();
        let turn_metadata_header = turn_context.turn_metadata_state.current_header_value();
        match Box::pin(run_sampling_request(
            Arc::clone(&sess),
            Arc::clone(&turn_context),
            Arc::clone(&turn_diff_tracker),
            &mut client_session,
            lifecycle,
            &mut turn_progress,
            Some(turn_metadata_header.as_str()),
            sampling_request_input,
            &turn_audio_attachments,
            &mut server_model_warning_emitted_for_turn,
            cancellation_token.child_token(),
        ))
        .await
        {
            Ok(sampling_request_output) => {
                continuation_pending = false;
                audio_delivered =
                    !turn_audio_attachments.is_empty() && !client_session.client.is_clamped();
                if sess.machine_recovery_parked().await {
                    lifecycle.apply(TurnControlEvent::Park);
                    break;
                }
                let SamplingRequestResult {
                    needs_follow_up,
                    last_agent_message: sampling_request_last_agent_message,
                } = sampling_request_output;

                // The compaction-control handler records intent during tool
                // dispatch. Because dispatch completes inside sampling, a
                // defer_once decision affects the status calculation below
                // immediately, while compact_now is acted on here at the next
                // safe turn-loop boundary.
                if sess.compaction_requested(turn_context.as_ref()).await {
                    lifecycle.apply(TurnControlEvent::Compact);
                    match run_auto_compact(
                        &sess,
                        &turn_context,
                        InitialContextInjection::BeforeLastUserMessage,
                    )
                    .await
                    {
                        Ok(()) => {
                            lifecycle.apply(TurnControlEvent::Compacted);
                            continue;
                        }
                        Err(err) => {
                            lifecycle.apply(TurnControlEvent::CompactFailed);
                            sess.clear_compaction_request().await;
                            warn!(
                                %err,
                                "agent-requested compaction failed; \
                                 returning to normal automatic compaction"
                            );
                            sess.send_event(
                                &turn_context,
                                EventMsg::Warning(WarningEvent {
                                    message: format!(
                                        "Agent-requested compaction failed; \
                                         normal automatic compaction remains active: {err}"
                                    ),
                                }),
                            )
                            .await;
                        }
                    }
                }
                let (allotment, compaction_reflex_injected, compaction_reflex_follow_up_allowed) =
                    sess.maybe_inject_compaction_reflex(turn_context.as_ref())
                        .await;
                let token_limit_reached = allotment.limit_reached;

                // Estimating tokens walks the entire history under the session lock.
                if tracing::event_enabled!(tracing::Level::TRACE) {
                    let estimated_token_count =
                        sess.get_estimated_token_count(turn_context.as_ref()).await;
                    tracing::trace!(
                        turn_id = %turn_context.sub_id,
                        scope_tokens = allotment.scope_tokens,
                        tokens_until_distillation = ?allotment.tokens_until_distillation,
                        estimated_token_count = ?estimated_token_count,
                        token_limit_reached,
                        needs_follow_up,
                        compaction_reflex_injected,
                        compaction_reflex_follow_up_allowed,
                        "post sampling token usage"
                    );
                }

                // Ordinarily the persisted reflex rides into the next natural
                // sampling iteration or user turn. If this response already
                // crossed the soft threshold, grant one immediate iteration
                // so the agent sees the notice before automatic compaction.
                if compaction_reflex_injected
                    && token_limit_reached
                    && compaction_reflex_follow_up_allowed
                {
                    lifecycle.apply(TurnControlEvent::FollowUp);
                    continue;
                }

                // Refresh deliverable input before entering completion hooks so
                // messages steered during post-sampling accounting continue
                // directly into the next sample.
                let needs_follow_up = needs_follow_up || sess.has_deliverable_input().await;

                // as long as compaction works well in getting us way below the token limit, we
                // shouldn't worry about being in an infinite loop.
                if token_limit_reached && needs_follow_up {
                    compact_before_follow_up(&sess, &turn_context, lifecycle)
                        .await
                        .ok()?;
                    continue;
                }

                if !needs_follow_up {
                    lifecycle.apply(TurnControlEvent::Finish);
                    last_agent_message = sampling_request_last_agent_message;
                    let mut stop_request = chaos_dtrace::StopRequest {
                        session_id: sess.conversation_id,
                        turn_id: turn_context.sub_id.clone(),
                        cwd: turn_context.cwd.clone(),
                        transcript_path: None,
                        model: turn_context.model_info.slug.clone(),
                        permission_mode: hook_permission_mode(turn_context.approval_policy.value())
                            .to_string(),
                        stop_hook_active,
                        last_assistant_message: last_agent_message.clone(),
                        agent_context: agent_context.clone(),
                    };
                    let hooks = match Box::pin(crate::hooks::for_turn(&sess, &turn_context)).await {
                        Ok(hooks) => hooks,
                        Err(error) => {
                            sess.send_event(
                                &turn_context,
                                EventMsg::Warning(WarningEvent {
                                    message: format!(
                                        "Cannot load Stop hooks; completion withheld: {error}"
                                    ),
                                }),
                            )
                            .await;
                            last_agent_message = None;
                            break;
                        }
                    };
                    let stop_previews = hooks.preview_stop(&stop_request);
                    let stop_transcript_snapshot = if stop_previews.is_empty() {
                        None
                    } else {
                        let history = sess.clone_history().await;
                        match write_stop_hook_transcript_snapshot(history.raw_items()) {
                            Ok(snapshot) => {
                                stop_request.transcript_path = Some(snapshot.path().to_path_buf());
                                Some(snapshot)
                            }
                            Err(err) => {
                                warn!(
                                    turn_id = %turn_context.sub_id,
                                    error = %err,
                                    "failed to materialize Stop-hook transcript snapshot"
                                );
                                None
                            }
                        }
                    };
                    emit_hook_started_events(&sess, &turn_context, stop_previews).await;
                    let mut stop_outcome = hooks.run_stop(stop_request).await;
                    // The path is intentionally valid only while Stop handlers
                    // execute. A background hook must copy it before returning.
                    drop(stop_transcript_snapshot);
                    crate::lua_hooks::run_stop(
                        &sess,
                        &turn_context,
                        || {
                            serde_json::json!({
                                "last_assistant_message": last_agent_message,
                                "stop_hook_active": stop_hook_active,
                            })
                        },
                        &mut stop_outcome,
                    )
                    .await;
                    for completed in stop_outcome.hook_events {
                        sess.send_event(&turn_context, EventMsg::HookCompleted(completed))
                            .await;
                    }
                    if stop_outcome.should_block {
                        if let Some(continuation_prompt) = stop_outcome.continuation_prompt.clone()
                        {
                            let developer_message: ResponseItem =
                                DeveloperInstructions::stop_hook_continuation(continuation_prompt)
                                    .into();
                            sess.record_conversation_items(
                                &turn_context,
                                std::slice::from_ref(&developer_message),
                            )
                            .await;
                            stop_hook_active = true;
                            lifecycle.apply(TurnControlEvent::HookContinuation);
                            continue;
                        } else {
                            sess.send_event(
                                &turn_context,
                                EventMsg::Warning(WarningEvent {
                                    message: "Stop hook requested continuation without a prompt; \
                                              ignoring the block."
                                        .to_string(),
                                }),
                            )
                            .await;
                        }
                    }
                    if stop_outcome.should_stop {
                        sess.state.lock().await.goal.pause("stop_hook");
                        lifecycle.apply(TurnControlEvent::Stop);
                        break;
                    }
                    if owner_turn {
                        let outcome = crate::goal::checkpoint(
                            &sess,
                            &turn_context,
                            last_agent_message.as_deref().unwrap_or(""),
                        )
                        .or_cancel(&cancellation_token)
                        .await;
                        match outcome {
                            Ok(outcome) => {
                                if let Some(event) = outcome.status_event() {
                                    sess.send_event(&turn_context, event).await;
                                }
                                if let Some(prompt) = outcome.follow_up_prompt() {
                                    let message: ResponseItem =
                                        DeveloperInstructions::new(prompt).into();
                                    sess.record_conversation_items(&turn_context, &[message])
                                        .await;
                                    // Success/pause get a wrap-up response, not
                                    // a forced end. Terminal state makes the
                                    // next stop a no-op unless evidence changes.
                                    lifecycle.apply(TurnControlEvent::GoalContinuation);
                                    continue;
                                }
                            }
                            Err(_) => {
                                sess.state.lock().await.goal.pause("cancelled");
                                return None;
                            }
                        }
                    }
                    let hook_outcomes = sess
                        .hooks()
                        .dispatch(HookPayload {
                            session_id: sess.conversation_id,
                            cwd: turn_context.cwd.clone(),
                            client: turn_context.app_server_client_name.clone(),
                            triggered_at: Timestamp::now(),
                            hook_event: HookEvent::AfterAgent {
                                event: HookEventAfterAgent {
                                    process_id: sess.conversation_id,
                                    turn_id: turn_context.sub_id.clone(),
                                    input_messages: sampling_request_input_messages,
                                    last_assistant_message: last_agent_message.clone(),
                                },
                            },
                        })
                        .await;

                    let mut abort_message = None;
                    for hook_outcome in hook_outcomes {
                        let hook_name = hook_outcome.hook_name;
                        match hook_outcome.result {
                            HookResult::Success => {}
                            HookResult::FailedContinue(error) => {
                                warn!(
                                    turn_id = %turn_context.sub_id,
                                    hook_name = %hook_name,
                                    error = %error,
                                    "after_agent hook failed; continuing"
                                );
                            }
                            HookResult::FailedAbort(error) => {
                                let message = format!(
                                    "after_agent hook '{hook_name}' failed \
                                     and aborted turn completion: {error}"
                                );
                                warn!(
                                    turn_id = %turn_context.sub_id,
                                    hook_name = %hook_name,
                                    error = %error,
                                    "after_agent hook failed; aborting operation"
                                );
                                if abort_message.is_none() {
                                    abort_message = Some(message);
                                }
                            }
                        }
                    }
                    if let Some(message) = abort_message {
                        sess.send_event(
                            &turn_context,
                            EventMsg::Error(crate::protocol::ErrorEvent {
                                message,
                                chaos_error_info: None,
                            }),
                        )
                        .await;
                        return None;
                    }
                    // Atomically seal steering with `steer_input` before leaving the
                    // turn loop: any message steered while completion hooks ran must
                    // be answered in a follow-up sample rather than stranded at
                    // `TurnComplete`.
                    if !sess.try_close_turn_steering(&turn_context.sub_id).await {
                        lifecycle.apply(TurnControlEvent::SteerContinuation);
                        if token_limit_reached {
                            compact_before_follow_up(&sess, &turn_context, lifecycle)
                                .await
                                .ok()?;
                        }
                        continue;
                    }
                    lifecycle.apply(TurnControlEvent::Complete);
                    break;
                }
                lifecycle.apply(TurnControlEvent::FollowUp);
                continue;
            }
            Err(ChaosErr::TurnAborted) => {
                // Aborted turn is reported via a different event.
                lifecycle.cancel();
                break;
            }
            Err(ChaosErr::ContextWindowExceeded)
                if !recovered_overflow
                    && turn_audio_attachments.is_empty()
                    && sess.state.lock().await.history.has_model_output() =>
            {
                // A provider refusal is authoritative even with missing catalog
                // metadata or an optimistic local estimate. Rebuild at most once.
                recovered_overflow = true;
                compact_before_follow_up(&sess, &turn_context, lifecycle)
                    .await
                    .ok()?;
                continue;
            }
            Err(ChaosErr::OutputLimitExceeded { .. })
                if !continued_output
                    && turn_context.final_output_json_schema.is_none()
                    && client_session.sample_token_limit.is_none() =>
            {
                // This is a new sample, not a retry. Tool futures have settled
                // and the rebuilt input includes their results and partial text.
                continued_output = true;
                continuation_pending = true;
                audio_delivered =
                    !turn_audio_attachments.is_empty() && !client_session.client.is_clamped();
                if sess.compaction_requested(&turn_context).await
                    || sess.allotment_status(&turn_context, 0).await.limit_reached
                {
                    compact_before_follow_up(&sess, &turn_context, lifecycle)
                        .await
                        .ok()?;
                } else {
                    lifecycle.apply(TurnControlEvent::FollowUp);
                }
                continue;
            }
            Err(ChaosErr::InvalidImageRequest()) => {
                let mut state = sess.state.lock().await;
                crate::util::error_or_panic(
                    "Invalid image detected; sanitizing tool output to prevent poisoning",
                );
                if state.history.replace_last_turn_images("Invalid image") {
                    lifecycle.apply(TurnControlEvent::RepairContext);
                    continue;
                }
                drop(state);
                let event = EventMsg::Error(crate::protocol::ErrorEvent {
                    message: "Invalid image in your last message. Please remove it and try again."
                        .to_string(),
                    chaos_error_info: Some(chaos_ipc::protocol::ChaosErrorInfo::BadRequest),
                });
                sess.send_event(&turn_context, event).await;
                break;
            }
            Err(ChaosErr::InvalidEncryptedContent(message))
                if sess.drop_encrypted_reasoning().await =>
            {
                warn!(
                    turn_id = %turn_context.sub_id,
                    %message,
                    "provider rejected encrypted reasoning; dropped it from history and retrying"
                );
                lifecycle.apply(TurnControlEvent::RepairContext);
                continue;
            }
            Err(e) => {
                info!("Turn error: {e:#}");
                let event = EventMsg::Error(e.to_error_event(/*message_prefix*/ None));
                sess.send_event(&turn_context, event).await;
                // let the user continue the conversation
                break;
            }
        }
    }

    last_agent_message
}

pub(crate) async fn built_tools(
    sess: &Session,
    turn_context: &TurnContext,
    _input: &[ResponseItem],
    cancellation_token: &CancellationToken,
) -> ChaosResult<Arc<ToolRouter>> {
    let has_mcp_servers = sess.services.mcp_registry.has_servers();
    sess.services
        .mcp_registry
        .current_manager()
        .refresh_goal_tools()
        .or_cancel(cancellation_token)
        .await?;
    let mcp_tools = sess
        .services
        .mcp_registry
        .current_manager()
        .list_all_tools()
        .or_cancel(cancellation_token)
        .await?;

    // Read static module tools from the catalog.
    let mut catalog_tools = {
        let catalog = sess
            .services
            .catalog
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        catalog
            .tools()
            .iter()
            .filter(|(s, _)| matches!(s, crate::catalog::CatalogSource::Module(_)))
            .map(|(s, t)| {
                let source_name = match s {
                    crate::catalog::CatalogSource::Module(name) => name.clone(),
                    crate::catalog::CatalogSource::Mcp(name) => name.clone(),
                };
                (
                    source_name,
                    chaos_traits::catalog::CatalogTool {
                        name: t.name.clone(),
                        description: t.description.clone(),
                        input_schema: t.input_schema.clone(),
                        annotations: t.annotations.clone(),
                        read_only_hint: t.read_only_hint,
                        supports_parallel_tool_calls: t.supports_parallel_tool_calls,
                    },
                )
            })
            .collect::<Vec<_>>()
    };

    // Add script tools from the halluacinate engine (user, project and session).
    if let Some(ref handle) = sess.services.halluacinate {
        let script_tools = handle.list_tools().await;
        for tool in script_tools {
            catalog_tools.push((
                "halluacinate".to_string(),
                chaos_traits::catalog::CatalogTool {
                    name: tool.name,
                    description: tool.description,
                    input_schema: tool.input_schema,
                    annotations: None,
                    read_only_hint: None,
                    // Tools that call others run as containers instead.
                    supports_parallel_tool_calls: tool.calls.is_empty(),
                },
            ));
        }
    }

    let plan_mode = !turn_context.mode_capabilities.mutation;
    let mut tools_config = turn_context.tools_config.clone();
    if let Some(message) = crate::recall::prepare_for_router(sess, turn_context)
        .or_cancel(cancellation_token)
        .await?
    {
        sess.send_event(turn_context, EventMsg::Warning(WarningEvent { message }))
            .await;
    }
    tools_config.recall_available = sess
        .services
        .recall
        .as_ref()
        .and_then(|runtime| runtime.ready_service())
        .is_some();
    tools_config.machine_recovery = turn_context.config.machine_warnings.enabled
        && sess.state.lock().await.machine_recovery.unresolved();
    Ok(Arc::new(ToolRouter::from_config(
        &tools_config,
        ToolRouterParams {
            mcp_tools: has_mcp_servers.then(|| {
                mcp_tools
                    .into_iter()
                    .map(|(name, tool)| (name, tool.tool))
                    .collect()
            }),
            app_tools: None,
            dynamic_tools: turn_context.dynamic_tools.as_slice(),
            catalog_tools,
            halluacinate: sess.services.halluacinate.clone(),
            plan_mode,
            tool_groups: Some(crate::tools::groups::ToolGroupFilter {
                catalog: &sess.services.tool_group_catalog,
                state: sess.tool_group_state(),
            }),
        },
    )))
}

#[cfg(test)]
mod tests;
