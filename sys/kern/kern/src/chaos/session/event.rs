use chaos_ipc::items::TurnItem;
use chaos_ipc::items::UserMessageItem;
use chaos_ipc::models::ResponseItem;
use chaos_ipc::protocol::CollabAgentStatus;
use chaos_ipc::protocol::CollabAgentStatusChangedEvent;
use chaos_ipc::protocol::Event;
use chaos_ipc::protocol::EventMsg;
use chaos_ipc::protocol::ItemCompletedEvent;
use chaos_ipc::protocol::ItemStartedEvent;
use chaos_ipc::protocol::RawResponseItemEvent;
use chaos_ipc::protocol::RolloutItem;
use chaos_ipc::protocol::SessionSource;
use chaos_ipc::protocol::SubAgentSource;
use chaos_ipc::user_input::UserInput;
use rama::futures::FutureExt;
use rama::futures::future::Either;
use std::future::Future;
use tracing::debug;

use crate::minions::agent_status_from_event;
use crate::parse_turn_item;
use crate::turn_timing::record_turn_ttfm_metric;

use super::Session;
use crate::chaos::TurnContext;

impl Session {
    /// Persist the event to rollout and send it to clients.
    pub(crate) async fn send_event(&self, turn_context: &TurnContext, msg: EventMsg) {
        let event = Event {
            id: turn_context.sub_id.clone(),
            msg,
        };
        self.send_event_raw(event).await;
    }

    /// Deliver a live-only event to clients without persisting it to rollout.
    ///
    /// Use this for high-frequency, reconstructable UI affordances such as
    /// progress indicators. Durable conversation state should use
    /// [`Self::send_event`] instead.
    pub(crate) async fn send_transient_event(&self, turn_context: &TurnContext, msg: EventMsg) {
        let event = Event {
            id: turn_context.sub_id.clone(),
            msg,
        };
        self.deliver_event_raw(event).await;
    }

    pub(crate) async fn send_event_raw(&self, event: Event) {
        let rollout_items = vec![RolloutItem::EventMsg(event.msg.clone())];
        self.persist_rollout_items(&rollout_items).await;
        self.deliver_event_raw(event).await;
    }

    /// Keep status routing off the enclosing turn future's stack without
    /// allocating for ordinary streaming events. Select the branch synchronously
    /// so even its temporary status value cannot enlarge the caller's future.
    pub(crate) fn deliver_event_raw(&self, event: Event) -> impl Future<Output = ()> + Send + '_ {
        if let Some(status) = agent_status_from_event(&event.msg) {
            Either::Left(
                async move {
                    self.publish_agent_status(Some(status)).await;
                    self.deliver_client_event(event).await;
                }
                .boxed(),
            )
        } else {
            Either::Right(self.deliver_client_event(event))
        }
    }

    pub(crate) async fn deliver_client_event(&self, event: Event) {
        crate::activity::fleet::relay::history::record(self.conversation_id, &event.msg);
        crate::activity::publish(self.conversation_id, &event.msg);
        if let Err(e) = self.tx_event.send(event).await {
            debug!("dropping event because channel is closed: {e}");
        }
    }

    /// Publish only committed state, never raw completion/error payloads.
    ///
    /// Initial status is published after successful initialization, before the
    /// submission loop can start a turn. Serialize commits with publication so
    /// even a fast turn cannot publish stale initial/running state after completion.
    pub(super) async fn publish_agent_status(
        &self,
        next_status: Option<chaos_ipc::protocol::AgentStatus>,
    ) {
        let _publication = self.agent_status_publication.lock().await;
        if let Some(status) = next_status {
            self.agent_status.send_modify(|current| {
                *current = crate::minions::transition_agent_status(current, status);
            });
        }
        let status = CollabAgentStatus::from(&*self.agent_status.borrow());
        let update = {
            let state = self.state.lock().await;
            let configuration = &state.session_configuration;
            let SessionSource::SubAgent(SubAgentSource::ProcessSpawn {
                parent_process_id,
                agent_nickname,
                agent_role,
                ..
            }) = &configuration.session_source
            else {
                return;
            };
            CollabAgentStatusChangedEvent {
                parent_process_id: *parent_process_id,
                child_process_id: self.conversation_id,
                agent_nickname: agent_nickname.clone(),
                agent_role: agent_role.clone(),
                model: Some(configuration.collaboration_mode.model().to_string()),
                status,
            }
        };
        self.services
            .agent_control
            .publish_child_status(update)
            .await;
    }

    pub(crate) async fn emit_turn_item_started(&self, turn_context: &TurnContext, item: &TurnItem) {
        self.send_event(
            turn_context,
            EventMsg::ItemStarted(ItemStartedEvent {
                process_id: self.conversation_id,
                turn_id: turn_context.sub_id.clone(),
                item: item.clone(),
            }),
        )
        .await;
    }

    pub(crate) async fn emit_turn_item_completed(
        &self,
        turn_context: &TurnContext,
        item: TurnItem,
    ) {
        record_turn_ttfm_metric(turn_context, &item).await;
        self.send_event(
            turn_context,
            EventMsg::ItemCompleted(ItemCompletedEvent {
                process_id: self.conversation_id,
                turn_id: turn_context.sub_id.clone(),
                item,
            }),
        )
        .await;
    }

    pub(crate) async fn record_response_item_and_emit_turn_item(
        &self,
        turn_context: &TurnContext,
        response_item: ResponseItem,
    ) {
        self.record_conversation_items(turn_context, std::slice::from_ref(&response_item))
            .await;
        if let Some(item) = parse_turn_item(&response_item) {
            self.emit_turn_item_started(turn_context, &item).await;
            self.emit_turn_item_completed(turn_context, item).await;
        }
    }

    pub(crate) async fn record_user_prompt_and_emit_turn_item(
        &self,
        turn_context: &TurnContext,
        input: &[UserInput],
        response_item: ResponseItem,
    ) {
        self.record_conversation_items(turn_context, std::slice::from_ref(&response_item))
            .await;
        self.emit_user_prompt_turn_item(turn_context, input).await;
    }

    pub(crate) async fn record_initial_user_prompt(
        &self,
        turn_context: &TurnContext,
        input: &[UserInput],
        response_item: ResponseItem,
        unrecorded_input: &tokio::sync::Mutex<Vec<UserInput>>,
    ) {
        {
            let mut unrecorded = unrecorded_input.lock().await;
            let mut state = self.state.lock().await;
            state.record_items(
                std::iter::once(&response_item),
                turn_context.truncation_policy,
            );
            unrecorded.clear();
        }
        self.persist_rollout_response_items(std::slice::from_ref(&response_item))
            .await;
        self.send_raw_response_items(turn_context, std::slice::from_ref(&response_item))
            .await;
        self.emit_user_prompt_turn_item(turn_context, input).await;
    }

    /// Pop and record one pending item for `turn_context` while keeping any
    /// remaining queued items in `turn_state` until their own turn to record.
    pub(crate) async fn record_next_pending_input(&self, turn_context: &TurnContext) -> bool {
        let response_item = {
            let active = self.active_turn.lock().await;
            let Some(at) = active
                .as_ref()
                .filter(|at| at.tasks.contains_key(&turn_context.sub_id))
            else {
                return false;
            };
            let mut ts = at.turn_state.lock().await;
            if !ts.has_pending_input() {
                return false;
            }
            let mut state = self.state.lock().await;
            let Some(pending) = ts.pop_pending_input() else {
                return false;
            };
            let response_item = ResponseItem::from(pending);
            state.record_items(
                std::iter::once(&response_item),
                turn_context.truncation_policy,
            );
            response_item
        };
        if matches!(
            response_item,
            ResponseItem::FunctionCallOutput { .. } | ResponseItem::CustomToolCallOutput { .. }
        ) {
            self.persist_task_responses(std::slice::from_ref(&response_item))
                .await;
        } else {
            self.persist_rollout_response_items(std::slice::from_ref(&response_item))
                .await;
        }
        self.send_raw_response_items(turn_context, std::slice::from_ref(&response_item))
            .await;
        if let Some(TurnItem::UserMessage(user_message)) = parse_turn_item(&response_item) {
            // TODO: move pending input to be UserInput only to keep TextElements.
            self.emit_user_prompt_turn_item(turn_context, &user_message.content)
                .await;
        }
        true
    }

    /// Atomically take and record a valid pending host notice for `turn_context`
    /// so an abort before history recording never consumes a one-shot notice id.
    pub(crate) async fn record_pending_host_notice(&self, turn_context: &TurnContext) {
        if !self.host_notice.has_pending() {
            return;
        }
        let (input, response_item) = {
            let active = self.active_turn.lock().await;
            if !active
                .as_ref()
                .is_some_and(|at| at.tasks.contains_key(&turn_context.sub_id))
            {
                return;
            }
            let mut state = self.state.lock().await;
            let Some(text) = self.host_notice.take(crate::host_notice::now_unix()) else {
                return;
            };
            let input = vec![UserInput::Text {
                text,
                text_elements: Vec::new(),
            }];
            let response_item = ResponseItem::from(
                crate::prompt_images::response_input_item_from_user_input(input.clone()),
            );
            state.record_items(
                std::iter::once(&response_item),
                turn_context.truncation_policy,
            );
            (input, response_item)
        };
        self.persist_rollout_response_items(std::slice::from_ref(&response_item))
            .await;
        self.send_raw_response_items(turn_context, std::slice::from_ref(&response_item))
            .await;
        self.emit_user_prompt_turn_item(turn_context, &input).await;
    }

    async fn emit_user_prompt_turn_item(&self, turn_context: &TurnContext, input: &[UserInput]) {
        let turn_item = TurnItem::UserMessage(UserMessageItem::new(input));
        self.emit_turn_item_started(turn_context, &turn_item).await;
        self.emit_turn_item_completed(turn_context, turn_item).await;
        self.ensure_rollout_materialized().await;
    }

    pub(crate) async fn notify_background_event(
        &self,
        turn_context: &TurnContext,
        message: impl Into<String>,
    ) {
        let event = EventMsg::BackgroundEvent(crate::protocol::BackgroundEventEvent {
            message: message.into(),
        });
        self.send_event(turn_context, event).await;
    }

    pub(crate) async fn notify_stream_error(
        &self,
        turn_context: &TurnContext,
        message: impl Into<String>,
        codex_error: crate::error::ChaosErr,
    ) {
        use chaos_ipc::protocol::ChaosErrorInfo;
        let additional_details = codex_error.to_string();
        let chaos_error_info = ChaosErrorInfo::ResponseStreamDisconnected {
            http_status_code: codex_error.http_status_code_value(),
        };
        let event = EventMsg::StreamError(crate::protocol::StreamErrorEvent {
            message: message.into(),
            chaos_error_info: Some(chaos_error_info),
            additional_details: Some(additional_details),
        });
        self.send_event(turn_context, event).await;
    }

    pub(crate) async fn maybe_warn_on_server_model_mismatch(
        self: &std::sync::Arc<Self>,
        turn_context: &std::sync::Arc<TurnContext>,
        server_model: String,
    ) -> bool {
        use chaos_ipc::protocol::WarningEvent;
        use tracing::info;
        use tracing::warn;

        let requested_model = turn_context.model_info.slug.clone();
        let server_model_normalized = server_model.to_ascii_lowercase();
        let requested_model_normalized = requested_model.to_ascii_lowercase();
        if server_model_normalized == requested_model_normalized {
            info!("server reported model {server_model} (matches requested model)");
            return false;
        }

        warn!("server reported model {server_model} while requested model was {requested_model}");

        let warning_message = format!(
            "Upstream rerouted this request from {requested_model} to {server_model}. The vendor did not honor your model selection."
        );

        self.send_event(
            turn_context,
            EventMsg::ModelReroute(crate::protocol::ModelRerouteEvent {
                from_model: requested_model.clone(),
                to_model: server_model.clone(),
                reason: crate::protocol::ModelRerouteReason::VendorDeclinedSelection,
            }),
        )
        .await;

        self.send_event(
            turn_context,
            EventMsg::Warning(WarningEvent {
                message: warning_message,
            }),
        )
        .await;
        // `server_model` is the provider's own text. The model reads this warning
        // as a system message, so it gets only words Chaos wrote.
        self.record_model_warning(
            format!(
                "Upstream rerouted this request to a model other than {requested_model}. \
                 The vendor did not honor your model selection."
            ),
            turn_context,
        )
        .await;
        true
    }

    pub(super) async fn send_raw_response_items(
        &self,
        turn_context: &TurnContext,
        items: &[ResponseItem],
    ) {
        for item in items {
            self.send_event(
                turn_context,
                EventMsg::RawResponseItem(RawResponseItemEvent { item: item.clone() }),
            )
            .await;
        }
    }
}

#[cfg(test)]
mod tests;
