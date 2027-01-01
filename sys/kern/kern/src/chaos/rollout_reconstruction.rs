use chaos_ipc::models::ResponseItem;
use chaos_ipc::protocol::CompactionControlItem;
use chaos_ipc::protocol::EventMsg;
use chaos_ipc::protocol::RolloutItem;
use chaos_ipc::protocol::TurnContextItem;

use crate::context_manager::ContextManager;
use crate::context_manager::is_user_turn_boundary;

use super::session::Session;
use super::turn_context::PreviousTurnSettings;
use super::turn_context::TurnContext;

// Return value of `Session::reconstruct_history_from_rollout`, bundling the rebuilt history with
// the resume/fork hydration metadata derived from the same replay.
#[derive(Debug)]
pub(super) struct RolloutReconstruction {
    pub(super) history: Vec<ResponseItem>,
    pub(super) previous_turn_settings: Option<PreviousTurnSettings>,
    pub(super) reference_context_item: Option<TurnContextItem>,
    pub(super) pressure_window_number: u64,
    pub(super) compaction_control: Option<CompactionControlItem>,
    pub(super) deferral_used: bool,
}

#[derive(Debug, Default)]
enum TurnReferenceContextItem {
    /// No `TurnContextItem` has been seen for this replay span yet.
    ///
    /// This differs from `Cleared`: `NeverSet` means there is no evidence this turn ever
    /// established a baseline, while `Cleared` means a baseline existed and a later compaction
    /// invalidated it. Only the latter must emit an explicit clearing segment for resume/fork
    /// hydration.
    #[default]
    NeverSet,
    /// A previously established baseline was invalidated by later compaction.
    Cleared,
    /// The latest baseline established by this replay span.
    Latest(Box<TurnContextItem>),
}

#[derive(Debug, Default)]
struct ActiveReplaySegment<'a> {
    turn_id: Option<String>,
    counts_as_user_turn: bool,
    previous_turn_settings: Option<PreviousTurnSettings>,
    reference_context_item: TurnReferenceContextItem,
    base_replacement_history: Option<&'a [ResponseItem]>,
}

fn turn_ids_are_compatible(active_turn_id: Option<&str>, item_turn_id: Option<&str>) -> bool {
    active_turn_id
        .is_none_or(|turn_id| item_turn_id.is_none_or(|item_turn_id| item_turn_id == turn_id))
}

fn finalize_active_segment<'a>(
    active_segment: ActiveReplaySegment<'a>,
    base_replacement_history: &mut Option<&'a [ResponseItem]>,
    previous_turn_settings: &mut Option<PreviousTurnSettings>,
    reference_context_item: &mut TurnReferenceContextItem,
) {
    // A surviving replacement-history checkpoint is a complete history base. Once we
    // know the newest surviving one, older rollout items do not affect rebuilt history.
    if base_replacement_history.is_none()
        && let Some(segment_base_replacement_history) = active_segment.base_replacement_history
    {
        *base_replacement_history = Some(segment_base_replacement_history);
    }

    // `previous_turn_settings` come from the newest surviving user turn that established them.
    if previous_turn_settings.is_none() && active_segment.counts_as_user_turn {
        *previous_turn_settings = active_segment.previous_turn_settings;
    }

    // `reference_context_item` comes from the newest surviving user turn baseline, or
    // from a surviving compaction that explicitly cleared that baseline.
    if matches!(reference_context_item, TurnReferenceContextItem::NeverSet)
        && (active_segment.counts_as_user_turn
            || matches!(
                active_segment.reference_context_item,
                TurnReferenceContextItem::Cleared
            ))
    {
        *reference_context_item = active_segment.reference_context_item;
    }
}

/// How far the current turn has got, for deciding what rolling back its first prompt removes.
#[derive(Clone, Copy, PartialEq)]
enum TurnOpening {
    /// Compacting and updating context. The turn's first `TurnContext` ends this.
    Preparing,
    /// Prepared, and nothing has happened since. A prompt that comes now opened the turn.
    Ready,
    /// A prompt, a wake or the model's own work came first.
    Closed,
}

struct OpenTurn {
    start: usize,
    opening: TurnOpening,
    prompted: bool,
    /// A prompt is journaled as a response item and a `UserMessage` event. Set when the event came
    /// first, so that the item is not counted again.
    counted_by_event: bool,
}

/// The journal without the items that rollbacks removed.
///
/// A rollback counts user messages, as the console and `rollout::truncation` do, not turns: a
/// turn holds several when the user types while it runs. Dropping the prompt that opened a turn
/// drops the whole turn, with the compaction and context updates that prepared it. Dropping any
/// other message keeps what came before it: the earlier part of its turn, or the wake and work of
/// a turn that no prompt opened.
fn surviving_items(rollout_items: &[RolloutItem]) -> Vec<&RolloutItem> {
    let mut surviving: Vec<&RolloutItem> = Vec::with_capacity(rollout_items.len());
    // For each surviving user message, the length `surviving` returns to if it is rolled back.
    let mut cuts: Vec<usize> = Vec::new();
    let mut turn: Option<OpenTurn> = None;

    for item in rollout_items {
        let mut is_prompt = false;
        match item {
            RolloutItem::EventMsg(EventMsg::TurnStarted(_)) => {
                turn = Some(OpenTurn {
                    start: surviving.len(),
                    opening: TurnOpening::Preparing,
                    prompted: false,
                    counted_by_event: false,
                });
            }
            RolloutItem::EventMsg(EventMsg::TurnComplete(_) | EventMsg::TurnAborted(_)) => {
                turn = None;
            }
            RolloutItem::TurnContext(_) => {
                if let Some(turn) = turn.as_mut()
                    && turn.opening == TurnOpening::Preparing
                {
                    turn.opening = TurnOpening::Ready;
                }
            }
            RolloutItem::EventMsg(EventMsg::UserMessage(_)) => {
                if let Some(turn) = turn.as_mut()
                    && !turn.prompted
                {
                    is_prompt = true;
                    turn.counted_by_event = true;
                }
            }
            RolloutItem::ResponseItem(response_item) => {
                if is_user_turn_boundary(response_item) {
                    is_prompt = !turn
                        .as_mut()
                        .is_some_and(|turn| std::mem::take(&mut turn.counted_by_event));
                } else if let Some(turn) = turn.as_mut()
                    && turn.opening == TurnOpening::Ready
                {
                    turn.opening = TurnOpening::Closed;
                }
            }
            RolloutItem::EventMsg(EventMsg::ProcessRolledBack(rollback)) => {
                let num_turns = usize::try_from(rollback.num_turns).unwrap_or(usize::MAX);
                let kept = cuts.len().saturating_sub(num_turns);
                if let Some(&cut) = cuts.get(kept) {
                    surviving.truncate(cut);
                    cuts.truncate(kept);
                }
                // A turn that crashed has no end, and its start may be gone now.
                turn = None;
                continue;
            }
            _ => {}
        }
        if is_prompt {
            cuts.push(match turn.as_mut() {
                Some(turn) => {
                    let opened_turn = turn.opening == TurnOpening::Ready;
                    turn.opening = TurnOpening::Closed;
                    turn.prompted = true;
                    if opened_turn {
                        turn.start
                    } else {
                        surviving.len()
                    }
                }
                None => surviving.len(),
            });
        }
        surviving.push(item);
    }
    surviving
}

impl Session {
    pub(super) async fn reconstruct_history_from_rollout(
        &self,
        turn_context: &TurnContext,
        rollout_items: &[RolloutItem],
    ) -> RolloutReconstruction {
        let rollout_items = surviving_items(rollout_items);
        let pressure_window_number = rollout_items
            .iter()
            .filter(|item| matches!(item, RolloutItem::Compacted(_)))
            .count() as u64;
        // A decision about the current window is always recorded after the compaction that opened
        // it. Earlier ones can carry the same number, because journals written before rolled-back
        // compactions stopped counting numbered their windows higher.
        let window_start = rollout_items
            .iter()
            .rposition(|item| matches!(item, RolloutItem::Compacted(_)))
            .map_or(0, |index| index + 1);
        let window_items = &rollout_items[window_start..];
        let compaction_control = window_items.iter().rev().find_map(|item| match item {
            RolloutItem::CompactionControl(control)
                if control.window_number == pressure_window_number =>
            {
                Some(control.clone())
            }
            _ => None,
        });
        let deferral_used = window_items.iter().any(|item| {
            matches!(
                item,
                RolloutItem::CompactionControl(control)
                    if control.window_number == pressure_window_number
                        && control.action
                            == chaos_ipc::protocol::CompactionControlAction::DeferOnce
            )
        });
        // Replay metadata should already match the shape of the future lazy reverse loader, even
        // while history materialization still uses an eager bridge. Scan newest-to-oldest,
        // stopping once a surviving replacement-history checkpoint and the required resume metadata
        // are both known; then replay only the buffered surviving tail forward to preserve exact
        // history semantics.
        let mut base_replacement_history: Option<&[ResponseItem]> = None;
        let mut previous_turn_settings = None;
        let mut reference_context_item = TurnReferenceContextItem::NeverSet;
        // Borrowed suffix of rollout items newer than the newest surviving replacement-history
        // checkpoint. If no such checkpoint exists, this remains the full rollout.
        let mut rollout_suffix = rollout_items.as_slice();
        // Reverse replay accumulates rollout items into the newest in-progress turn segment until
        // we hit its matching `TurnStarted`, at which point the segment can be finalized.
        let mut active_segment: Option<ActiveReplaySegment<'_>> = None;

        for (index, item) in rollout_items.iter().enumerate().rev() {
            match item {
                RolloutItem::Compacted(compacted) => {
                    let active_segment =
                        active_segment.get_or_insert_with(ActiveReplaySegment::default);
                    // Looking backward, compaction clears any older baseline unless a newer
                    // `TurnContextItem` in this same segment has already re-established it.
                    if matches!(
                        active_segment.reference_context_item,
                        TurnReferenceContextItem::NeverSet
                    ) {
                        active_segment.reference_context_item = TurnReferenceContextItem::Cleared;
                    }
                    if active_segment.base_replacement_history.is_none() {
                        active_segment.base_replacement_history =
                            Some(&compacted.replacement_history);
                        rollout_suffix = &rollout_items[index + 1..];
                    }
                }
                RolloutItem::EventMsg(EventMsg::TurnComplete(event)) => {
                    let active_segment =
                        active_segment.get_or_insert_with(ActiveReplaySegment::default);
                    // Reverse replay often sees `TurnComplete` before any turn-scoped metadata.
                    // Capture the turn id early so later `TurnContext` / abort items can match it.
                    if active_segment.turn_id.is_none() {
                        active_segment.turn_id = Some(event.turn_id.clone());
                    }
                }
                RolloutItem::EventMsg(EventMsg::TurnAborted(event)) => {
                    active_segment
                        .get_or_insert_with(ActiveReplaySegment::default)
                        .turn_id
                        .get_or_insert_with(|| event.turn_id.clone());
                }
                RolloutItem::ResponseItem(ResponseItem::Message { role, .. }) if role == "user" => {
                    let active_segment =
                        active_segment.get_or_insert_with(ActiveReplaySegment::default);
                    active_segment.counts_as_user_turn = true;
                }
                RolloutItem::EventMsg(EventMsg::UserMessage(_)) => {
                    let active_segment =
                        active_segment.get_or_insert_with(ActiveReplaySegment::default);
                    active_segment.counts_as_user_turn = true;
                }
                RolloutItem::TurnContext(ctx) => {
                    let active_segment =
                        active_segment.get_or_insert_with(ActiveReplaySegment::default);
                    // `TurnContextItem` can attach metadata to an existing segment, but only a
                    // persisted user ResponseItem should make the segment count as a user turn.
                    if active_segment.turn_id.is_none() {
                        active_segment.turn_id = ctx.turn_id.clone();
                    }
                    if turn_ids_are_compatible(
                        active_segment.turn_id.as_deref(),
                        ctx.turn_id.as_deref(),
                    ) {
                        active_segment.previous_turn_settings = Some(PreviousTurnSettings {
                            model: ctx.model.clone(),
                        });
                        if matches!(
                            active_segment.reference_context_item,
                            TurnReferenceContextItem::NeverSet
                        ) {
                            active_segment.reference_context_item =
                                TurnReferenceContextItem::Latest(Box::new(ctx.clone()));
                        }
                    }
                }
                RolloutItem::EventMsg(EventMsg::TurnStarted(event)) => {
                    // `TurnStarted` is the oldest boundary of the active reverse segment.
                    if active_segment.as_ref().is_some_and(|active_segment| {
                        turn_ids_are_compatible(
                            active_segment.turn_id.as_deref(),
                            Some(event.turn_id.as_str()),
                        )
                    }) && let Some(active_segment) = active_segment.take()
                    {
                        finalize_active_segment(
                            active_segment,
                            &mut base_replacement_history,
                            &mut previous_turn_settings,
                            &mut reference_context_item,
                        );
                    }
                }
                RolloutItem::ResponseItem(_)
                | RolloutItem::EventMsg(_)
                | RolloutItem::BackgroundTask(_)
                | RolloutItem::GoalCheckpoint(_)
                | RolloutItem::ObservedModelContextWindow(_)
                | RolloutItem::CompactionControl(_)
                | RolloutItem::SessionMeta(_) => {}
            }

            if base_replacement_history.is_some()
                && previous_turn_settings.is_some()
                && !matches!(reference_context_item, TurnReferenceContextItem::NeverSet)
            {
                // At this point we have both eager resume metadata values and the replacement-
                // history base for the surviving tail, so older rollout items cannot affect this
                // result.
                break;
            }
        }

        if let Some(active_segment) = active_segment.take() {
            finalize_active_segment(
                active_segment,
                &mut base_replacement_history,
                &mut previous_turn_settings,
                &mut reference_context_item,
            );
        }

        let mut history = ContextManager::new();
        if let Some(base_replacement_history) = base_replacement_history {
            history.replace(base_replacement_history.to_vec());
        }
        // Materialize exact history semantics from the replay-derived suffix. The eventual lazy
        // design should keep this same replay shape, but drive it from a resumable reverse source
        // instead of an eagerly loaded `&[RolloutItem]`.
        for item in rollout_suffix {
            match item {
                RolloutItem::ResponseItem(response_item) => {
                    history.record_items(
                        std::iter::once(response_item),
                        turn_context.truncation_policy,
                    );
                }
                RolloutItem::Compacted(compacted) => {
                    history.replace(compacted.replacement_history.clone());
                }
                RolloutItem::EventMsg(_)
                | RolloutItem::BackgroundTask(_)
                | RolloutItem::GoalCheckpoint(_)
                | RolloutItem::ObservedModelContextWindow(_)
                | RolloutItem::CompactionControl(_)
                | RolloutItem::TurnContext(_)
                | RolloutItem::SessionMeta(_) => {}
            }
        }

        let reference_context_item = match reference_context_item {
            TurnReferenceContextItem::NeverSet | TurnReferenceContextItem::Cleared => None,
            TurnReferenceContextItem::Latest(turn_reference_context_item) => {
                Some(*turn_reference_context_item)
            }
        };
        RolloutReconstruction {
            history: history.raw_items().to_vec(),
            previous_turn_settings,
            reference_context_item,
            pressure_window_number,
            compaction_control,
            deferral_used,
        }
    }
}
