mod distill;
mod regular;
mod review;
#[cfg(test)]
mod tests;
mod user_shell;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use tokio::select;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;
use tracing::Instrument;
use tracing::info_span;
use tracing::trace;
use tracing::warn;

use crate::AuthManager;
use crate::chaos::Session;
use crate::chaos::TurnContext;
use crate::contextual_user_message::TURN_ABORTED_OPEN_TAG;
use crate::event_mapping::parse_turn_item;
use crate::models_manager::manager::ModelsManager;
use crate::protocol::EventMsg;
use crate::protocol::TokenUsage;
use crate::protocol::TurnAbortReason;
use crate::protocol::TurnAbortedEvent;
use crate::protocol::TurnCompleteEvent;
use crate::state::ActiveTurn;
use crate::state::RunningTask;
use crate::state::TaskKind;
use chaos_ipc::items::TurnItem;
use chaos_ipc::models::ContentItem;
use chaos_ipc::models::ResponseInputItem;
use chaos_ipc::models::ResponseItem;
use chaos_ipc::protocol::RolloutItem;
use chaos_ipc::user_input::UserInput;
use chaos_snitch::SessionTelemetry;
use chaos_snitch::metrics::names::TURN_E2E_DURATION_METRIC;
use chaos_snitch::metrics::names::TURN_NETWORK_PROXY_METRIC;
use chaos_snitch::metrics::names::TURN_TOKEN_USAGE_METRIC;
use chaos_snitch::metrics::names::TURN_TOOL_CALL_METRIC;

pub(crate) use distill::DistillTask;
pub(crate) use regular::RegularTask;
pub(crate) use review::ReviewTask;
pub(crate) use review::review_output_schema;
pub(crate) use user_shell::UserShellCommandMode;
pub(crate) use user_shell::UserShellCommandTask;
pub(crate) use user_shell::execute_user_shell_command;

const GRACEFULL_INTERRUPTION_TIMEOUT_MS: u64 = 100;
const TURN_ABORTED_INTERRUPTED_GUIDANCE: &str = "The user interrupted the previous turn on purpose. Any running exec processes may still be running in the background. If any tools/commands were aborted, they may have partially executed; verify current state before retrying.";

fn emit_turn_network_proxy_metric(
    session_telemetry: &SessionTelemetry,
    network_proxy_active: bool,
    tmp_mem: (&str, &str),
) {
    let active = if network_proxy_active {
        "true"
    } else {
        "false"
    };
    session_telemetry.counter(
        TURN_NETWORK_PROXY_METRIC,
        /*inc*/ 1,
        &[("active", active), tmp_mem],
    );
}

/// Thin wrapper that exposes the parts of [`Session`] task runners need.
#[derive(Clone)]
pub(crate) struct SessionTaskContext {
    session: Arc<Session>,
    pub(crate) unrecorded_input: Arc<tokio::sync::Mutex<Vec<UserInput>>>,
}

impl SessionTaskContext {
    pub(crate) fn new(session: Arc<Session>) -> Self {
        Self {
            session,
            unrecorded_input: Arc::default(),
        }
    }

    pub(crate) fn clone_session(&self) -> Arc<Session> {
        Arc::clone(&self.session)
    }

    pub(crate) fn auth_manager(&self) -> Arc<AuthManager> {
        Arc::clone(&self.session.services.auth_manager)
    }

    pub(crate) fn models_manager(&self) -> Arc<ModelsManager> {
        Arc::clone(&self.session.services.models_manager)
    }
}

/// Async task that drives a [`Session`] turn.
///
/// Implementations encapsulate a specific Chaos workflow (regular chat,
/// reviews, shell commands, etc.). Each task instance is owned by a
/// [`Session`] and executed on a background Tokio task. The trait is
/// intentionally small: implementers identify themselves via
/// [`SessionTask::kind`], perform their work in [`SessionTask::run`], and may
/// release resources in [`SessionTask::abort`].
pub(crate) trait SessionTask: Send + Sync + 'static {
    fn resumes_after_journal_recovery(&self) -> bool {
        false
    }

    /// True for an operation that never reads conversational input and has to
    /// run to its end: a message sent meanwhile waits and opens the next turn.
    fn holds_owner_input(&self) -> bool {
        false
    }

    /// Describes the type of work the task performs so the session can
    /// surface it in telemetry and UI.
    fn kind(&self) -> TaskKind;

    /// Returns the tracing name for a spawned task span.
    fn span_name(&self) -> &'static str;

    /// Executes the task until completion or cancellation.
    ///
    /// Implementations typically stream protocol events using `session` and
    /// `ctx`, returning an optional final agent message when finished. The
    /// provided `cancellation_token` is cancelled when the session requests an
    /// abort; implementers should watch for it and terminate quickly once it
    /// fires. Returning [`Some`] yields a final message that
    /// [`Session::on_task_finished`] will emit to the client.
    fn run(
        self: Arc<Self>,
        session: Arc<SessionTaskContext>,
        ctx: Arc<TurnContext>,
        input: Vec<UserInput>,
        cancellation_token: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Option<String>> + Send>>;

    /// Gives the task a chance to perform cleanup after an abort.
    ///
    /// The default implementation is a no-op; override this if additional
    /// teardown or notifications are required once
    /// [`Session::abort_all_tasks`] cancels the task.
    fn abort(
        &self,
        session: Arc<SessionTaskContext>,
        ctx: Arc<TurnContext>,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        let _ = (session, ctx);
        Box::pin(async {})
    }
}

impl Session {
    pub async fn spawn_task<T: SessionTask>(
        self: &Arc<Self>,
        turn_context: Arc<TurnContext>,
        input: Vec<UserInput>,
        task: T,
    ) {
        self.abort_all_tasks(TurnAbortReason::Replaced).await;

        let task: Arc<dyn SessionTask> = Arc::new(task);
        let task_kind = task.kind();
        let span_name = task.span_name();
        let started_at = Instant::now();
        turn_context
            .turn_timing_state
            .mark_turn_started(started_at)
            .await;
        let token_usage_at_turn_start = self.total_token_usage().await.unwrap_or_default();

        let cancellation_token = CancellationToken::new();
        let done = Arc::new(Notify::new());

        let timer = turn_context
            .session_telemetry
            .start_timer(TURN_E2E_DURATION_METRIC, &[])
            .ok();

        let done_clone = Arc::clone(&done);
        let unrecorded_input = Arc::new(tokio::sync::Mutex::new(input.clone()));
        let (start_tx, start_rx) = tokio::sync::oneshot::channel::<()>();
        let handle = {
            let session_ctx = Arc::new(SessionTaskContext {
                session: Arc::clone(self),
                unrecorded_input: Arc::clone(&unrecorded_input),
            });
            let ctx = Arc::clone(&turn_context);
            let task_for_run = Arc::clone(&task);
            let task_cancellation_token = cancellation_token.child_token();
            // Task-owned turn spans keep a core-owned span open for the
            // full task lifecycle after the submission dispatch span ends.
            let model_label = if self.services.model_client.is_clamped() {
                "clamp".to_string()
            } else {
                turn_context.model_info.slug.clone()
            };
            let task_span = info_span!(
                "turn",
                otel.name = span_name,
                thread.id = %self.conversation_id,
                turn.id = %turn_context.sub_id,
                model = %model_label,
            );
            tokio::spawn(
                async move {
                    struct NotifyOnDrop(Arc<Notify>);
                    impl Drop for NotifyOnDrop {
                        fn drop(&mut self) {
                            self.0.notify_waiters();
                        }
                    }
                    let _done_guard = NotifyOnDrop(done_clone);

                    if start_rx.await.is_err() {
                        return;
                    }
                    let ctx_for_finish = Arc::clone(&ctx);
                    let last_agent_message = task_for_run
                        .run(
                            Arc::clone(&session_ctx),
                            ctx,
                            input,
                            task_cancellation_token.child_token(),
                        )
                        .await;
                    let sess = session_ctx.clone_session();
                    if !task_cancellation_token.is_cancelled() {
                        sess.close_turn_steering(&ctx_for_finish.sub_id).await;
                        // The session runner serializes finalization with new
                        // submissions and completion-turn admission.
                        sess.completions
                            .finished
                            .lock()
                            .await
                            .push((ctx_for_finish, last_agent_message));
                        sess.completions.changed.notify_one();
                    }
                }
                .instrument(task_span),
            )
        };

        let running_task = RunningTask {
            done,
            handle: AbortOnDropHandle::new(handle),
            kind: task_kind,
            task,
            cancellation_token,
            turn_context: Arc::clone(&turn_context),
            unrecorded_input,
            _timer: timer,
        };
        self.register_new_active_task(running_task, token_usage_at_turn_start)
            .await;
        self.services.internal_task_store.set_active(true).await;
        let _ = start_tx.send(());
    }

    pub async fn abort_all_tasks(self: &Arc<Self>, reason: TurnAbortReason) {
        let _ = self.abort_all_tasks_and_take_pending(reason).await;
    }

    pub(crate) async fn abort_all_tasks_and_take_pending(
        self: &Arc<Self>,
        reason: TurnAbortReason,
    ) -> Vec<ResponseInputItem> {
        let mut pending = Vec::new();
        if let Some(mut active_turn) = self.take_active_turn().await {
            let waiting = active_turn.waiting.take();
            // Before emitting `TurnAborted`, drain the process-table
            // router so any in-flight spawn / resume / fork body
            // finishes mutating state. Without this barrier, a routed
            // body can land after the abort is observable and surface
            // as out-of-order events. Scope is narrow by design
            // (see `ProcessTableOp::Drain`): routed state mutation
            // only, not post-reply caller work.
            if let Err(err) = self.services.agent_control.drain().await {
                warn!("process-table drain before TurnAborted failed: {err}");
            }
            for task in active_turn.drain_tasks() {
                self.handle_task_abort(task, reason.clone()).await;
            }
            if let Some(waiting) = waiting {
                self.abort_waiting_turn(waiting, reason).await;
            }
            // Let interrupted tasks observe cancellation before dropping pending approvals, or an
            // in-flight approval wait can surface as a model-visible rejection before TurnAborted.
            pending = active_turn.turn_state.lock().await.take_pending_input();
            active_turn.clear_pending().await;
            self.services.internal_task_store.set_active(false).await;
        }
        pending
    }

    /// Drain completed tasks and finalize them on the session runner.
    ///
    /// If an active task has already closed steering (committed to exiting and
    /// about to push onto `completions.finished`), waits for its completion
    /// notification first so callers observe `TurnComplete` and idle state
    /// instead of replacing a finished turn with `TurnAborted(Replaced)`.
    ///
    /// Returns whether it finalized any, which may have started a waiting turn.
    pub(crate) async fn finalize_finished_tasks(self: &Arc<Self>) -> bool {
        let mut finalized = false;
        loop {
            let finished = std::mem::take(&mut *self.completions.finished.lock().await);
            if !finished.is_empty() {
                finalized = true;
                for (context, message) in finished {
                    self.on_task_finished(context, message).await;
                }
                continue;
            }

            let closing_done = {
                let active = self.active_turn.lock().await;
                match active.as_ref() {
                    Some(turn) => {
                        let steering_closed = turn.turn_state.lock().await.is_steering_closed();
                        turn.tasks.values().find_map(|task| {
                            (!task.cancellation_token.is_cancelled()
                                && (steering_closed || task.handle.is_finished()))
                            .then(|| Arc::clone(&task.done))
                        })
                    }
                    None => None,
                }
            };
            let Some(done) = closing_done else {
                break;
            };

            let notified = done.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let still_running = self.completions.finished.lock().await.is_empty() && {
                let active = self.active_turn.lock().await;
                active
                    .as_ref()
                    .is_some_and(|turn| turn.tasks.values().any(RunningTask::is_live))
            };
            if still_running {
                notified.await;
            }
            if self.completions.finished.lock().await.is_empty() {
                break;
            }
        }
        finalized
    }

    pub async fn on_task_finished(
        self: &Arc<Self>,
        turn_context: Arc<TurnContext>,
        last_agent_message: Option<String>,
    ) {
        turn_context
            .turn_metadata_state
            .cancel_git_enrichment_task();

        let mut active = self.active_turn.lock().await;
        if !active
            .as_ref()
            .is_some_and(|turn| turn.tasks.contains_key(&turn_context.sub_id))
        {
            return;
        }
        let mut pending_input = Vec::<ResponseInputItem>::new();
        let mut should_clear_active_turn = false;
        let mut token_usage_at_turn_start = None;
        let mut turn_tool_calls = 0_u64;
        let mut waiting = None;
        if let Some(at) = active.as_mut()
            && at.remove_completed_task(&turn_context.sub_id)
        {
            waiting = at.waiting.take();
            let mut ts = at.turn_state.lock().await;
            pending_input = ts.take_pending_input();
            turn_tool_calls = ts.tool_calls;
            token_usage_at_turn_start = Some(ts.token_usage_at_turn_start.clone());
            should_clear_active_turn = true;
        }
        if should_clear_active_turn {
            *active = None;
        }
        drop(active);
        self.state
            .lock()
            .await
            .goal
            .end_turn(&turn_context.sub_id, "turn_ended");
        self.permission_actor
            .remove_turn(turn_context.sub_id.clone())
            .await
            .unwrap_or_else(|_| {
                panic!("permission actor stopped while removing a completed turn");
            });
        if !pending_input.is_empty() {
            let pending_response_items = pending_input
                .into_iter()
                .map(ResponseItem::from)
                .collect::<Vec<_>>();
            for response_item in pending_response_items {
                if let Some(TurnItem::UserMessage(user_message)) = parse_turn_item(&response_item) {
                    // Keep leftover user input on the same persistence + lifecycle path as the
                    // normal pre-sampling drain. This helper records the response item once, then
                    // emits ItemStarted/UserMessage and ItemCompleted/UserMessage for clients.
                    self.record_user_prompt_and_emit_turn_item(
                        turn_context.as_ref(),
                        &user_message.content,
                        response_item,
                    )
                    .await;
                } else {
                    self.record_conversation_items(
                        turn_context.as_ref(),
                        std::slice::from_ref(&response_item),
                    )
                    .await;
                }
            }
        }
        // Emit token usage metrics.
        if let Some(token_usage_at_turn_start) = token_usage_at_turn_start {
            let tmp_mem = ("tmp_mem_enabled", "false");
            let network_proxy_active = match self.services.network_proxy.as_ref() {
                Some(started_network_proxy) => {
                    match started_network_proxy.proxy().current_cfg().await {
                        Ok(config) => config.network.enabled,
                        Err(err) => {
                            warn!(
                                "failed to read managed network proxy state for turn metrics: {err:#}"
                            );
                            false
                        }
                    }
                }
                None => false,
            };
            emit_turn_network_proxy_metric(
                &self.services.session_telemetry,
                network_proxy_active,
                tmp_mem,
            );
            self.services.session_telemetry.histogram(
                TURN_TOOL_CALL_METRIC,
                i64::try_from(turn_tool_calls).unwrap_or(i64::MAX),
                &[tmp_mem],
            );
            let total_token_usage = self.total_token_usage().await.unwrap_or_default();
            let turn_token_usage = crate::protocol::TokenUsage {
                input_tokens: (total_token_usage.input_tokens
                    - token_usage_at_turn_start.input_tokens)
                    .max(0),
                cache_creation_input_tokens: (total_token_usage.cache_creation_input_tokens
                    - token_usage_at_turn_start.cache_creation_input_tokens)
                    .max(0),
                cache_read_input_tokens: (total_token_usage.cache_read_input_tokens
                    - token_usage_at_turn_start.cache_read_input_tokens)
                    .max(0),
                output_tokens: (total_token_usage.output_tokens
                    - token_usage_at_turn_start.output_tokens)
                    .max(0),
                reasoning_output_tokens: (total_token_usage.reasoning_output_tokens
                    - token_usage_at_turn_start.reasoning_output_tokens)
                    .max(0),
                total_tokens: (total_token_usage.total_tokens
                    - token_usage_at_turn_start.total_tokens)
                    .max(0),
                provider_request_count: (total_token_usage.provider_request_count
                    - token_usage_at_turn_start.provider_request_count)
                    .max(0),
            };
            self.services.session_telemetry.histogram(
                TURN_TOKEN_USAGE_METRIC,
                turn_token_usage.total_tokens,
                &[("token_type", "total"), tmp_mem],
            );
            self.services.session_telemetry.histogram(
                TURN_TOKEN_USAGE_METRIC,
                turn_token_usage.input_tokens,
                &[("token_type", "input"), tmp_mem],
            );
            self.services.session_telemetry.histogram(
                TURN_TOKEN_USAGE_METRIC,
                turn_token_usage.cache_read_input(),
                &[("token_type", "cached_input"), tmp_mem],
            );
            self.services.session_telemetry.histogram(
                TURN_TOKEN_USAGE_METRIC,
                turn_token_usage.output_tokens,
                &[("token_type", "output"), tmp_mem],
            );
            self.services.session_telemetry.histogram(
                TURN_TOKEN_USAGE_METRIC,
                turn_token_usage.reasoning_output_tokens,
                &[("token_type", "reasoning_output"), tmp_mem],
            );
        }
        let event = EventMsg::TurnComplete(TurnCompleteEvent {
            turn_id: turn_context.sub_id.clone(),
            last_agent_message,
        });
        self.services
            .internal_task_store
            .continuation_finished(&turn_context.sub_id)
            .await;
        if let Err(error) = self.checkpoint_background_tasks().await {
            tracing::warn!(%error, "turn completion checkpoint failed");
        }
        self.send_event(turn_context.as_ref(), event).await;
        if let Some(waiting) = waiting {
            self.start_waiting_turn(waiting).await;
        } else {
            self.services.internal_task_store.set_active(false).await;
        }
    }

    async fn register_new_active_task(
        &self,
        task: RunningTask,
        token_usage_at_turn_start: TokenUsage,
    ) {
        let mut active = self.active_turn.lock().await;
        let mut turn = ActiveTurn::default();
        let mut turn_state = turn.turn_state.lock().await;
        turn_state.token_usage_at_turn_start = token_usage_at_turn_start;
        drop(turn_state);
        turn.add_task(task);
        *active = Some(turn);
    }

    async fn take_active_turn(&self) -> Option<ActiveTurn> {
        let mut active = self.active_turn.lock().await;
        active.take()
    }

    pub(crate) async fn close_exec_processes(&self) {
        self.services.exec_manager.terminate_all_processes().await;
    }

    pub(crate) async fn cleanup_after_interrupt(&self, _turn_context: &Arc<TurnContext>) {}

    async fn handle_task_abort(self: &Arc<Self>, task: RunningTask, reason: TurnAbortReason) {
        let sub_id = task.turn_context.sub_id.clone();
        self.state.lock().await.goal.end_turn(&sub_id, "cancelled");
        if task.cancellation_token.is_cancelled() {
            self.permission_actor
                .remove_turn(sub_id)
                .await
                .unwrap_or_else(|_| {
                    panic!("permission actor stopped while removing an aborted turn");
                });
            return;
        }

        trace!(task_kind = ?task.kind, sub_id, "aborting running task");
        task.cancellation_token.cancel();
        task.turn_context
            .turn_metadata_state
            .cancel_git_enrichment_task();
        let session_task = task.task;

        select! {
            _ = task.done.notified() => {
            },
            _ = tokio::time::sleep(Duration::from_millis(GRACEFULL_INTERRUPTION_TIMEOUT_MS)) => {
                warn!("task {sub_id} didn't complete gracefully after {}ms", GRACEFULL_INTERRUPTION_TIMEOUT_MS);
            }
        }

        task.handle.abort();
        if let Err(error) = self.services.model_client.stop_clamp_worker().await {
            warn!(%error, "native inference containment is unconfirmed");
        }

        let session_ctx = Arc::new(SessionTaskContext::new(Arc::clone(self)));
        session_task
            .abort(session_ctx, Arc::clone(&task.turn_context))
            .await;

        if reason == TurnAbortReason::Interrupted {
            self.cleanup_after_interrupt(&task.turn_context).await;

            let marker = ResponseItem::Message {
                id: None,
                role: "user".to_string(),
                content: vec![ContentItem::InputText {
                    text: format!(
                        "{TURN_ABORTED_OPEN_TAG}\n{TURN_ABORTED_INTERRUPTED_GUIDANCE}\n</turn_aborted>"
                    ),
                }],
                end_turn: None,
                phase: None,
            };
            self.record_into_history(std::slice::from_ref(&marker), task.turn_context.as_ref())
                .await;
            self.persist_rollout_items(&[RolloutItem::ResponseItem(marker)])
                .await;
            // The recorder preserves command ordering, so the marker is queued
            // before TurnAborted without making interruption wait on storage.
        }

        let event = EventMsg::TurnAborted(TurnAbortedEvent {
            turn_id: task.turn_context.sub_id.clone(),
            reason,
        });
        self.send_event(task.turn_context.as_ref(), event).await;
        self.permission_actor
            .remove_turn(task.turn_context.sub_id.clone())
            .await
            .unwrap_or_else(|_| {
                panic!("permission actor stopped while removing an aborted turn");
            });
    }
}
