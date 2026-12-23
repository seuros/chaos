//! Unified Chaos session runner — handles both new and resumed processes.

use std::collections::HashMap;
use std::sync::{Arc, Mutex as RequestMutex};

use crate::elicitation::handle_mcp_server_elicitation_complete;
use crate::elicitation::handle_mcp_server_elicitation_request;
use crate::exec_approval::handle_exec_approval_request;
use crate::outgoing_message::OutgoingMessageSender;
use crate::outgoing_message::OutgoingNotificationMeta;
use crate::patch_approval::handle_patch_approval_request;
use chaos_ipc::ProcessId;
use chaos_ipc::product::OS_NAME;
use chaos_ipc::protocol::AgentMessageEvent;
use chaos_ipc::protocol::ApplyPatchApprovalRequestEvent;
use chaos_ipc::protocol::Event;
use chaos_ipc::protocol::EventMsg;
use chaos_ipc::protocol::ExecApprovalRequestEvent;
use chaos_ipc::protocol::Op;
use chaos_ipc::protocol::TurnCompleteEvent;
use chaos_ipc::protocol::WarningEvent;
use chaos_ipc::user_input::UserInput;
use chaos_kern::Process;
use chaos_kern::config::Config as ChaosConfig;
use chaos_kern::models_manager::manager::ModelsManager;
use chaos_session::background::{BackgroundWait, WaitEvent};
use mcp_host::managers::progress::Progress;
use mcp_host::protocol::types::RequestId;
use tokio::sync::Mutex;

/// Outcome of a Chaos session run.
pub(crate) struct SessionOutcome {
    pub process_id: ProcessId,
    pub text: String,
    pub is_error: bool,
}

/// Shared cache for process names observed from ProcessNameUpdated events.
pub(crate) type ProcessNameCache = Arc<Mutex<HashMap<ProcessId, String>>>;

pub(crate) struct RunChaosSessionArgs<'a> {
    pub request_id: RequestId,
    pub prompt: String,
    pub config: Option<(ChaosConfig, Arc<ModelsManager>)>,
    pub existing_process: Option<(ProcessId, Arc<Process>)>,
    pub turn: TurnOverrides,
    pub warnings: Vec<String>,
    pub outgoing: Arc<OutgoingMessageSender>,
    pub state: &'a crate::session_state::McpSessionState,
    pub session_id: String,
    pub progress: Option<Progress>,
    pub wait_background: bool,
    pub background_timeout: std::time::Duration,
}

/// Per-turn settings applied to a resumed process through `Op::UserTurn`. A
/// turn carrying any of them must start fresh rather than steer a running one.
#[derive(Default)]
pub(crate) struct TurnOverrides {
    pub model: Option<String>,
    pub config: Option<Arc<ChaosConfig>>,
}

impl TurnOverrides {
    fn is_empty(&self) -> bool {
        self.model.is_none() && self.config.is_none()
    }

    fn apply(&mut self, op: &mut Op) {
        let Op::UserTurn {
            cwd,
            approval_policy,
            vfs_policy,
            socket_policy,
            model,
            collaboration_mode,
            ..
        } = op
        else {
            return;
        };
        if let Some(next) = self.model.take() {
            if let Some(mode) = collaboration_mode {
                mode.settings.model.clone_from(&next);
            }
            *model = next;
        }
        if let Some(config) = &self.config {
            cwd.clone_from(&config.cwd);
            *approval_policy = config.permissions.approval_policy.value();
            vfs_policy.clone_from(&config.permissions.vfs_policy);
            *socket_policy = config.permissions.socket_policy;
        }
    }
}

/// Resolved process — either newly created or resumed from an existing ID.
struct ResolvedProcess {
    process_id: ProcessId,
    process: Arc<Process>,
}

/// Request cancellation drops its future. Remove its ID synchronously and
/// interrupt only the process bound to that originating request.
struct ActiveRequest {
    id: RequestId,
    running: Arc<RequestMutex<HashMap<RequestId, ProcessId>>>,
    process: Arc<Process>,
    complete: bool,
}

impl Drop for ActiveRequest {
    fn drop(&mut self) {
        self.running
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.id);
        if !self.complete {
            self.process.request_interrupt();
        }
    }
}

/// Unified entry point: create or resume a Chaos session.
///
/// Returns a `SessionOutcome` — the caller (tool handler) converts this
/// to the appropriate `ToolOutput`. Notifications are streamed via `outgoing`.
struct Ticker {
    progress: Option<Progress>,
    step: f64,
}

impl Ticker {
    fn tick(&mut self, message: impl Into<String>) {
        if let Some(progress) = &self.progress {
            self.step += 1.0;
            progress.report(self.step, None, Some(message.into()));
        }
    }
}

fn progress_message(msg: &EventMsg) -> Option<String> {
    match msg {
        EventMsg::TurnStarted(_) => Some("Turn started".into()),
        EventMsg::McpToolCallBegin(ev) => Some(format!("Calling {}", ev.invocation.display_name())),
        EventMsg::ExecCommandBegin(ev) => {
            let command = ev.command.join(" ");
            Some(match command.char_indices().nth(80) {
                Some((end, _)) => format!("Running {}…", &command[..end]),
                None => format!("Running {command}"),
            })
        }
        EventMsg::PatchApplyBegin(_) => Some("Applying patch".into()),
        EventMsg::WebSearchBegin(_) => Some("Searching the web".into()),
        EventMsg::ContextCompacted(_) => Some("Context compacted".into()),
        EventMsg::TurnComplete(_) => Some("Turn complete".into()),
        _ => None,
    }
}

/// If request-scoped `progress` is provided, MCP progress notifications are sent at
/// key milestones so the client can display status.
pub(crate) async fn run_chaos_session(args: RunChaosSessionArgs<'_>) -> SessionOutcome {
    let RunChaosSessionArgs {
        request_id,
        prompt,
        config,
        existing_process,
        mut turn,
        warnings,
        outgoing,
        state,
        session_id,
        progress,
        wait_background,
        background_timeout,
    } = args;

    // Send progress if the client requested it.
    let mut ticker = Ticker {
        progress,
        step: -1.0,
    };
    ticker.tick("Resolving process...");

    // Phase 1: resolve process
    let resolved = match existing_process {
        Some((process_id, process)) => ResolvedProcess {
            process_id,
            process,
        },
        None => {
            let Some((config, models)) = config else {
                return SessionOutcome {
                    process_id: ProcessId::new(),
                    text: "config required for new processes".to_string(),
                    is_error: true,
                };
            };
            match state
                .process_table
                .start_process_with_models(config, models)
                .await
            {
                Ok(new_process) => {
                    let (process_id, process, session_configured) = new_process.into_parts();
                    let event = Event {
                        id: String::new(),
                        msg: EventMsg::SessionConfigured(session_configured),
                    };
                    outgoing
                        .send_event_as_notification(
                            &event,
                            Some(OutgoingNotificationMeta {
                                request_id: Some(request_id.clone()),
                                process_id: Some(process_id),
                            }),
                        )
                        .await;
                    ResolvedProcess {
                        process_id,
                        process,
                    }
                }
                Err(e) => {
                    return SessionOutcome {
                        process_id: ProcessId::new(),
                        text: format!("Failed to start {OS_NAME} session: {e}"),
                        is_error: true,
                    };
                }
            }
        }
    };

    let ResolvedProcess {
        process_id,
        process,
    } = resolved;
    state.touch_conversation(process_id).await;

    ticker.tick("Configuring session...");

    // Phase 2: submit prompt
    let mut user_input = process
        .user_turn(
            vec![UserInput::Text {
                text: prompt,
                text_elements: Vec::new(),
            }],
            None,
        )
        .await;
    for message in warnings {
        let event = Event {
            id: String::new(),
            msg: EventMsg::Warning(WarningEvent { message }),
        };
        outgoing
            .send_event_as_notification(
                &event,
                Some(OutgoingNotificationMeta {
                    request_id: Some(request_id.clone()),
                    process_id: Some(process_id),
                }),
            )
            .await;
    }

    let submission = if turn.is_empty() {
        process.submit_or_steer(user_input).await
    } else {
        turn.apply(&mut user_input);
        process.submit_new_turn(user_input, turn.config).await
    };
    let submission = match submission {
        Ok(submission) => submission,
        Err(e) => {
            tracing::error!("Failed to submit prompt: {e}");
            return SessionOutcome {
                process_id,
                text: e.to_string(),
                is_error: true,
            };
        }
    };
    state
        .running_requests
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(request_id.clone(), process_id);
    let mut request = ActiveRequest {
        id: request_id.clone(),
        running: state.running_requests.clone(),
        process: process.clone(),
        complete: false,
    };
    state
        .session_processes
        .lock()
        .await
        .insert(session_id, process_id);

    ticker.tick("Streaming response...");

    // Phase 3: event loop
    let wait = BackgroundWait::new(&process, wait_background, background_timeout)
        .with_submission(submission);
    let outcome = run_event_loop(
        process_id,
        process,
        outgoing,
        request_id,
        state.process_names.clone(),
        wait,
        &mut ticker,
    )
    .await;
    request.complete = true;

    ticker.tick(if outcome.is_error {
        "Failed"
    } else {
        "Complete"
    });

    outcome
}

/// Stream Chaos events until TurnComplete or error.
async fn run_event_loop(
    process_id: ProcessId,
    process: Arc<Process>,
    outgoing: Arc<OutgoingMessageSender>,
    request_id: RequestId,
    process_names: ProcessNameCache,
    mut wait: BackgroundWait,
    ticker: &mut Ticker,
) -> SessionOutcome {
    let request_id_str = request_id.to_string();
    let wait_background = wait.is_enabled();
    let mut text = String::new();

    loop {
        match wait.next(&process).await {
            WaitEvent::Complete => {
                return SessionOutcome {
                    process_id,
                    text,
                    is_error: false,
                };
            }
            WaitEvent::Event(event) => {
                outgoing
                    .send_event_as_notification(
                        &event,
                        Some(OutgoingNotificationMeta {
                            request_id: Some(request_id.clone()),
                            process_id: Some(process_id),
                        }),
                    )
                    .await;

                if let Some(message) = progress_message(&event.msg) {
                    ticker.tick(message);
                }

                match event.msg {
                    EventMsg::ExecApprovalRequest(ev) => {
                        let approval_id = ev.effective_approval_id();
                        let ExecApprovalRequestEvent {
                            turn_id: _,
                            command,
                            cwd,
                            call_id,
                            approval_id: _,
                            reason: _,
                            proposed_execpolicy_amendment: _,
                            proposed_network_policy_amendments: _,
                            parsed_cmd,
                            network_approval_context: _,
                            additional_permissions: _,
                            available_decisions: _,
                        } = ev;
                        handle_exec_approval_request(
                            command,
                            cwd,
                            outgoing.clone(),
                            process.clone(),
                            request_id.clone(),
                            request_id_str.clone(),
                            event.id.clone(),
                            call_id,
                            approval_id,
                            parsed_cmd,
                            process_id,
                        )
                        .await;
                    }
                    EventMsg::Error(err_event) => {
                        return SessionOutcome {
                            process_id,
                            text: err_event.message,
                            is_error: true,
                        };
                    }
                    EventMsg::TurnAborted(abort) => {
                        return SessionOutcome {
                            process_id,
                            text: format!("Turn aborted: {:?}", abort.reason),
                            is_error: true,
                        };
                    }
                    EventMsg::ElicitationRequest(request) => {
                        handle_mcp_server_elicitation_request(
                            request,
                            outgoing.clone(),
                            process.clone(),
                            process_id,
                        )
                        .await;
                    }
                    EventMsg::ElicitationComplete(ev) => {
                        handle_mcp_server_elicitation_complete(
                            process_id,
                            ev.server_name,
                            ev.elicitation_id,
                            outgoing.clone(),
                        )
                        .await;
                    }
                    EventMsg::ApplyPatchApprovalRequest(ApplyPatchApprovalRequestEvent {
                        call_id,
                        turn_id: _,
                        reason,
                        grant_root,
                        changes,
                    }) => {
                        handle_patch_approval_request(
                            call_id,
                            reason,
                            grant_root,
                            changes,
                            outgoing.clone(),
                            process.clone(),
                            request_id.clone(),
                            request_id_str.clone(),
                            event.id.clone(),
                            process_id,
                        )
                        .await;
                    }
                    EventMsg::TurnComplete(TurnCompleteEvent {
                        last_agent_message, ..
                    }) => {
                        if wait_background {
                            text = last_agent_message.unwrap_or_default();
                            continue;
                        }
                        // A persistent MCP session no longer has a waiting
                        // caller; retain results without unattended sampling.
                        let _ = process.submit(Op::Interrupt).await;
                        return SessionOutcome {
                            process_id,
                            text: last_agent_message.unwrap_or_default(),
                            is_error: false,
                        };
                    }
                    EventMsg::ProcessNameUpdated(ev) => {
                        if let Some(name) = ev.process_name {
                            process_names.lock().await.insert(process_id, name);
                        }
                    }
                    // The server set changed, so `chaos://mcp` no longer
                    // describes it. Tell subscribers instead of making them
                    // guess whether their snapshot is stale.
                    EventMsg::McpServersRefreshed(_) => {
                        outgoing.notify_resource_updated(
                            chaos_kern::builtin_mcp_resources::CHAOS_MCP_URI,
                        );
                    }
                    // Events forwarded as notifications — no special handling.
                    EventMsg::PlanDelta(_)
                    | EventMsg::Warning(_)
                    | EventMsg::SessionConfigured(_)
                    | EventMsg::McpStartupUpdate(_)
                    | EventMsg::McpStartupComplete(_)
                    | EventMsg::PermissionsUpdated(_)
                    | EventMsg::AgentMessage(AgentMessageEvent { .. })
                    | EventMsg::AgentReasoningRawContent(_)
                    | EventMsg::TurnStarted(_)
                    | EventMsg::TokenCount(_)
                    | EventMsg::TurnProgress(_)
                    | EventMsg::AgentReasoning(_)
                    | EventMsg::AgentReasoningSectionBreak(_)
                    | EventMsg::McpToolCallBegin(_)
                    | EventMsg::McpToolCallEnd(_)
                    | EventMsg::McpListToolsResponse(_)
                    | EventMsg::AllToolsResponse(_)
                    | EventMsg::ListCustomPromptsResponse(_)
                    | EventMsg::ListModelsResponse(_)
                    | EventMsg::ExecCommandBegin(_)
                    | EventMsg::TerminalInteraction(_)
                    | EventMsg::ExecCommandOutputDelta(_)
                    | EventMsg::ExecCommandEnd(_)
                    | EventMsg::BackgroundEvent(_)
                    | EventMsg::StreamError(_)
                    | EventMsg::PatchApplyBegin(_)
                    | EventMsg::PatchApplyEnd(_)
                    | EventMsg::TurnDiff(_)
                    | EventMsg::WebSearchBegin(_)
                    | EventMsg::WebSearchEnd(_)
                    | EventMsg::GetHistoryEntryResponse(_)
                    | EventMsg::PlanUpdate(_)
                    | EventMsg::UserMessage(_)
                    | EventMsg::ShutdownComplete
                    | EventMsg::ViewImageToolCall(_)
                    | EventMsg::ImageGenerationBegin(_)
                    | EventMsg::ImageGenerationEnd(_)
                    | EventMsg::RawResponseItem(_)
                    | EventMsg::EnteredReviewMode(_)
                    | EventMsg::ItemStarted(_)
                    | EventMsg::ItemCompleted(_)
                    | EventMsg::HookStarted(_)
                    | EventMsg::HookCompleted(_)
                    | EventMsg::AgentMessageContentDelta(_)
                    | EventMsg::ReasoningContentDelta(_)
                    | EventMsg::ReasoningRawContentDelta(_)
                    | EventMsg::ExitedReviewMode(_)
                    | EventMsg::RequestUserInput(_)
                    | EventMsg::MobileQuestionAnswered { .. }
                    | EventMsg::RequestPermissions(_)
                    | EventMsg::DynamicToolCallRequest(_)
                    | EventMsg::DynamicToolCallResponse(_)
                    | EventMsg::ContextCompacted(_)
                    | EventMsg::ModelReroute(_)
                    | EventMsg::ParentEffortChanged(_)
                    | EventMsg::SessionModeChanged(_)
                    | EventMsg::ProcessRolledBack(_)
                    | EventMsg::CollabAgentSpawnBegin(_)
                    | EventMsg::CollabAgentSpawnEnd(_)
                    | EventMsg::CollabAgentInteractionBegin(_)
                    | EventMsg::CollabAgentInteractionEnd(_)
                    | EventMsg::CollabWaitingBegin(_)
                    | EventMsg::CollabWaitingEnd(_)
                    | EventMsg::CollabCloseBegin(_)
                    | EventMsg::CollabCloseEnd(_)
                    | EventMsg::CollabResumeBegin(_)
                    | EventMsg::CollabResumeEnd(_)
                    | EventMsg::CollabAgentStatusChanged(_)
                    | EventMsg::DeprecationNotice(_) => {
                        // Already forwarded as notification above.
                    }
                }
            }
            WaitEvent::Stopped(e) => {
                let _ = process.submit(Op::Interrupt).await;
                return SessionOutcome {
                    process_id,
                    text: if text.is_empty() {
                        format!("{OS_NAME} runtime error: {e}")
                    } else {
                        format!("{text}\n\n{OS_NAME} runtime error: {e}")
                    },
                    is_error: true,
                };
            }
        }
    }
}

#[cfg(test)]
mod tests;
