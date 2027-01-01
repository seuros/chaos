use chaos_ipc::models::ContentItem;
use chaos_ipc::models::ResponseItem;
use chaos_ipc::protocol::CompactedItem;
use chaos_ipc::protocol::CompactionControlAction;
use chaos_ipc::protocol::RolloutItem;
use chaos_ipc::protocol::TurnContextItem;
use tracing::error;
use tracing::warn;

use crate::context_manager::ContextManager;
use crate::models_manager::observations::ContextWindowObservation;

use super::Session;
use crate::chaos::PreviousTurnSettings;
use crate::chaos::TurnContext;

impl Session {
    pub(crate) async fn flush_rollout(&self) {
        let recorder = {
            let guard = self.services.rollout.lock().await;
            guard.clone()
        };
        if let Some(rec) = recorder
            && let Err(e) = rec.flush().await
        {
            warn!("failed to flush rollout recorder: {e}");
        }
    }

    pub(crate) async fn ensure_rollout_materialized(&self) {
        let recorder = {
            let guard = self.services.rollout.lock().await;
            guard.clone()
        };
        if let Some(rec) = recorder
            && let Err(e) = rec.request_persist()
        {
            warn!("failed to materialize rollout recorder: {e}");
        }
    }

    pub(crate) async fn previous_turn_settings(&self) -> Option<PreviousTurnSettings> {
        let state = self.state.lock().await;
        state.previous_turn_settings()
    }

    pub(crate) async fn set_previous_turn_settings(
        &self,
        previous_turn_settings: Option<PreviousTurnSettings>,
    ) {
        let mut state = self.state.lock().await;
        state.set_previous_turn_settings(previous_turn_settings);
    }

    pub(crate) async fn record_initial_history(
        &self,
        conversation_history: chaos_ipc::protocol::InitialHistory,
    ) {
        use chaos_ipc::protocol::InitialHistory;
        use chaos_ipc::protocol::SessionSource;
        // A window the transport observed for a slug the catalog does not
        // describe is recorded in the rollout. Restore it before the default
        // turn is built: that turn's model info decides whether pending
        // compaction control from the rollout is still valid, and the policy
        // must not lapse for the first turn of a fresh process.
        let rollout_items = match &conversation_history {
            InitialHistory::New => &[][..],
            InitialHistory::Resumed(resumed) => resumed.history.as_slice(),
            InitialHistory::Forked(rollout_items) => rollout_items.as_slice(),
        };
        // Replay every binding in journal order, not just the last model used.
        for item in rollout_items {
            if let RolloutItem::ObservedModelContextWindow(record) = item
                && let Some(observation) = ContextWindowObservation::from_record(record)
            {
                self.apply_context_window_observation(&observation).await;
            }
        }
        let turn_context = self.new_default_turn().await;
        let is_subagent = {
            let state = self.state.lock().await;
            matches!(
                state.session_configuration.session_source,
                SessionSource::SubAgent(_)
            )
        };
        match conversation_history {
            InitialHistory::New => {
                self.set_previous_turn_settings(/*previous_turn_settings*/ None)
                    .await;
            }
            InitialHistory::Resumed(resumed_history) => {
                use chaos_ipc::protocol::EventMsg;
                use chaos_ipc::protocol::WarningEvent;
                let conversation_id = resumed_history.conversation_id;
                let rollout_items = resumed_history.history;
                let previous_turn_settings = self
                    .apply_rollout_reconstruction_for_process(
                        &turn_context,
                        conversation_id,
                        &rollout_items,
                    )
                    .await;
                crate::tools::groups::restore_from_rollout(
                    &self.services.tool_group_catalog,
                    self.tool_group_state(),
                    &rollout_items,
                );

                let curr: &str = turn_context.model_info.slug.as_str();
                if let Some(prev) = previous_turn_settings
                    .as_ref()
                    .map(|settings| settings.model.as_str())
                    .filter(|model| *model != curr)
                {
                    warn!("resuming session with different model: previous={prev}, current={curr}");
                    self.send_event(
                        &turn_context,
                        EventMsg::Warning(WarningEvent {
                            message: format!(
                                "This session was recorded with model `{prev}` but is resuming with `{curr}`. \
                         Consider switching back to `{prev}` as it may affect Chaos performance."
                            ),
                        }),
                    )
                    .await;
                }

                if let Some(info) = Self::last_token_info_from_rollout(&rollout_items) {
                    let mut state = self.state.lock().await;
                    state.set_token_info(Some(info));
                }

                if !is_subagent {
                    self.flush_rollout().await;
                }
            }
            InitialHistory::Forked(rollout_items) => {
                let mut rollout_items = rollout_items
                    .into_iter()
                    .filter(|item| {
                        !matches!(
                            item,
                            RolloutItem::BackgroundTask(_) | RolloutItem::CompactionControl(_)
                        )
                    })
                    .collect::<Vec<_>>();
                if let Some(snapshot) = self
                    .state
                    .lock()
                    .await
                    .session_configuration
                    .protected_context
                    .as_ref()
                {
                    crate::protected_context::remove_inherited(&mut rollout_items, snapshot);
                }
                self.apply_rollout_reconstruction(&turn_context, &rollout_items)
                    .await;
                // Forks inherit transcript history, not a pending decision made
                // by the source agent for the source process.
                self.state.lock().await.pressure.reset_control();

                if let Some(info) = Self::last_token_info_from_rollout(&rollout_items) {
                    let mut state = self.state.lock().await;
                    state.set_token_info(Some(info));
                }

                if !rollout_items.is_empty() {
                    self.persist_rollout_items(&rollout_items).await;
                }

                let initial_context = self.build_initial_context(&turn_context).await;
                self.record_conversation_items(&turn_context, &initial_context)
                    .await;
                {
                    let mut state = self.state.lock().await;
                    state.set_reference_context_item(Some(turn_context.to_turn_context_item()));
                }

                self.ensure_rollout_materialized().await;

                if !is_subagent {
                    self.flush_rollout().await;
                }
            }
        }
    }

    pub(crate) async fn apply_rollout_reconstruction(
        &self,
        turn_context: &TurnContext,
        rollout_items: &[RolloutItem],
    ) -> Option<PreviousTurnSettings> {
        self.apply_rollout_reconstruction_for_process(
            turn_context,
            self.conversation_id,
            rollout_items,
        )
        .await
    }

    async fn apply_rollout_reconstruction_for_process(
        &self,
        turn_context: &TurnContext,
        conversation_id: chaos_ipc::ProcessId,
        rollout_items: &[RolloutItem],
    ) -> Option<PreviousTurnSettings> {
        let reconstructed_rollout = self
            .reconstruct_history_from_rollout(turn_context, rollout_items)
            .await;
        let previous_turn_settings = reconstructed_rollout.previous_turn_settings.clone();
        let control = reconstructed_rollout
            .compaction_control
            .as_ref()
            .and_then(|item| {
                let effective_context_window = turn_context.model_context_window()?;
                if turn_context.config.agent_compaction_control
                    != crate::config::AgentCompactionControl::Bounded
                    || item.model != turn_context.model_info.slug
                    || item.effective_context_window != effective_context_window
                {
                    return None;
                }
                match item.action {
                    CompactionControlAction::CompactNow => {
                        Some(chaos_context::pressure::Control::CompactRequested(
                            chaos_context::pressure::CompactRequest {
                                model: item.model.clone(),
                                effective_context_window,
                            },
                        ))
                    }
                    CompactionControlAction::DeferOnce => {
                        let ceiling = crate::chaos::session::tokens::compaction_deferral_ceiling(
                            turn_context,
                        )?;
                        (item.deferral_ceiling == Some(ceiling)).then(|| {
                            chaos_context::pressure::Control::Deferred(
                                chaos_context::pressure::Deferral {
                                    model: item.model.clone(),
                                    effective_context_window,
                                    ceiling,
                                },
                            )
                        })
                    }
                }
            })
            .unwrap_or(chaos_context::pressure::Control::Normal);
        let mut pressure = chaos_context::pressure::Window::from_process_and_number(
            conversation_id,
            reconstructed_rollout.pressure_window_number,
        );
        let window_id = pressure.window_id().to_string();
        if crate::chaos::session::tokens::history_has_compaction_reflex(
            &reconstructed_rollout.history,
            &window_id,
            reconstructed_rollout.pressure_window_number,
        ) {
            pressure.claim_reminder();
        }
        if reconstructed_rollout.deferral_used {
            pressure.mark_deferral_used();
        }
        pressure.restore_control(control);
        self.replace_history(
            reconstructed_rollout.history,
            reconstructed_rollout.reference_context_item,
        )
        .await;
        {
            let mut state = self.state.lock().await;
            state.pressure = pressure;
        }
        self.set_previous_turn_settings(previous_turn_settings.clone())
            .await;
        previous_turn_settings
    }

    pub(super) fn last_token_info_from_rollout(
        rollout_items: &[RolloutItem],
    ) -> Option<chaos_ipc::protocol::TokenUsageInfo> {
        use chaos_ipc::protocol::EventMsg;
        rollout_items.iter().rev().find_map(|item| match item {
            RolloutItem::EventMsg(EventMsg::TokenCount(ev)) => ev.info.clone(),
            _ => None,
        })
    }

    /// Record a context window the transport reported for `model` under this
    /// turn's provider binding. It is persisted to the rollout on receipt, so
    /// a fresh process resuming the session has it before its first request,
    /// and applied to the catalog for the next turn's model info.
    pub(crate) async fn record_observed_context_window(
        &self,
        turn_context: &TurnContext,
        model: &str,
        context_window: i64,
    ) {
        let binding = self
            .services
            .models_manager
            .context_window_binding(&turn_context.config, model);
        let Some(observation) = ContextWindowObservation::new(binding, context_window) else {
            return;
        };
        if self
            .state
            .lock()
            .await
            .recorded_context_windows
            .contains(&observation)
        {
            return;
        }
        // Persist before marking the observation recorded, so cancellation
        // cannot suppress a later retry. Deduplicate per session, not per cache.
        self.persist_rollout_items(&[RolloutItem::ObservedModelContextWindow(
            observation.to_record(),
        )])
        .await;
        self.apply_context_window_observation(&observation).await;
    }

    async fn apply_context_window_observation(&self, observation: &ContextWindowObservation) {
        self.state
            .lock()
            .await
            .recorded_context_windows
            .record(observation);
        self.services
            .models_manager
            .record_observed_context_window(observation)
            .await;
    }

    /// Records input items: always append to conversation history and
    /// persist these response items to rollout.
    pub(crate) async fn record_conversation_items(
        &self,
        turn_context: &TurnContext,
        items: &[ResponseItem],
    ) {
        self.record_into_history(items, turn_context).await;
        if items.iter().any(|item| {
            matches!(
                item,
                ResponseItem::FunctionCallOutput { .. } | ResponseItem::CustomToolCallOutput { .. }
            )
        }) {
            self.persist_task_responses(items).await;
        } else {
            self.persist_rollout_response_items(items).await;
        }
        self.send_raw_response_items(turn_context, items).await;
    }

    /// Append ResponseItems to the in-memory conversation history only.
    pub(crate) async fn record_into_history(
        &self,
        items: &[ResponseItem],
        turn_context: &TurnContext,
    ) {
        let mut state = self.state.lock().await;
        state.record_items(items.iter(), turn_context.truncation_policy);
    }

    pub(crate) async fn record_model_warning(&self, message: impl Into<String>, ctx: &TurnContext) {
        self.services
            .session_telemetry
            .counter("chaos.model_warning", /*inc*/ 1, &[]);
        // `system`, like every other kernel notice: a `user` message would count
        // as a turn when rolling back and replay as something the user typed.
        let item = ResponseItem::Message {
            id: None,
            role: "system".to_string(),
            content: vec![ContentItem::InputText {
                text: format!("Warning: {}", message.into()),
            }],
            end_turn: None,
            phase: None,
        };

        self.record_conversation_items(ctx, &[item]).await;
    }

    pub(crate) async fn replace_history(
        &self,
        items: Vec<ResponseItem>,
        reference_context_item: Option<TurnContextItem>,
    ) {
        let mut state = self.state.lock().await;
        state.replace_history(items, reference_context_item);
    }

    pub(crate) async fn replace_compacted_history(
        &self,
        items: Vec<ResponseItem>,
        reference_context_item: Option<TurnContextItem>,
        compacted_item: CompactedItem,
    ) {
        self.replace_history(items, reference_context_item.clone())
            .await;
        {
            let mut state = self.state.lock().await;
            state.pressure.advance();
        }

        self.persist_rollout_items(&[RolloutItem::Compacted(compacted_item)])
            .await;
        if let Some(turn_context_item) = reference_context_item {
            self.persist_rollout_items(&[RolloutItem::TurnContext(turn_context_item)])
                .await;
        }
    }

    pub(super) async fn persist_rollout_response_items(&self, items: &[ResponseItem]) {
        let rollout_items: Vec<RolloutItem> = items
            .iter()
            .cloned()
            .map(RolloutItem::ResponseItem)
            .collect();
        self.persist_rollout_items(&rollout_items).await;
    }

    pub(crate) async fn persist_rollout_items(&self, items: &[RolloutItem]) {
        let recorder = {
            let guard = self.services.rollout.lock().await;
            guard.clone()
        };
        if let Some(rec) = recorder
            && let Err(e) = rec.record_items(items).await
        {
            error!("failed to record rollout items: {e:#}");
        }
    }

    /// Removes encrypted reasoning items from the live history.
    /// Returns true when at least one item was removed.
    pub(crate) async fn drop_encrypted_reasoning(&self) -> bool {
        let mut state = self.state.lock().await;
        state.history.drop_encrypted_reasoning()
    }

    pub(crate) async fn clone_history(&self) -> ContextManager {
        let state = self.state.lock().await;
        state.clone_history()
    }

    #[cfg(test)]
    pub(crate) async fn reference_context_item(&self) -> Option<TurnContextItem> {
        let state = self.state.lock().await;
        state.reference_context_item()
    }

    pub(crate) async fn pending_context_updates(
        &self,
        turn_context: &TurnContext,
    ) -> Vec<ResponseItem> {
        let reference_context_item = {
            let state = self.state.lock().await;
            state.reference_context_item()
        };
        if reference_context_item.is_none() {
            self.build_initial_context(turn_context).await
        } else {
            self.build_settings_update_items(reference_context_item.as_ref(), turn_context)
                .await
        }
    }

    pub(crate) async fn record_context_updates_and_set_reference_context_item(
        &self,
        turn_context: &TurnContext,
    ) {
        let updates = self.pending_context_updates(turn_context).await;
        self.record_prepared_context_updates(turn_context, &updates)
            .await;
    }

    /// Persist the context that was budgeted, unless compaction reset its baseline.
    pub(crate) async fn record_prepared_context_updates(
        &self,
        turn_context: &TurnContext,
        context_items: &[ResponseItem],
    ) {
        let turn_context_item = turn_context.to_turn_context_item();
        if !context_items.is_empty() {
            self.record_conversation_items(turn_context, context_items)
                .await;
        }
        self.persist_rollout_items(&[RolloutItem::TurnContext(turn_context_item.clone())])
            .await;

        let mut state = self.state.lock().await;
        state.set_reference_context_item(Some(turn_context_item));
    }
}
