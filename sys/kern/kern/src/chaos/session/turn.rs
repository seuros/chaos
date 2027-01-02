use std::sync::Arc;

use chaos_ipc::protocol::ChaosErrorInfo;
use chaos_ipc::protocol::ErrorEvent;
use chaos_ipc::protocol::Event;
use chaos_ipc::protocol::EventMsg;
use tracing::warn;

use crate::SandboxState;
use crate::chaos::SessionConfiguration;
use crate::chaos::SessionSettingsUpdate;
use crate::chaos::TurnContext;
use crate::chaos::turn_context::make_turn_context;
use crate::config::StartedNetworkProxy;
use crate::prompt_images::response_input_item_from_user_input;

use super::Session;

impl Session {
    pub(crate) fn subscribe_out_of_band_elicitation_pause_state(
        &self,
    ) -> tokio::sync::watch::Receiver<bool> {
        self.out_of_band_elicitation_paused.subscribe()
    }

    pub(crate) fn set_out_of_band_elicitation_pause_state(&self, paused: bool) {
        self.out_of_band_elicitation_paused.send_replace(paused);
    }

    pub(super) fn next_internal_sub_id(&self) -> String {
        self.next_internal_sub_id_with_prefix("auto-compact")
    }

    pub(in crate::chaos) fn next_internal_sub_id_with_prefix(&self, prefix: &str) -> String {
        let id = self
            .next_internal_sub_id
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        format!("{prefix}-{id}")
    }

    pub(crate) async fn new_turn_with_sub_id(
        &self,
        sub_id: String,
        updates: SessionSettingsUpdate,
    ) -> crate::config::ConstraintResult<Arc<TurnContext>> {
        self.new_scoped_turn_with_sub_id(sub_id, updates, crate::TurnScope::never())
            .await
    }

    pub(crate) async fn send_bad_request(&self, id: String, message: String) {
        self.send_event_raw(Event {
            id,
            msg: EventMsg::Error(ErrorEvent {
                message,
                chaos_error_info: Some(ChaosErrorInfo::BadRequest),
            }),
        })
        .await;
    }

    pub(crate) async fn new_scoped_turn_with_sub_id(
        &self,
        sub_id: String,
        updates: SessionSettingsUpdate,
        scope: crate::TurnScope,
    ) -> crate::config::ConstraintResult<Arc<TurnContext>> {
        let config = self.get_config().await;
        // Database-backed sessions fail closed when storage is unavailable.
        if config.config_layer_stack.get_user_layer().is_some()
            && crate::user_settings::snapshot(&config.chaos_home)
                .await
                .is_err()
        {
            let err = crate::config::ConstraintError::StorageUnavailable;
            self.send_bad_request(sub_id.clone(), err.to_string()).await;
            return Err(err);
        }
        let (session_configuration, previous_cwd, session_source) = {
            let mut state = self.state.lock().await;
            match self
                .apply_configuration_update(&state.session_configuration, &updates)
                .await
            {
                Ok(next) => {
                    let previous_cwd = state.session_configuration.cwd.clone();
                    let session_source = next.session_source.clone();
                    state.session_configuration = next.clone();
                    (next, previous_cwd, session_source)
                }
                Err(err) => {
                    drop(state);
                    self.send_bad_request(sub_id.clone(), err.to_string()).await;
                    return Err(err);
                }
            }
        };

        self.permission_actor
            .set_session_defaults(&session_configuration)
            .await
            .unwrap_or_else(|_| {
                panic!("permission actor stopped while the session is running");
            });

        self.maybe_refresh_shell_environment_for_cwd(
            &previous_cwd,
            &session_configuration.cwd,
            &session_source,
        )
        .await;

        if previous_cwd != session_configuration.cwd
            && let Err(e) = self
                .services
                .mcp_registry
                .notify_roots_changed(&session_configuration.cwd)
                .await
        {
            warn!("Failed to notify MCP servers of roots change: {e:#}");
        }

        if let Some(schema) = &updates.final_output_json_schema {
            self.services
                .internal_task_store
                .set_output_schema(schema.clone())
                .await;
        }
        Ok(self
            .new_turn_from_configuration(
                sub_id,
                session_configuration,
                updates.final_output_json_schema,
                scope,
            )
            .await)
    }

    pub(crate) async fn new_turn_from_configuration(
        &self,
        sub_id: String,
        session_configuration: SessionConfiguration,
        final_output_json_schema: Option<Option<serde_json::Value>>,
        scope: crate::TurnScope,
    ) -> Arc<TurnContext> {
        let mut turn_context = self
            .build_turn_context_from_configuration(
                sub_id,
                session_configuration,
                final_output_json_schema,
            )
            .await;
        turn_context.scope = scope;
        let turn_context = Arc::new(turn_context);
        self.permission_actor
            .register_turn(&turn_context)
            .await
            .unwrap_or_else(|_| {
                panic!("permission actor stopped while registering a turn");
            });
        self.sync_mcp_permission_state(&turn_context).await;
        turn_context.turn_metadata_state.spawn_git_enrichment_task();
        turn_context
    }

    async fn build_turn_context_from_configuration(
        &self,
        sub_id: String,
        session_configuration: SessionConfiguration,
        final_output_json_schema: Option<Option<serde_json::Value>>,
    ) -> TurnContext {
        let per_turn_config = Self::build_per_turn_config(&session_configuration);
        let models_manager = session_configuration
            .models(&self.services.models_manager)
            .for_config(&per_turn_config)
            .await;

        let model_info = models_manager
            .get_model_info(
                session_configuration.collaboration_mode.model(),
                &per_turn_config,
            )
            .await;
        let mut turn_context: TurnContext = make_turn_context(
            Some(
                self.services
                    .auth_manager
                    .for_provider(&per_turn_config.model_provider_id),
            ),
            &self.services.session_telemetry,
            session_configuration.provider.clone(),
            &session_configuration,
            per_turn_config,
            model_info,
            &models_manager,
            self.services
                .network_proxy
                .as_ref()
                .map(StartedNetworkProxy::proxy),
            sub_id,
        );

        turn_context.final_output_json_schema = match final_output_json_schema {
            Some(schema) => schema,
            None => self.services.internal_task_store.output_schema().await,
        };
        turn_context
    }

    /// Returns the effective context used to build the model-visible tool
    /// registry without creating a synthetic active turn.
    pub(crate) async fn tool_listing_turn_context(
        &self,
        sub_id: String,
    ) -> (Arc<TurnContext>, tokio_util::sync::CancellationToken) {
        if let Some((turn_context, cancellation_token)) =
            self.active_turn_context_and_cancellation_token().await
        {
            return (
                self.effective_turn_context(&turn_context).await,
                cancellation_token,
            );
        }

        let session_configuration = {
            let state = self.state.lock().await;
            state.session_configuration.clone()
        };
        let turn_context = self
            .build_turn_context_from_configuration(
                sub_id,
                session_configuration,
                /*final_output_json_schema*/ None,
            )
            .await;
        (
            Arc::new(turn_context),
            tokio_util::sync::CancellationToken::new(),
        )
    }

    pub(crate) async fn permission_snapshot(
        &self,
        turn_context: &TurnContext,
    ) -> crate::chaos::PermissionSnapshot {
        self.permission_actor
            .snapshot(turn_context.sub_id.clone())
            .await
            .unwrap_or_else(|_| {
                panic!("permission actor stopped while reading turn permissions");
            })
    }

    /// Run `job` in the active turn, or in a temporary one that is removed
    /// afterwards so internal work does not leave turns registered.
    pub(crate) async fn with_turn<T>(&self, job: impl AsyncFnOnce(&TurnContext) -> T) -> T {
        let (turn_context, temporary) =
            match self.active_turn_context_and_cancellation_token().await {
                Some((turn, _)) => (turn, false),
                None => (self.new_default_turn().await, true),
            };
        let output = job(&turn_context).await;
        if temporary {
            self.permission_actor
                .remove_turn(turn_context.sub_id.clone())
                .await
                .unwrap_or_else(|_| panic!("permission actor stopped while removing a turn"));
        }
        output
    }

    pub(crate) async fn new_default_turn(&self) -> Arc<TurnContext> {
        self.new_default_turn_with_sub_id(self.next_internal_sub_id())
            .await
    }

    pub(crate) async fn new_default_turn_with_sub_id(&self, sub_id: String) -> Arc<TurnContext> {
        let session_configuration = {
            let state = self.state.lock().await;
            state.session_configuration.clone()
        };
        self.new_turn_from_configuration(
            sub_id,
            session_configuration,
            /*final_output_json_schema*/ None,
            crate::TurnScope::never(),
        )
        .await
    }

    pub(crate) async fn sync_mcp_permission_state(&self, turn_context: &TurnContext) {
        let permission_snapshot = self.permission_snapshot(turn_context).await;
        let sandbox_state = SandboxState {
            vfs_policy: permission_snapshot.effective_vfs_policy(),
            socket_policy: permission_snapshot.effective_socket_policy(),
            alcatraz_exe: turn_context.alcatraz_exe.clone(),
            sandbox_cwd: turn_context.cwd.clone(),
        };
        if let Err(err) = self
            .services
            .mcp_registry
            .sync_permission_state(
                chaos_sysctl::Constrained::allow_any(permission_snapshot.approval_policy),
                sandbox_state,
            )
            .await
        {
            warn!("Failed to synchronize MCP sandbox state: {err:#}");
        }
    }

    pub(crate) async fn retire_unused_turn(&self, turn_context: &TurnContext) {
        turn_context.turn_metadata_state.cancel_git_enrichment_task();
        self.permission_actor
            .remove_turn(turn_context.sub_id.clone())
            .await
            .unwrap_or_else(|_| {
                panic!("permission actor stopped while removing an unused turn");
            });
    }

    pub(crate) async fn track_recovery(
        &self,
        id: &str,
        sender: tokio::sync::oneshot::Sender<crate::TurnSubmission>,
    ) {
        self.track_recoveries(id, std::iter::once(sender)).await;
    }

    pub(crate) async fn track_recoveries(
        &self,
        id: &str,
        senders: impl IntoIterator<Item = tokio::sync::oneshot::Sender<crate::TurnSubmission>> + Send,
    ) {
        if let Some(turn) = self.active_turn.lock().await.as_mut() {
            if turn.tasks.contains_key(id) {
                turn.recovery.extend(senders);
            } else if let Some(waiting) = turn.waiting.as_mut()
                && waiting.context.sub_id == id
            {
                waiting.recovery.extend(senders);
            }
        }
    }

    /// Whether user input submitted now would steer into the active turn.
    pub(crate) async fn has_steerable_turn(&self) -> bool {
        let active = self.active_turn.lock().await;
        let Some(active_turn) = active.as_ref() else {
            return false;
        };
        let Some((_, task)) = active_turn.tasks.first() else {
            return false;
        };
        if !takes_steering(task) || !task.is_live() {
            return false;
        }
        !active_turn.turn_state.lock().await.is_steering_closed()
    }

    /// Whether user input submitted now would merge into an active or waiting turn.
    pub(crate) async fn has_steerable_or_waiting_turn(&self) -> bool {
        let active = self.active_turn.lock().await;
        let Some(active_turn) = active.as_ref() else {
            return false;
        };
        let Some((_, task)) = active_turn.tasks.first() else {
            return false;
        };
        if !task.is_live() {
            return false;
        }
        if task.task.holds_owner_input() {
            return active_turn.waiting.is_some();
        }
        if !takes_steering(task) {
            return false;
        }
        !active_turn.turn_state.lock().await.is_steering_closed()
    }

    /// Atomically close steering for `sub_id` when no pending input is waiting.
    ///
    /// Returns `true` if steering is now closed (or `sub_id` is no longer active)
    /// so the turn may finish without stranding steered input, or `false` if
    /// pending input arrived and the turn must run another iteration.
    pub(crate) async fn try_close_turn_steering(&self, sub_id: &str) -> bool {
        let active = self.active_turn.lock().await;
        let Some(at) = active.as_ref() else {
            return true;
        };
        if !at.tasks.contains_key(sub_id) {
            return true;
        }
        at.turn_state.lock().await.try_close_steering()
    }

    /// Unconditionally mark the active turn for `sub_id` as no longer accepting
    /// steered input once its task has returned.
    pub(crate) async fn close_turn_steering(&self, sub_id: &str) {
        let active = self.active_turn.lock().await;
        if let Some(at) = active.as_ref()
            && at.tasks.contains_key(sub_id)
        {
            at.turn_state.lock().await.close_steering();
        }
    }

    /// Hold an owner turn behind a running operation that cannot take its input.
    ///
    /// Returns the id of the turn already waiting when the input joined it, or
    /// gives the turn back when nothing holds it.
    pub(crate) async fn hold_owner_turn(
        &self,
        context: Arc<TurnContext>,
        input: Vec<chaos_ipc::user_input::UserInput>,
    ) -> Result<Option<String>, (Arc<TurnContext>, Vec<chaos_ipc::user_input::UserInput>)> {
        let existing_id = {
            let mut active = self.active_turn.lock().await;
            let Some(turn) = active.as_mut().filter(|turn| {
                turn.tasks
                    .first()
                    .is_some_and(|(_, task)| task.task.holds_owner_input() && task.is_live())
            }) else {
                return Err((context, input));
            };
            match turn.waiting.as_mut() {
                Some(waiting) => {
                    waiting.input.extend(input);
                    Some(waiting.context.sub_id.clone())
                }
                None => {
                    turn.waiting = Some(crate::state::WaitingTurn {
                        context: Arc::clone(&context),
                        input,
                        recovery: Vec::new(),
                    });
                    None
                }
            }
        };
        if existing_id
            .as_deref()
            .is_some_and(|id| id != context.sub_id)
        {
            self.retire_unused_turn(&context).await;
        }
        Ok(existing_id)
    }

    pub(crate) async fn start_owner_turn(
        self: &Arc<Self>,
        context: Arc<TurnContext>,
        input: Vec<chaos_ipc::user_input::UserInput>,
    ) {
        self.reconnect_new_logins(&context).await;
        self.spawn_task(context, input, crate::tasks::RegularTask::Owner)
            .await;
    }

    pub(crate) async fn start_waiting_turn(self: &Arc<Self>, waiting: crate::state::WaitingTurn) {
        let sub_id = waiting.context.sub_id.clone();
        self.start_owner_turn(waiting.context, waiting.input).await;
        if !waiting.recovery.is_empty() {
            self.track_recoveries(&sub_id, waiting.recovery).await;
        }
    }

    pub(crate) async fn abort_waiting_turn(
        &self,
        waiting: crate::state::WaitingTurn,
        reason: chaos_ipc::protocol::TurnAbortReason,
    ) {
        let sub_id = waiting.context.sub_id.clone();
        self.state.lock().await.goal.end_turn(&sub_id, "cancelled");
        self.retire_unused_turn(&waiting.context).await;
        self.deliver_client_event(Event {
            id: sub_id.clone(),
            msg: EventMsg::TurnAborted(chaos_ipc::protocol::TurnAbortedEvent {
                turn_id: sub_id,
                reason,
            }),
        })
        .await;
    }

    /// Inject additional user input into the currently active turn.
    pub async fn steer_input(
        &self,
        input: Vec<chaos_ipc::user_input::UserInput>,
        expected_turn_id: Option<&str>,
    ) -> Result<String, crate::chaos::SteerInputError> {
        use crate::chaos::SteerInputError;
        if input.is_empty() {
            return Err(SteerInputError::EmptyInput);
        }

        let mut active = self.active_turn.lock().await;
        let Some(active_turn) = active.as_mut() else {
            return Err(SteerInputError::NoActiveTurn(input));
        };

        let Some((active_turn_id, task)) = active_turn.tasks.first() else {
            return Err(SteerInputError::NoActiveTurn(input));
        };
        if !takes_steering(task) || !task.is_live() {
            return Err(SteerInputError::NoActiveTurn(input));
        }

        let mut turn_state = active_turn.turn_state.lock().await;
        if turn_state.is_steering_closed() {
            return Err(SteerInputError::NoActiveTurn(input));
        }

        if let Some(expected_turn_id) = expected_turn_id
            && expected_turn_id != active_turn_id
        {
            return Err(SteerInputError::ExpectedTurnMismatch {
                expected: expected_turn_id.to_string(),
                actual: active_turn_id.clone(),
            });
        }

        if input
            .iter()
            .any(|item| matches!(item, chaos_ipc::user_input::UserInput::LocalAudio { .. }))
        {
            return Err(SteerInputError::UnsupportedInput(
                "local audio attachments are not supported while steering an active turn"
                    .to_string(),
            ));
        }

        turn_state.push_pending_input(response_input_item_from_user_input(input));
        Ok(active_turn_id.clone())
    }

    pub async fn inject_response_items(
        &self,
        input: Vec<chaos_ipc::models::ResponseInputItem>,
    ) -> Result<(), Vec<chaos_ipc::models::ResponseInputItem>> {
        let mut active = self.active_turn.lock().await;
        match active.as_mut() {
            Some(at) => {
                let mut ts = at.turn_state.lock().await;
                for item in input {
                    ts.push_pending_input(item);
                }
                Ok(())
            }
            None => Err(input),
        }
    }

    pub async fn get_pending_input(&self) -> Vec<chaos_ipc::models::ResponseInputItem> {
        let mut active = self.active_turn.lock().await;
        match active.as_mut() {
            Some(at) => {
                let mut ts = at.turn_state.lock().await;
                ts.take_pending_input()
            }
            None => Vec::with_capacity(0),
        }
    }

    pub async fn has_deliverable_input(&self) -> bool {
        let active = self.active_turn.lock().await;
        match active.as_ref() {
            Some(at) => {
                let ts = at.turn_state.lock().await;
                ts.has_deliverable_input()
                    || (ts.accepts_mailbox_delivery()
                        && self
                            .services
                            .internal_task_store
                            .pending()
                            .await
                            .iter()
                            .any(|task| {
                                !task.source.as_ref().is_some_and(
                                    chaos_ipc::background_tasks::TaskSource::is_continuation_wake,
                                )
                            }))
            }
            None => false,
        }
    }

    pub(crate) async fn turn_context_for_sub_id(&self, sub_id: &str) -> Option<Arc<TurnContext>> {
        let active = self.active_turn.lock().await;
        active
            .as_ref()
            .and_then(|turn| turn.tasks.get(sub_id))
            .map(|task| Arc::clone(&task.turn_context))
    }

    pub(crate) async fn active_turn_context_and_cancellation_token(
        &self,
    ) -> Option<(Arc<TurnContext>, tokio_util::sync::CancellationToken)> {
        let active = self.active_turn.lock().await;
        let (_, task) = active.as_ref()?.tasks.first()?;
        Some((
            Arc::clone(&task.turn_context),
            task.cancellation_token.child_token(),
        ))
    }

    pub(super) async fn turn_state_for_sub_id(
        &self,
        sub_id: &str,
    ) -> Option<Arc<tokio::sync::Mutex<crate::state::TurnState>>> {
        let active = self.active_turn.lock().await;
        active.as_ref().and_then(|at| {
            at.tasks
                .contains_key(sub_id)
                .then(|| Arc::clone(&at.turn_state))
        })
    }

    pub async fn defer_mailbox_delivery_to_next_turn(&self, sub_id: &str) {
        let Some(turn_state) = self.turn_state_for_sub_id(sub_id).await else {
            return;
        };
        let mut ts = turn_state.lock().await;
        ts.record_answer_emitted();
    }

    pub async fn accept_mailbox_delivery_for_current_turn(&self, sub_id: &str) {
        let Some(turn_state) = self.turn_state_for_sub_id(sub_id).await else {
            return;
        };
        let mut ts = turn_state.lock().await;
        ts.record_tool_call_emitted();
    }

    pub async fn interrupt_task(self: &Arc<Self>) {
        use tracing::info;
        info!("interrupt received: abort current task, if any");
        self.suspend_completion_wakes(chaos_ipc::background_tasks::WakePolicy::Interrupted)
            .await;
        let has_active_turn = { self.active_turn.lock().await.is_some() };
        if has_active_turn {
            self.abort_all_tasks(chaos_ipc::protocol::TurnAbortReason::Interrupted)
                .await;
        } else {
            self.cancel_mcp_startup().await;
        }
    }

    pub async fn notify_dynamic_tool_response(
        &self,
        call_id: &str,
        response: chaos_ipc::dynamic_tools::DynamicToolResponse,
    ) {
        use tracing::warn;
        let entry = {
            let mut active = self.active_turn.lock().await;
            match active.as_mut() {
                Some(at) => {
                    let mut ts = at.turn_state.lock().await;
                    ts.remove_pending_dynamic_tool(call_id)
                }
                None => None,
            }
        };
        match entry {
            Some(tx_response) => {
                tx_response.send(response).ok();
            }
            None => {
                warn!("No pending dynamic tool call found for call_id: {call_id}");
            }
        }
    }
}

/// A model-free operation cannot consume conversational steering. An explicit
/// owner turn replaces it through ordinary spawn_task.
fn takes_steering(task: &crate::state::RunningTask) -> bool {
    task.kind != crate::state::TaskKind::Workflow && !task.task.holds_owner_input()
}
