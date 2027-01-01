use std::sync::Arc;

use crate::distill::InitialContextInjection;
use crate::distill::run_inline_auto_distill_task;
use crate::distill::should_use_remote_distill_task;
use crate::distill_remote::run_inline_remote_auto_distill_task;
use crate::error::ChaosErr;
use crate::error::Result as ChaosResult;
use chaos_ipc::models::ResponseItem;
use tracing::warn;

use super::super::Session;
use super::super::TurnContext;
use super::lifecycle::{TurnControlEvent, TurnLifecycle};

pub(super) async fn compact_before_follow_up(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    lifecycle: &mut TurnLifecycle,
) -> ChaosResult<()> {
    lifecycle.apply(TurnControlEvent::Compact);
    Box::pin(run_auto_compact(
        sess,
        turn_context,
        InitialContextInjection::BeforeLastUserMessage,
    ))
    .await?;
    lifecycle.apply(TurnControlEvent::Compacted);
    Ok(())
}

/// Budget the actual incoming message and settings before committing either.
/// This keeps a large new user message out of the summarization request.
///
/// Returns whether a compaction that was due waited for an unread notice. Hooks,
/// recall and queued input are added after this, so the caller checks again
/// before it samples.
pub(super) async fn prepare_turn_context(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    user_input: Option<&ResponseItem>,
) -> ChaosResult<bool> {
    let updates = sess.pending_context_updates(turn_context).await;
    let pending_tokens = updates
        .iter()
        .chain(user_input)
        .map(crate::context_manager::estimate_item_token_count)
        .fold(0i64, i64::saturating_add);
    let compacted = run_pre_sampling_compact(
        sess,
        turn_context,
        None,
        InitialContextInjection::DoNotInject,
        pending_tokens,
    )
    .await?;
    let held = !compacted
        && sess
            .allotment_status(turn_context, pending_tokens)
            .await
            .limit_reached;
    if compacted {
        // Compaction cleared the reference item; regenerate the full context.
        sess.record_context_updates_and_set_reference_context_item(turn_context)
            .await;
    } else {
        sess.record_prepared_context_updates(turn_context, &updates)
            .await;
    }
    Ok(held)
}

pub(super) async fn run_pre_sampling_compact(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    previous_context: Option<&Arc<TurnContext>>,
    initial_context_injection: InitialContextInjection,
    pending_tokens: i64,
) -> ChaosResult<bool> {
    if sess.compaction_requested(turn_context).await {
        run_auto_compact(sess, turn_context, initial_context_injection).await?;
        return Ok(true);
    }
    if !sess
        .should_run_pre_sampling_compact(turn_context, pending_tokens)
        .await
    {
        return Ok(false);
    }
    if !maybe_run_previous_model_inline_compact(
        sess,
        turn_context,
        previous_context,
        initial_context_injection,
    )
    .await?
    {
        run_auto_compact(sess, turn_context, initial_context_injection).await?;
    }
    Ok(true)
}

/// Runs pre-sampling compaction against the previous model when switching to a smaller
/// context-window model.
///
/// Returns `Ok(true)` when compaction ran successfully, `Ok(false)` when compaction was skipped
/// because the model/context-window preconditions were not met, and `Err(_)` only when compaction
/// was attempted and failed.
async fn maybe_run_previous_model_inline_compact(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    previous_context: Option<&Arc<TurnContext>>,
    initial_context_injection: InitialContextInjection,
) -> ChaosResult<bool> {
    let previous_model_turn_context = match previous_context {
        Some(previous) => Arc::clone(previous),
        None => {
            let Some(previous_turn_settings) = sess.previous_turn_settings().await else {
                return Ok(false);
            };
            Arc::new(
                turn_context
                    .with_model(previous_turn_settings.model, &sess.services.models_manager)
                    .await,
            )
        }
    };

    let Some(old_context_window) = previous_model_turn_context.model_context_window() else {
        return Ok(false);
    };
    let Some(new_context_window) = turn_context.model_context_window() else {
        return Ok(false);
    };
    let should_run = previous_model_turn_context.model_info.slug != turn_context.model_info.slug
        && old_context_window > new_context_window;
    if should_run {
        match run_auto_compact(
            sess,
            &previous_model_turn_context,
            initial_context_injection,
        )
        .await
        {
            Ok(()) => return Ok(true),
            // The previous model may no longer be accepted for distillation
            // requests; fall back to the current model rather than failing
            // the turn.
            Err(ChaosErr::InvalidRequest(message)) => {
                warn!(
                    previous_model = %previous_model_turn_context.model_info.slug,
                    current_model = %turn_context.model_info.slug,
                    %message,
                    "previous-model distillation rejected; retrying with current model"
                );
                sess.services.session_telemetry.counter(
                    "chaos.distill.model_fallback",
                    /*inc*/ 1,
                    &[("reason", "invalid_request")],
                );
                run_auto_compact(sess, turn_context, initial_context_injection).await?;
                return Ok(true);
            }
            Err(err) => return Err(err),
        }
    }
    Ok(false)
}

pub(super) async fn run_auto_compact(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    initial_context_injection: InitialContextInjection,
) -> ChaosResult<()> {
    if should_use_remote_distill_task(&turn_context.provider) {
        run_inline_remote_auto_distill_task(
            Arc::clone(sess),
            Arc::clone(turn_context),
            initial_context_injection,
        )
        .await?;
    } else {
        run_inline_auto_distill_task(
            Arc::clone(sess),
            Arc::clone(turn_context),
            initial_context_injection,
        )
        .await?;
    }
    Ok(())
}
