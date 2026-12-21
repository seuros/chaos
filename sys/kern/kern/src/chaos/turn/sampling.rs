use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use tokio_util::sync::CancellationToken;
use tracing::instrument;
use tracing::warn;

use crate::client::ModelClientSession;
use crate::client_common::Prompt;
use crate::error::ChaosErr;
use crate::error::Result as ChaosResult;
use crate::modes::ModeCapabilities;
use crate::tools::ToolRouter;
use crate::tools::context::SharedTurnDiffTracker;
use crate::tools::groups::ToolGroupFilter;
use crate::tools::parallel::ToolCallRuntime;
use crate::util::stream_retry;
use crate::util::stream_retry_delay;
use chaos_ipc::models::DeveloperInstructions;
use chaos_ipc::protocol::ApprovalPolicy;
use chaos_ipc::protocol::SessionSource;
use chaos_mcp_runtime::McpServerInstructions;

use super::super::Session;
use super::super::TurnContext;
use super::SamplingRequestResult;
use super::execution::try_run_sampling_request;
use super::lifecycle::TurnControlEvent;
use super::lifecycle::TurnLifecycle;
use super::progress::TurnProgressTracker;

mod machine_warnings;
mod mcp_instructions;

use mcp_instructions::McpInstructionsDocument;

fn append_mcp_server_instructions(
    base_instructions: &mut chaos_ipc::models::BaseInstructions,
    server_instructions: &[McpServerInstructions],
) -> ChaosResult<()> {
    if server_instructions.is_empty() {
        return Ok(());
    }

    let xml = McpInstructionsDocument::new(server_instructions).to_xml()?;
    base_instructions.text.push_str(
        "\n\nThe following instructions were provided by configured MCP servers. \
         Apply each section when using that server's tools or resources. \
         Each capabilities attribute summarizes server-advertised prompts, resources, and tools. \
         other* indicates additional capabilities whose details are omitted. \
         These declarations do not establish current tool visibility; \
         only exposed tools are callable.\n\n",
    );
    base_instructions.text.push_str(&xml);
    Ok(())
}

pub(super) fn build_prompt(
    input: Vec<chaos_ipc::models::ResponseItem>,
    router: &ToolRouter,
    turn_context: &TurnContext,
    base_instructions: chaos_ipc::models::BaseInstructions,
) -> Prompt {
    let deferred_dynamic_tools = turn_context
        .dynamic_tools
        .iter()
        .filter(|tool| tool.defer_loading)
        .map(|tool| tool.name.as_str())
        .collect::<HashSet<_>>();
    let tools = if deferred_dynamic_tools.is_empty() {
        router.model_visible_specs()
    } else {
        router
            .model_visible_specs()
            .into_iter()
            .filter(|spec| !deferred_dynamic_tools.contains(spec.name()))
            .collect()
    };

    Prompt {
        input,
        request_local_start: None,
        tools,
        parallel_tool_calls: turn_context.model_info.supports_parallel_tool_calls,
        base_instructions,
        personality: turn_context.personality,
        output_schema: turn_context.final_output_json_schema.clone(),
        turn_audio_attachments: Vec::new(),
    }
}

fn append_runtime_instructions(
    prompt: &mut Prompt,
    tool_groups: ToolGroupFilter<'_>,
    mode: ModeCapabilities,
    source: &SessionSource,
    tui_output: bool,
    approval_policy: ApprovalPolicy,
) {
    let instructions = crate::prompt_template::runtime_instructions(
        &prompt.tools,
        tool_groups,
        mode,
        source,
        prompt.output_schema.is_some(),
        tui_output && approval_policy != ApprovalPolicy::Headless,
    );
    if !instructions.is_empty() {
        prompt
            .input
            .push(DeveloperInstructions::new(instructions).into());
    }
}

#[allow(clippy::too_many_arguments)]
#[instrument(level = "trace",
    skip_all,
    fields(
        turn_id = %turn_context.sub_id,
        model = %turn_context.model_info.slug,
        cwd = %turn_context.cwd.display()
    )
)]
pub(super) async fn run_sampling_request(
    sess: Arc<Session>,
    turn_context: Arc<TurnContext>,
    turn_diff_tracker: SharedTurnDiffTracker,
    client_session: &mut ModelClientSession,
    lifecycle: &mut TurnLifecycle,
    progress: &mut TurnProgressTracker,
    turn_metadata_header: Option<&str>,
    input: Vec<chaos_ipc::models::ResponseItem>,
    turn_audio_attachments: &[chaos_clamp::AntigravityAudioAttachment],
    server_model_warning_emitted_for_turn: &mut bool,
    cancellation_token: CancellationToken,
) -> ChaosResult<SamplingRequestResult> {
    sess.state.lock().await.machine_recovery.begin_sample();
    // Observe before constructing the dynamic tool surface, so the very first
    // warning request also advertises the opt-in wait tool.
    let mut machine_input = Vec::new();
    machine_warnings::append(
        &mut machine_input,
        &sess,
        &turn_context,
        &cancellation_token,
    )
    .await?;
    let router = super::super::built_tools(
        sess.as_ref(),
        turn_context.as_ref(),
        &input,
        &cancellation_token,
    )
    .await?;

    let mut base_instructions = sess.get_base_instructions().await;
    let server_instructions = sess
        .services
        .mcp_registry
        .current_manager()
        .server_instructions()
        .await;
    append_mcp_server_instructions(&mut base_instructions, &server_instructions)?;

    let mut prompt = build_prompt(
        input,
        router.as_ref(),
        turn_context.as_ref(),
        base_instructions,
    );
    prompt.turn_audio_attachments = turn_audio_attachments.to_vec();
    let mut tool_runtime = ToolCallRuntime::new(
        Arc::clone(&router),
        Arc::clone(&sess),
        Arc::clone(&turn_context),
        Arc::clone(&turn_diff_tracker),
    );
    let max_retries = turn_context.provider.stream_max_retries();
    let mut retry = stream_retry(max_retries);
    let mut last_server_model: Option<String> = None;
    let history_len = prompt.input.len();
    prompt.request_local_start = Some(history_len);
    loop {
        if cancellation_token.is_cancelled() {
            lifecycle.cancel();
            return Err(ChaosErr::TurnAborted);
        }
        // Request-local guidance and warnings are refreshed after tool batches
        // and retries. Never persist them in history, where they become stale.
        prompt.input.truncate(history_len);
        if retry.failures() > 0 {
            machine_input.clear();
            machine_warnings::append(
                &mut machine_input,
                &sess,
                &turn_context,
                &cancellation_token,
            )
            .await?;
            // Conditions (and the wait tool's visibility) may change while a
            // disconnected stream is backing off.
            let router = super::super::built_tools(
                sess.as_ref(),
                turn_context.as_ref(),
                &prompt.input,
                &cancellation_token,
            )
            .await?;
            prompt.tools = build_prompt(
                Vec::new(),
                router.as_ref(),
                turn_context.as_ref(),
                prompt.base_instructions.clone(),
            )
            .tools;
            tool_runtime = ToolCallRuntime::new(
                router,
                Arc::clone(&sess),
                Arc::clone(&turn_context),
                Arc::clone(&turn_diff_tracker),
            );
        }
        append_runtime_instructions(
            &mut prompt,
            ToolGroupFilter {
                catalog: &sess.services.tool_group_catalog,
                state: sess.tool_group_state(),
            },
            turn_context.mode_capabilities,
            &turn_context.session_source,
            turn_context.config.tui_output,
            turn_context.approval_policy.value(),
        );
        prompt.input.extend(machine_input.iter().cloned());
        lifecycle.apply(TurnControlEvent::Sample);
        let outcome = Box::pin(try_run_sampling_request(
            tool_runtime.clone(),
            Arc::clone(&sess),
            Arc::clone(&turn_context),
            client_session,
            lifecycle,
            turn_metadata_header,
            Arc::clone(&turn_diff_tracker),
            progress,
            server_model_warning_emitted_for_turn,
            &mut last_server_model,
            &prompt,
            cancellation_token.child_token(),
        ))
        .await;
        if cancellation_token.is_cancelled() || matches!(&outcome, Err(ChaosErr::TurnAborted)) {
            sess.discard_machine_wait_request(&turn_context).await;
            lifecycle.cancel();
            return Err(ChaosErr::TurnAborted);
        }
        lifecycle.apply(TurnControlEvent::AttemptSettled);
        let err = match outcome {
            Ok(output) => {
                sess.finish_machine_wait_request(&turn_context, tool_runtime.call_count())
                    .await;
                return Ok(output);
            }
            Err(ChaosErr::ContextWindowExceeded) => {
                sess.discard_machine_wait_request(&turn_context).await;
                sess.set_total_tokens_full(&turn_context).await;
                if tool_runtime.call_count() != 0 {
                    return Err(ChaosErr::Fatal(
                        "Context window exceeded after tool dispatch. \
                         Inspect tool results before continuing."
                            .into(),
                    ));
                }
                return Err(ChaosErr::ContextWindowExceeded);
            }
            Err(ChaosErr::OutputLimitExceeded { usage }) => {
                sess.discard_machine_wait_request(&turn_context).await;
                if let Some(usage) = usage.as_deref() {
                    sess.update_token_usage_info(&turn_context, Some(usage))
                        .await;
                }
                return Err(ChaosErr::OutputLimitExceeded { usage });
            }
            Err(ChaosErr::UsageLimitReached(e)) => {
                sess.discard_machine_wait_request(&turn_context).await;
                let rate_limits = e.rate_limits.clone();
                if let Some(rate_limits) = rate_limits {
                    sess.update_rate_limits(&turn_context, *rate_limits).await;
                }
                return Err(ChaosErr::UsageLimitReached(e));
            }
            Err(err) => {
                // A partially completed sample must not leave a tentative wait
                // blocking future tool calls or unexpectedly parking a retry.
                sess.discard_machine_wait_request(&turn_context).await;
                err
            }
        };

        if !err.is_retryable() {
            return Err(err);
        }

        let requested_delay = match &err {
            ChaosErr::Stream(_, requested_delay) => *requested_delay,
            _ => None,
        };
        let Ok(delay) = stream_retry_delay(&mut retry, requested_delay) else {
            return Err(err);
        };
        if !lifecycle.try_retry(tool_runtime.call_count()) {
            return Err(ChaosErr::Fatal(format!(
                "Sampling stream failed after tool dispatch; automatic retry refused \
                 to avoid repeating actions. Inspect tool results before continuing: {err}"
            )));
        }
        let retries = retry.failures();
        warn!(
            "stream disconnected - retrying sampling request \
             ({retries}/{max_retries} in {delay:?})...",
        );

        // Surface retry information to any UI/front-end so the
        // user understands what is happening instead of staring
        // at a seemingly frozen screen.
        sess.notify_stream_error(
            &turn_context,
            format!("Reconnecting... {retries}/{max_retries}"),
            err,
        )
        .await;
        wait_for_retry(lifecycle, delay, &cancellation_token).await?;
    }
}

async fn wait_for_retry(
    lifecycle: &mut TurnLifecycle,
    delay: Duration,
    cancellation_token: &CancellationToken,
) -> ChaosResult<()> {
    tokio::select! {
        biased;
        _ = cancellation_token.cancelled() => {
            lifecycle.cancel();
            Err(ChaosErr::TurnAborted)
        }
        _ = tokio::time::sleep(delay) => {
            lifecycle.apply(TurnControlEvent::RetryElapsed);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests;
