use std::sync::Arc;

use crate::ModelProviderInfo;
use crate::Prompt;
#[cfg(test)]
use crate::chaos::PreviousTurnSettings;
use crate::chaos::Session;
use crate::chaos::TurnContext;
use crate::chaos::get_last_assistant_message_from_turn;
use crate::client::ModelClientSession;
use crate::client_common::ResponseEvent;
use crate::error::ChaosErr;
use crate::error::Result as ChaosResult;
use crate::prompt_images::response_input_item_from_user_input;
use crate::protocol::CompactedItem;
use crate::protocol::EventMsg;
use crate::protocol::TurnStartedEvent;
use crate::protocol::WarningEvent;
use crate::util::stream_retry;
use crate::util::stream_retry_delay;
use chaos_ipc::items::ContextCompactionItem;
use chaos_ipc::items::TurnItem;
use chaos_ipc::models::ResponseInputItem;
#[cfg(test)]
use chaos_ipc::models::ResponseItem;
use chaos_ipc::user_input::UserInput;
use rama::futures::prelude::*;
use tracing::error;
use tracing::warn;

pub use chaos_context::distill::InitialContextInjection;
pub use chaos_context::distill::SUMMARIZATION_PROMPT;
pub use chaos_context::distill::SUMMARY_PREFIX;
pub use chaos_context::distill::build_compacted_history;
pub use chaos_context::distill::collect_user_messages;
pub use chaos_context::distill::content_items_to_text;
pub use chaos_context::distill::insert_initial_context_before_last_real_user_or_summary;
pub use chaos_context::distill::is_summary_message;

pub(crate) fn should_use_remote_distill_task(provider: &ModelProviderInfo) -> bool {
    provider.is_openai()
}

pub(crate) async fn run_inline_auto_distill_task(
    sess: Arc<Session>,
    turn_context: Arc<TurnContext>,
    initial_context_injection: InitialContextInjection,
) -> ChaosResult<()> {
    let prompt = turn_context.compact_prompt().to_string();
    let input = vec![UserInput::Text {
        text: prompt,
        // Compaction prompt is synthesized; no UI element ranges to preserve.
        text_elements: Vec::new(),
    }];

    run_distill_task_inner(sess, turn_context, input, initial_context_injection).await?;
    Ok(())
}

pub(crate) async fn run_distill_task(
    sess: Arc<Session>,
    turn_context: Arc<TurnContext>,
    input: Vec<UserInput>,
) -> ChaosResult<()> {
    let start_event = EventMsg::TurnStarted(TurnStartedEvent {
        turn_id: turn_context.sub_id.clone(),
        model_context_window: turn_context.model_context_window(),
        collaboration_mode_kind: turn_context.collaboration_mode.mode,
    });
    sess.send_event(&turn_context, start_event).await;
    run_distill_task_inner(
        sess.clone(),
        turn_context,
        input,
        InitialContextInjection::DoNotInject,
    )
    .await
}

async fn run_distill_task_inner(
    sess: Arc<Session>,
    turn_context: Arc<TurnContext>,
    input: Vec<UserInput>,
    initial_context_injection: InitialContextInjection,
) -> ChaosResult<()> {
    let compaction_item = TurnItem::ContextCompaction(ContextCompactionItem::new());
    sess.emit_turn_item_started(&turn_context, &compaction_item)
        .await;
    let initial_input_for_turn: ResponseInputItem = response_input_item_from_user_input(input);

    let mut history = sess.clone_history().await;
    history.record_items(
        &[initial_input_for_turn.into()],
        turn_context.truncation_policy,
    );

    let base_instructions = sess.get_base_instructions().await;
    let mut truncated_count =
        crate::distill_remote::trim_function_call_history_to_fit_context_window(
            &mut history,
            &turn_context,
            &base_instructions,
        );

    let mut margin_percent = 1;
    let max_retries = turn_context.provider.stream_max_retries();
    let mut retry = stream_retry(max_retries);
    let mut client_session = sess
        .services
        .model_client
        .for_provider(
            &turn_context.config.model_provider_id,
            &turn_context.provider,
        )?
        .new_session();
    // Reuse one client session so turn-scoped state (sticky routing, websocket incremental
    // request tracking)
    // survives retries within this compact turn.

    loop {
        // Clone is required because of the loop
        let turn_input = history
            .clone()
            .for_prompt(&turn_context.model_info.input_modalities);
        let turn_input_len = turn_input.len();
        let prompt = Prompt {
            input: turn_input,
            base_instructions: base_instructions.clone(),
            personality: turn_context.personality,
            ..Default::default()
        };
        let turn_metadata_header = turn_context.turn_metadata_state.current_header_value();
        let attempt_result = drain_to_completed(
            &sess,
            turn_context.as_ref(),
            &mut client_session,
            Some(turn_metadata_header.as_str()),
            &prompt,
        )
        .await;

        match attempt_result {
            Ok(()) => {
                if truncated_count > 0 {
                    sess.notify_background_event(
                        turn_context.as_ref(),
                        format!(
                            "Trimmed {truncated_count} older thread item(s) \
                             before compacting so the prompt fits the model context window."
                        ),
                    )
                    .await;
                }
                break;
            }
            Err(ChaosErr::Interrupted) => {
                return Err(ChaosErr::Interrupted);
            }
            Err(ChaosErr::InvalidEncryptedContent(message))
                if history.drop_encrypted_reasoning() =>
            {
                warn!(
                    %message,
                    "provider rejected encrypted reasoning; dropped it from history \
                     and retrying compaction"
                );
                sess.drop_encrypted_reasoning().await;
                continue;
            }
            Err(e @ ChaosErr::ContextWindowExceeded) => {
                if turn_input_len > 1 && history.raw_items().len() > 1 {
                    // Estimates can undercount provider overhead. Increase headroom
                    // after repeated rejections, even without a known window.
                    let removed = history.trim_after_overflow(
                        &base_instructions,
                        turn_context.model_context_window(),
                        margin_percent,
                    );
                    error!(removed, "Context window exceeded while compacting: {e}");
                    truncated_count += removed;
                    margin_percent = (margin_percent * 2).min(16);
                    retry.succeeded();
                    continue;
                }
                sess.set_total_tokens_full(turn_context.as_ref()).await;
                let event = EventMsg::Error(e.to_error_event(/*message_prefix*/ None));
                sess.send_event(&turn_context, event).await;
                return Err(e);
            }
            Err(e @ ChaosErr::OutputLimitExceeded { .. }) => {
                // An incomplete summary must not replace the original conversation.
                sess.send_event(
                    &turn_context,
                    EventMsg::Error(e.to_error_event(Some("Compaction stopped".into()))),
                )
                .await;
                return Err(e);
            }
            Err(e) => {
                if let Ok(delay) = stream_retry_delay(&mut retry, None) {
                    sess.notify_stream_error(
                        turn_context.as_ref(),
                        format!("Reconnecting... {}/{max_retries}", retry.failures()),
                        e,
                    )
                    .await;
                    tokio::time::sleep(delay).await;
                    continue;
                } else {
                    let event = EventMsg::Error(e.to_error_event(/*message_prefix*/ None));
                    sess.send_event(&turn_context, event).await;
                    return Err(e);
                }
            }
        }
    }

    let history_snapshot = sess.clone_history().await;
    let history_items = history_snapshot.raw_items();
    let summary_suffix = get_last_assistant_message_from_turn(history_items).unwrap_or_default();
    let summary_text = format!("{SUMMARY_PREFIX}\n{summary_suffix}");
    let user_messages = collect_user_messages(history_items);

    let mut new_history = build_compacted_history(Vec::new(), &user_messages, &summary_text);

    if matches!(
        initial_context_injection,
        InitialContextInjection::BeforeLastUserMessage
    ) {
        let initial_context = sess.build_initial_context(turn_context.as_ref()).await;
        new_history =
            insert_initial_context_before_last_real_user_or_summary(new_history, initial_context);
    }
    let reference_context_item = match initial_context_injection {
        InitialContextInjection::DoNotInject => None,
        InitialContextInjection::BeforeLastUserMessage => Some(turn_context.to_turn_context_item()),
    };
    let compacted_item = CompactedItem {
        message: summary_text.clone(),
        replacement_history: new_history.clone(),
    };
    sess.replace_compacted_history(new_history, reference_context_item, compacted_item)
        .await;
    sess.recompute_token_usage(&turn_context).await;

    sess.emit_turn_item_completed(&turn_context, compaction_item)
        .await;
    let warning = EventMsg::Warning(WarningEvent {
        message: "Heads up: Long threads and multiple compactions can cause the model to be \
                  less accurate. Start a new thread when possible to keep threads small and \
                  targeted."
            .to_string(),
    });
    sess.send_event(&turn_context, warning).await;
    Ok(())
}

async fn drain_to_completed(
    sess: &Session,
    turn_context: &TurnContext,
    client_session: &mut ModelClientSession,
    turn_metadata_header: Option<&str>,
    prompt: &Prompt,
) -> ChaosResult<()> {
    let model_request = sess.record_provider_request_started(turn_context).await;
    let mut stream = client_session
        .stream_accounted(
            &turn_context.sub_id,
            chaos_journald::InvocationPurpose::Compaction,
            prompt,
            &turn_context.model_info,
            &turn_context.session_telemetry,
            turn_context.reasoning_effort,
            turn_context.reasoning_summary,
            turn_context.config.service_tier,
            turn_metadata_header,
        )
        .await?;
    loop {
        let maybe_event = stream.next().await;
        let Some(event) = maybe_event else {
            return Err(ChaosErr::Stream(
                "stream closed before response.completed".into(),
                None,
            ));
        };
        match event {
            Ok(ResponseEvent::OutputItemDone(item)) => {
                sess.record_into_history(std::slice::from_ref(&item), turn_context)
                    .await;
            }
            Ok(ResponseEvent::ServerReasoningIncluded(included)) => {
                sess.set_server_reasoning_included(included).await;
            }
            Ok(ResponseEvent::RateLimits(snapshot)) => {
                sess.update_rate_limits(turn_context, snapshot).await;
            }
            Ok(ResponseEvent::Completed { token_usage, .. }) => {
                model_request.finish(token_usage.as_ref());
                sess.update_token_usage_info(turn_context, token_usage.as_ref())
                    .await;
                return Ok(());
            }
            Ok(_) => continue,
            Err(e) => return Err(e),
        }
    }
}

#[cfg(test)]
mod tests;
