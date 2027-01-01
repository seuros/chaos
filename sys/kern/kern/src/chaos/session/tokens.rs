use std::sync::LazyLock;
use std::time::Duration;
use std::time::Instant;

use chaos_ipc::models::BaseInstructions;
use chaos_ipc::models::ContentItem;
use chaos_ipc::models::DeveloperInstructions;
use chaos_ipc::models::ResponseItem;
use chaos_ipc::protocol::TokenCountEvent;
use chaos_ipc::protocol::TokenUsage;
use chaos_ipc::protocol::TokenUsageInfo;
use throttle_machines::GcraPolicy;
use throttle_machines::KeyedGcra;

use crate::context_manager::TotalTokenUsageBreakdown;

use super::Session;
use crate::chaos::TurnContext;

pub(crate) const DISTILLATION_RESERVE_TOKENS: i64 = 20_000;

const RATE_SNAPSHOT_POLICY: GcraPolicy =
    match GcraPolicy::new(Duration::from_secs(1), Duration::ZERO) {
        Some(policy) => policy,
        None => panic!("one rate limit snapshot per second is a valid GCRA policy"),
    };

fn deferral_ceiling_for_windows(
    raw_context_window: i64,
    effective_context_window: i64,
) -> Option<i64> {
    let raw_safety_ceiling = raw_context_window.saturating_mul(9).saturating_div(10);
    let distillation_ceiling = effective_context_window.saturating_sub(DISTILLATION_RESERVE_TOKENS);
    Some(raw_safety_ceiling.min(distillation_ceiling)).filter(|ceiling| *ceiling > 0)
}

/// A deferral buys one more reflex reserve past the configured compaction
/// limit, never the rest of the window: a limit set well below the window
/// (a 400k limit on a 1M model) must still mean something after `defer_once`.
/// The window-derived safety ceiling stays binding when it is lower.
///
/// Only the total-context scope is bounded this way. Under `body-after-prefix`
/// the limit is relative to a pressure-window baseline that is not persisted
/// across processes, so a ceiling derived from it could not be re-derived on
/// resume and a freshly granted deferral would be dropped; that scope keeps the
/// window-derived ceiling.
fn deferral_ceiling_for_limits(
    raw_context_window: i64,
    effective_context_window: i64,
    compaction_token_limit: Option<i64>,
    scope: chaos_context::allotment::Scope,
) -> Option<i64> {
    let window_ceiling =
        deferral_ceiling_for_windows(raw_context_window, effective_context_window)?;
    let (chaos_context::allotment::Scope::Total, Some(compaction_token_limit)) =
        (scope, compaction_token_limit)
    else {
        return Some(window_ceiling);
    };
    let limit_ceiling = compaction_token_limit.saturating_add(compaction_reflex_reserve(
        effective_context_window,
        compaction_token_limit,
    ));
    Some(window_ceiling.min(limit_ceiling)).filter(|ceiling| *ceiling > 0)
}

/// The absolute active-token ceiling a `defer_once` may run to.
pub(crate) fn compaction_deferral_ceiling(turn_context: &TurnContext) -> Option<i64> {
    let raw_context_window = turn_context.model_info.context_window?;
    let effective_context_window = turn_context.model_context_window()?;
    deferral_ceiling_for_limits(
        raw_context_window,
        effective_context_window,
        turn_context.model_info.auto_compact_token_limit(),
        turn_context.config.model_auto_compact_token_limit_scope,
    )
}

fn compaction_reflex_reserve(context_window: i64, compaction_token_limit: i64) -> i64 {
    let soft_to_hard_gap = context_window.saturating_sub(compaction_token_limit).max(1);
    let proportional_lead = compaction_token_limit.saturating_div(4).max(1);
    soft_to_hard_gap.min(proportional_lead)
}

fn compaction_reflex_due(remaining: i64, context_window: i64, compaction_token_limit: i64) -> bool {
    remaining <= compaction_reflex_reserve(context_window, compaction_token_limit)
}

fn compaction_reflex_follow_up_allowed(active_tokens: i64, deferral_ceiling: i64) -> bool {
    active_tokens < deferral_ceiling
}

/// Whether the agent can still read the reflex before compaction runs: either
/// the limit has not been reached, or there is room for one more iteration.
fn compaction_reflex_can_deliver(
    limit_reached: bool,
    active_tokens: i64,
    deferral_ceiling: Option<i64>,
) -> bool {
    !limit_reached
        || deferral_ceiling
            .is_some_and(|ceiling| compaction_reflex_follow_up_allowed(active_tokens, ceiling))
}

/// Maximum active tokens at which an unread `<compaction_reflex>` may hold off
/// pre-sampling compaction for one step so the model can read the notice first.
///
/// Caps at the tighter of one reflex reserve past the ordinary compaction
/// threshold (so a low configured limit such as 400k on a 1M model still binds)
/// and `min(effective_context_window, 95% of raw_context_window)` (so small
/// windows where `deferral_ceiling <= limit` still get one safe step while
/// never crowding the raw context window).
pub(crate) fn unread_reflex_step_ceiling(
    scope: chaos_context::allotment::Scope,
    raw_context_window: i64,
    effective_context_window: i64,
    compaction_token_limit: i64,
    baseline: Option<i64>,
) -> Option<i64> {
    let hard_step_cap =
        effective_context_window.min(raw_context_window.saturating_mul(95).saturating_div(100));
    let soft_threshold = match scope {
        chaos_context::allotment::Scope::Total => {
            compaction_token_limit.min(effective_context_window)
        }
        chaos_context::allotment::Scope::BodyAfterPrefix => baseline
            .map(|base| base.saturating_add(compaction_token_limit))
            .unwrap_or(effective_context_window)
            .min(effective_context_window),
    };
    let reserve = compaction_reflex_reserve(effective_context_window, compaction_token_limit);
    Some(hard_step_cap.min(soft_threshold.saturating_add(reserve))).filter(|ceiling| *ceiling > 0)
}

fn is_compaction_reflex_for_window(text: &str, window_number: u64) -> bool {
    let Some(rest) = text.strip_prefix("<compaction_reflex window_id=\"") else {
        return false;
    };
    let Some((window_id, after_id)) = rest.split_once("\" window_number=\"") else {
        return false;
    };
    if window_id.is_empty() || window_id.contains(['"', '\n']) {
        return false;
    }
    let expected_suffix = format!("{window_number}\">\n");
    after_id.starts_with(&expected_suffix) && text.ends_with("\n</compaction_reflex>")
}

pub(crate) fn items_contain_compaction_reflex_for_window(
    items: &[ResponseItem],
    window_number: u64,
) -> bool {
    items.iter().any(|item| match item {
        ResponseItem::Message { role, content, .. } if role == "system" => {
            content.iter().any(|content| match content {
                chaos_ipc::models::ContentItem::InputText { text } => {
                    is_compaction_reflex_for_window(text, window_number)
                }
                _ => false,
            })
        }
        _ => false,
    })
}

/// Active tokens at which compaction runs when nothing defers it. Under
/// `body-after-prefix` this moves with the window baseline and can sit above
/// the deferral ceiling.
pub(crate) fn ordinary_compaction_tokens(
    scope: chaos_context::allotment::Scope,
    active_tokens: i64,
    baseline: Option<i64>,
    compaction_token_limit: i64,
    context_window: i64,
) -> i64 {
    let remaining = chaos_context::allotment::status(
        scope,
        active_tokens,
        baseline,
        chaos_context::allotment::Limits {
            auto_distill_token_limit: Some(compaction_token_limit),
            context_window: Some(context_window),
            deferral_ceiling: None,
        },
        false,
    )
    .tokens_until_distillation
    .unwrap_or(0);
    active_tokens.saturating_add(remaining)
}

/// Whether `defer_once` would move compaction later than it would otherwise
/// run. The reflex offer and the `compaction_control` handler both use this, so
/// neither promises or accepts a deferral that would bring compaction forward.
pub(crate) fn compaction_deferral_extends(
    deferral_ceiling: i64,
    ordinary_compaction_tokens: i64,
) -> bool {
    deferral_ceiling > ordinary_compaction_tokens
}

/// The compaction timing choices a reflex describes to the agent.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CompactionControlOffer {
    None,
    /// There is no safe room to postpone compaction, so only `compact_now`
    /// would be accepted.
    CompactNow,
    DeferOrCompact,
}

fn compaction_reflex_header(window_id: &str, window_number: u64) -> String {
    format!("<compaction_reflex window_id=\"{window_id}\" window_number=\"{window_number}\">\n")
}

/// Whether reconstructed history already carries the kernel-injected compaction
/// reflex for `(window_id, window_number)`.
///
/// Matching `role == "system"` plus both `window_id` and `window_number` means:
/// - a resumed process sees its own surviving reflex and restores `reminder_claimed`;
/// - a rolled-back turn or newer compaction window clears the claim;
/// - a fork (whose derived `window_id` differs from the parent's) gets a fresh
///   claim, even if the fork is resumed again before emitting its own reflex;
/// - user, assistant, or tool content cannot spoof a reflex claim.
pub(crate) fn history_has_compaction_reflex(
    items: &[ResponseItem],
    window_id: &str,
    window_number: u64,
) -> bool {
    let header = compaction_reflex_header(window_id, window_number);
    items.iter().any(|item| match item {
        ResponseItem::Message { role, content, .. } if role == "system" => {
            content.iter().any(|content| match content {
                ContentItem::InputText { text } => {
                    text.starts_with(&header) && text.ends_with("\n</compaction_reflex>")
                }
                _ => false,
            })
        }
        _ => false,
    })
}

#[allow(clippy::too_many_arguments)]
fn compaction_reflex_instructions(
    window_id: &str,
    window_number: u64,
    active_tokens: i64,
    tokens_until_compaction: i64,
    compaction_token_limit: i64,
    context_window: i64,
    control_offer: CompactionControlOffer,
    title_review_guidance: Option<&str>,
) -> String {
    let control_guidance = match control_offer {
        CompactionControlOffer::DeferOrCompact => format!(
            "You have bounded timing control for this pressure window. If you need a little more room after continuity work, call `compaction_control` with action `defer_once` and window_id `{window_id}`. You may instead request `compact_now`. Doing neither means normal automatic compaction will proceed. A deferral is one-time and cannot override Chaos's fixed safety ceiling.\n\n"
        ),
        // No window_id: `compact_now` does not need one.
        CompactionControlOffer::CompactNow => "Compaction cannot be postponed any further in this window. If you would rather compact at a point you choose, call `compaction_control` with action `compact_now` after continuity work. Otherwise normal automatic compaction will proceed.\n\n".to_string(),
        CompactionControlOffer::None => String::new(),
    };
    let header = compaction_reflex_header(window_id, window_number);
    let title_review_guidance = title_review_guidance
        .map(|guidance| format!("{guidance}\n\n"))
        .unwrap_or_default();
    format!(
        "{header}\
Automatic context compaction is approaching. This notice is for you, the continuing agent, not merely for the user.\n\n\
Current context: approximately {active_tokens} active tokens.\n\
Automatic compaction threshold: {compaction_token_limit} tokens.\n\
Effective input window: {context_window} tokens.\n\
Estimated tokens remaining before automatic compaction: {tokens_until_compaction}.\n\n\
Before continuing substantive work, pause and consider whether anything should be preserved across compaction. Use your normal tools now to perform any continuity practices required by your existing instructions: for example, recording current commitments or operational state, updating memory, or writing a personal journal entry when there is genuine narrative shape. Do not manufacture memories or journal entries when your instructions say no action is warranted. Do not substitute a generic user-facing summary for the practices available to you.\n\n\
{title_review_guidance}\
{control_guidance}\
After completing or deliberately declining those actions, continue the current turn normally.\n\
</compaction_reflex>"
    )
}

struct AllotmentSnapshot {
    status: chaos_context::allotment::AllotmentStatus,
    active_tokens: i64,
    baseline: Option<i64>,
    deferred: bool,
}

impl Session {
    fn allotment_snapshot_locked(
        state: &mut crate::state::SessionState,
        turn_context: &TurnContext,
        pending_tokens: i64,
    ) -> AllotmentSnapshot {
        let mut active_tokens = state.get_total_token_usage(state.server_reasoning_included());
        // A first prompt cannot be made smaller by summarizing empty history.
        if !state.history.raw_items().is_empty() {
            active_tokens = active_tokens.saturating_add(pending_tokens);
        }
        let baseline = state
            .pressure
            .baseline()
            .map(chaos_context::pressure::Baseline::tokens);
        let effective_context_window = turn_context.model_context_window();
        let control_is_current = match state.pressure.control() {
            chaos_context::pressure::Control::Deferred(deferral) => {
                deferral.model == turn_context.model_info.slug
                    && Some(deferral.effective_context_window) == effective_context_window
                    && Some(deferral.ceiling) == compaction_deferral_ceiling(turn_context)
            }
            chaos_context::pressure::Control::CompactRequested(request) => {
                request.model == turn_context.model_info.slug
                    && Some(request.effective_context_window) == effective_context_window
            }
            chaos_context::pressure::Control::Normal => true,
        };
        if !control_is_current {
            state
                .pressure
                .restore_control(chaos_context::pressure::Control::Normal);
        }
        let deferred = matches!(
            state.pressure.control(),
            chaos_context::pressure::Control::Deferred(_)
        );
        let status = chaos_context::allotment::status(
            turn_context.config.model_auto_compact_token_limit_scope,
            active_tokens,
            baseline,
            chaos_context::allotment::Limits {
                auto_distill_token_limit: turn_context.model_info.auto_compact_token_limit(),
                context_window: effective_context_window,
                deferral_ceiling: compaction_deferral_ceiling(turn_context),
            },
            deferred,
        );
        AllotmentSnapshot {
            status,
            active_tokens,
            baseline,
            deferred,
        }
    }

    /// Measures the current context load against the model's allotments,
    /// honoring the configured scope and the current pressure-window baseline.
    pub(crate) async fn allotment_status(
        &self,
        turn_context: &TurnContext,
        pending_tokens: i64,
    ) -> chaos_context::allotment::AllotmentStatus {
        let mut state = self.state.lock().await;
        Self::allotment_snapshot_locked(&mut state, turn_context, pending_tokens).status
    }

    /// Whether pre-sampling automatic compaction should run for the current
    /// context load plus `pending_tokens`.
    ///
    /// When the current pressure window has an unread `<compaction_reflex>`
    /// sitting after the last model output and there is still safe headroom for
    /// one sampling step, hold off pre-sampling compaction until the agent has
    /// answered it, instead of compacting the notice away unread. A step that
    /// records no model output leaves the notice unread, so the next holds off
    /// again; the step ceiling bounds that.
    ///
    /// With no model output in history there is no hold: later additions could
    /// not be measured against the ceiling.
    pub(crate) async fn should_run_pre_sampling_compact(
        &self,
        turn_context: &TurnContext,
        pending_tokens: i64,
    ) -> bool {
        let mut state = self.state.lock().await;
        let snapshot = Self::allotment_snapshot_locked(&mut state, turn_context, pending_tokens);
        if !snapshot.status.limit_reached {
            return false;
        }
        if snapshot.deferred {
            return true;
        }
        let has_unread_reflex = items_contain_compaction_reflex_for_window(
            state.history.items_after_last_model_generated_item(),
            state.pressure.window_number(),
        );
        if !has_unread_reflex {
            return true;
        }
        let step_ceiling = match (
            turn_context.model_info.context_window,
            turn_context.model_context_window(),
            turn_context.model_info.auto_compact_token_limit(),
        ) {
            (Some(raw), Some(effective), Some(limit)) => unread_reflex_step_ceiling(
                turn_context.config.model_auto_compact_token_limit_scope,
                raw,
                effective,
                limit,
                snapshot.baseline,
            ),
            _ => None,
        };
        !step_ceiling.is_some_and(|ceiling| snapshot.active_tokens < ceiling)
    }

    /// Inject a model-visible, tool-compatible continuity reflex at most once
    /// per pressure window when the session enters the reserve band before
    /// automatic compaction.
    pub(crate) async fn maybe_inject_compaction_reflex(
        &self,
        turn_context: &TurnContext,
    ) -> (chaos_context::allotment::AllotmentStatus, bool, bool) {
        let (allotment, instructions, follow_up_allowed) = {
            let mut state = self.state.lock().await;
            let active_tokens = state.get_total_token_usage(state.server_reasoning_included());
            let baseline = state
                .pressure
                .baseline()
                .map(chaos_context::pressure::Baseline::tokens);
            let compaction_token_limit = turn_context.model_info.auto_compact_token_limit();
            let context_window = turn_context.model_context_window();
            let deferral_ceiling = compaction_deferral_ceiling(turn_context);
            let deferred = matches!(
                state.pressure.control(),
                chaos_context::pressure::Control::Deferred(deferral)
                    if deferral.model == turn_context.model_info.slug
                        && Some(deferral.effective_context_window) == context_window
                        && Some(deferral.ceiling) == deferral_ceiling
            );
            let allotment = chaos_context::allotment::status(
                turn_context.config.model_auto_compact_token_limit_scope,
                active_tokens,
                baseline,
                chaos_context::allotment::Limits {
                    auto_distill_token_limit: compaction_token_limit,
                    context_window,
                    deferral_ceiling,
                },
                deferred,
            );

            let instructions = match (
                compaction_token_limit,
                context_window,
                allotment.tokens_until_distillation,
            ) {
                (Some(compaction_token_limit), Some(context_window), Some(remaining))
                    if compaction_reflex_due(remaining, context_window, compaction_token_limit)
                        && compaction_reflex_can_deliver(
                            allotment.limit_reached,
                            active_tokens,
                            deferral_ceiling,
                        )
                        && state.pressure.claim_reminder() =>
                {
                    let title_review_guidance = if super::super::title_reflex::title_review_enabled(
                        turn_context.config.terminal_title,
                        &state.session_configuration.session_source,
                    ) {
                        let process_name = state.session_configuration.process_name.clone();
                        state
                            .session_title_reflex
                            .claim_for_compaction(active_tokens)
                            .map(|trigger| {
                                super::super::title_reflex::title_review_instructions(
                                    process_name.as_deref(),
                                    trigger,
                                )
                            })
                    } else {
                        None
                    };
                    let control_offer = match turn_context.config.agent_compaction_control {
                        crate::config::AgentCompactionControl::Bounded
                            // A resumed window can hold a spent deferral whose
                            // control was dropped by a model change.
                            if !state.pressure.deferral_used()
                                && deferral_ceiling.is_some_and(|ceiling| {
                                    compaction_deferral_extends(
                                        ceiling,
                                        ordinary_compaction_tokens(
                                            turn_context
                                                .config
                                                .model_auto_compact_token_limit_scope,
                                            active_tokens,
                                            baseline,
                                            compaction_token_limit,
                                            context_window,
                                        ),
                                    )
                                }) =>
                        {
                            CompactionControlOffer::DeferOrCompact
                        }
                        crate::config::AgentCompactionControl::Bounded => {
                            CompactionControlOffer::CompactNow
                        }
                        crate::config::AgentCompactionControl::Disabled => {
                            CompactionControlOffer::None
                        }
                    };
                    Some((
                        compaction_reflex_instructions(
                            &state.pressure.window_id().to_string(),
                            state.pressure.window_number(),
                            active_tokens,
                            remaining,
                            compaction_token_limit,
                            context_window,
                            control_offer,
                            title_review_guidance.as_deref(),
                        ),
                        control_offer,
                    ))
                }
                _ => None,
            };
            let follow_up_allowed = instructions.is_some()
                && deferral_ceiling.is_some_and(|ceiling| {
                    compaction_reflex_follow_up_allowed(active_tokens, ceiling)
                });
            (allotment, instructions, follow_up_allowed)
        };

        let injected = if let Some((instructions, control_offer)) = instructions {
            let item: ResponseItem = DeveloperInstructions::new(instructions).into();
            self.record_conversation_items(turn_context, &[item]).await;
            if control_offer != CompactionControlOffer::None {
                self.services
                    .session_telemetry
                    .counter("chaos.compaction.control_offered", 1, &[]);
            }
            true
        } else {
            false
        };
        (allotment, injected, follow_up_allowed)
    }

    pub(crate) async fn compaction_requested(&self, turn_context: &TurnContext) -> bool {
        let mut state = self.state.lock().await;
        let effective_context_window = turn_context.model_context_window();
        match state.pressure.control() {
            chaos_context::pressure::Control::CompactRequested(request)
                if request.model == turn_context.model_info.slug
                    && Some(request.effective_context_window) == effective_context_window =>
            {
                true
            }
            chaos_context::pressure::Control::CompactRequested(_) => {
                state.pressure.clear_compaction_request();
                false
            }
            _ => false,
        }
    }

    pub(crate) async fn clear_compaction_request(&self) {
        self.state.lock().await.pressure.clear_compaction_request();
    }

    pub(crate) async fn get_total_token_usage_breakdown(&self) -> TotalTokenUsageBreakdown {
        let state = self.state.lock().await;
        state.history.get_total_token_usage_breakdown()
    }

    pub(crate) async fn total_token_usage(&self) -> Option<TokenUsage> {
        let state = self.state.lock().await;
        state.token_info().map(|info| info.total_token_usage)
    }

    pub(crate) async fn get_estimated_token_count(
        &self,
        turn_context: &TurnContext,
    ) -> Option<i64> {
        let state = self.state.lock().await;
        state.history.estimate_token_count(turn_context)
    }

    pub(crate) async fn get_base_instructions(&self) -> BaseInstructions {
        let state = self.state.lock().await;
        BaseInstructions {
            text: state.session_configuration.base_instructions.clone(),
        }
    }

    pub(crate) async fn update_token_usage_info(
        &self,
        turn_context: &TurnContext,
        token_usage: Option<&crate::protocol::TokenUsage>,
    ) {
        if let Some(token_usage) = token_usage {
            let mut state = self.state.lock().await;
            state.update_token_info_from_usage(token_usage, turn_context.model_context_window());
        }
        self.send_token_count_event(turn_context).await;
    }

    /// Auxiliary samples cost tokens but do not establish a new baseline for
    /// the canonical conversation's context size or compaction pressure.
    pub(crate) async fn record_auxiliary_token_usage(
        &self,
        turn_context: &TurnContext,
        usage: Option<&TokenUsage>,
    ) {
        if let Some(usage) = usage {
            let mut state = self.state.lock().await;
            let mut info = state.token_info().unwrap_or(TokenUsageInfo {
                total_token_usage: TokenUsage::default(),
                last_token_usage: TokenUsage::default(),
                model_context_window: turn_context.model_context_window(),
            });
            info.total_token_usage.add_assign(usage);
            state.set_token_info(Some(info));
        }
        self.send_token_count_event(turn_context).await;
    }

    pub(crate) async fn recompute_token_usage(&self, turn_context: &TurnContext) {
        let history = self.clone_history().await;
        let base_instructions = self.get_base_instructions().await;
        let Some(estimated_total_tokens) =
            history.estimate_token_count_with_base_instructions(&base_instructions)
        else {
            return;
        };
        {
            let mut state = self.state.lock().await;
            let mut info = state.token_info().unwrap_or(TokenUsageInfo {
                total_token_usage: TokenUsage::default(),
                last_token_usage: TokenUsage::default(),
                model_context_window: None,
            });

            info.last_token_usage = TokenUsage {
                input_tokens: 0,
                cache_creation_input_tokens: 0,
                cache_read_input_tokens: 0,
                output_tokens: 0,
                reasoning_output_tokens: 0,
                total_tokens: estimated_total_tokens.max(0),
                provider_request_count: 0,
            };

            if let Some(model_context_window) = turn_context.model_context_window() {
                info.model_context_window = Some(model_context_window);
            }

            state.set_token_info(Some(info));
        }
        self.send_token_count_event(turn_context).await;
    }

    pub(crate) async fn update_rate_limits(
        &self,
        turn_context: &TurnContext,
        new_rate_limits: crate::protocol::RateLimitSnapshot,
    ) {
        if let Some(ref id) = new_rate_limits.limit_id {
            static RATE_SNAPSHOTS: LazyLock<(Instant, KeyedGcra<String>)> =
                LazyLock::new(|| (Instant::now(), KeyedGcra::new(RATE_SNAPSHOT_POLICY)));

            let (origin, snapshots) = &*RATE_SNAPSHOTS;
            let now = origin.elapsed();
            if snapshots.check(id.as_str(), now).is_err() {
                tracing::warn!(
                    limit_id = %id,
                    retry_after = ?snapshots.retry_after(id.as_str(), now),
                    "rate limit snapshot arriving faster than 1 Hz"
                );
            }
        }

        {
            let mut state = self.state.lock().await;
            let provider = &turn_context.provider;
            let identity = format!(
                "{}|{}",
                provider.name,
                provider.base_url.as_deref().unwrap_or_default()
            );
            state.set_rate_limits(&identity, new_rate_limits);
        }
        self.send_token_count_event(turn_context).await;
    }

    pub(crate) async fn set_server_reasoning_included(&self, included: bool) {
        let mut state = self.state.lock().await;
        state.set_server_reasoning_included(included);
    }

    pub(super) async fn send_token_count_event(&self, turn_context: &TurnContext) {
        let (info, rate_limits) = {
            let state = self.state.lock().await;
            state.token_info_and_rate_limits()
        };
        let event = chaos_ipc::protocol::EventMsg::TokenCount(TokenCountEvent {
            info,
            rate_limits,
            provider_request_started: false,
        });
        self.send_event(turn_context, event).await;
    }

    /// Record one model-provider request dispatch for this turn.
    ///
    /// Call this immediately before invoking the provider client. It therefore
    /// counts tool continuations, lifecycle-hook continuations, and dispatched
    /// requests that fail while opening or consuming the response stream.
    pub(crate) async fn record_provider_request_started(
        &self,
        turn_context: &TurnContext,
    ) -> crate::activity::ModelRequest {
        let provider_request_count = {
            let mut state = self.state.lock().await;
            let mut info = state.token_info().unwrap_or(TokenUsageInfo {
                total_token_usage: TokenUsage::default(),
                last_token_usage: TokenUsage::default(),
                model_context_window: turn_context.model_context_window(),
            });
            let provider_request_count = info.record_provider_request();
            state.set_token_info(Some(info));
            provider_request_count
        };
        tracing::debug!(
            process_id = %self.conversation_id,
            turn_id = %turn_context.sub_id,
            provider = %turn_context.provider.name,
            model = %turn_context.model_info.slug,
            provider_request_count,
            "provider request dispatched"
        );
        let (info, rate_limits) = {
            let state = self.state.lock().await;
            state.token_info_and_rate_limits()
        };
        let event = chaos_ipc::protocol::EventMsg::TokenCount(TokenCountEvent {
            info,
            rate_limits,
            provider_request_started: true,
        });
        self.send_event(turn_context, event).await;
        crate::activity::ModelRequest::start(
            self.conversation_id,
            provider_request_count,
            &turn_context.model_info.slug,
        )
    }

    pub(crate) async fn set_total_tokens_full(&self, turn_context: &TurnContext) {
        if let Some(context_window) = turn_context.model_context_window() {
            let mut state = self.state.lock().await;
            state.set_token_usage_full(context_window);
        }
        self.send_token_count_event(turn_context).await;
    }
}

#[cfg(test)]
mod tests;
