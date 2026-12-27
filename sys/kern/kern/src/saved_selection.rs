//! Session-local model selection restoration shared by interactive and exec clients.

use chaos_ipc::ProcessId;
use chaos_ipc::models::ResponseItem;
use chaos_ipc::openai_models::ReasoningEffort;
use chaos_ipc::protocol::{EventMsg, RolloutItem, TurnContextItem};

use crate::{RolloutRecorder, config::Config};

/// Explicit choices are intent, not values inferred from configuration defaults.
#[derive(Clone, Copy, Debug, Default)]
pub struct RestoreSelection {
    pub keep_current: bool,
    pub effort_override: bool,
}

impl RestoreSelection {
    pub fn from_cli_overrides(overrides: &[(String, toml::Value)]) -> Self {
        Self {
            keep_current: overrides
                .iter()
                .any(|(key, _)| matches!(key.as_str(), "model" | "model_provider")),
            effort_override: overrides
                .iter()
                .any(|(key, _)| key == "model_reasoning_effort"),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct SavedSelection {
    pub provider: String,
    pub model: String,
    pub effort: Option<ReasoningEffort>,
}

/// Read only the supplied history, so callers can pass an already-truncated fork.
pub fn saved_selection(items: &[RolloutItem]) -> Option<SavedSelection> {
    selection_from_items(items.iter())
}

fn selection_from_items<'a>(
    items: impl DoubleEndedIterator<Item = &'a RolloutItem>,
) -> Option<SavedSelection> {
    selection_from_window(items, true)
}

fn selection_from_window<'a>(
    items: impl DoubleEndedIterator<Item = &'a RolloutItem>,
    starts_at_zero: bool,
) -> Option<SavedSelection> {
    let context = last_used_context(items, starts_at_zero)?;
    Some(SavedSelection {
        provider: context.model_provider.clone(),
        model: context.model.clone(),
        effort: context.effort,
    })
}

/// Follow the same reverse user-turn boundaries as rollout reconstruction.
/// Compaction may clear a prompt baseline, but does not clear the last used model.
fn last_used_context<'a>(
    items: impl DoubleEndedIterator<Item = &'a RolloutItem>,
    starts_at_zero: bool,
) -> Option<&'a TurnContextItem> {
    #[derive(Default)]
    struct Segment<'a> {
        turn_id: Option<&'a str>,
        user_turn: bool,
        completed_turn: bool,
        context: Option<&'a TurnContextItem>,
    }
    fn compatible(a: Option<&str>, b: Option<&str>) -> bool {
        a.is_none_or(|a| b.is_none_or(|b| a == b))
    }
    fn finish<'a>(segment: Segment<'a>, rollback: &mut usize) -> Option<&'a TurnContextItem> {
        if *rollback > 0 {
            if segment.user_turn {
                *rollback -= 1;
            }
            None
        } else if segment.user_turn || segment.completed_turn {
            segment.context
        } else {
            None
        }
    }
    let mut active: Option<Segment<'_>> = None;
    let mut rollback = 0usize;
    for item in items.rev() {
        match item {
            RolloutItem::EventMsg(EventMsg::ProcessRolledBack(event)) => {
                rollback =
                    rollback.saturating_add(usize::try_from(event.num_turns).unwrap_or(usize::MAX));
            }
            RolloutItem::EventMsg(EventMsg::TurnComplete(event)) => {
                let segment = active.get_or_insert_with(Segment::default);
                segment.turn_id.get_or_insert(event.turn_id.as_str());
                segment.completed_turn = true;
            }
            RolloutItem::EventMsg(EventMsg::TurnAborted(event)) => {
                active
                    .get_or_insert_with(Segment::default)
                    .turn_id
                    .get_or_insert(event.turn_id.as_str());
            }
            RolloutItem::ResponseItem(ResponseItem::Message { role, .. }) if role == "user" => {
                active.get_or_insert_with(Segment::default).user_turn = true;
            }
            RolloutItem::TurnContext(context) => {
                let segment = active.get_or_insert_with(Segment::default);
                if segment.turn_id.is_none() {
                    segment.turn_id = context.turn_id.as_deref();
                }
                if compatible(segment.turn_id, context.turn_id.as_deref()) {
                    segment.context.get_or_insert(context);
                }
            }
            RolloutItem::EventMsg(EventMsg::TurnStarted(event)) => {
                if active
                    .as_ref()
                    .is_some_and(|s| compatible(s.turn_id, Some(&event.turn_id)))
                    && let Some(segment) = active.take()
                    && let Some(context) = finish(segment, &mut rollback)
                {
                    return Some(context);
                }
            }
            _ => {}
        }
    }
    // A partial oldest turn may still contain an earlier rollback or boundary.
    if !starts_at_zero {
        return None;
    }
    active.and_then(|segment| finish(segment, &mut rollback))
}

/// Returns a user-facing warning when the retained history has no used turn.
/// Validation happens before any configuration is changed.
pub fn restore_selection(
    config: &mut Config,
    items: &[RolloutItem],
    intent: RestoreSelection,
) -> anyhow::Result<Option<String>> {
    if intent.keep_current {
        return Ok(None);
    }
    apply_selection(config, saved_selection(items), intent)
}

fn apply_selection(
    config: &mut Config,
    saved: Option<SavedSelection>,
    intent: RestoreSelection,
) -> anyhow::Result<Option<String>> {
    let Some(saved) = saved else {
        return Ok(Some(
            "Session has no retained used turn; keeping the current model/provider selection."
                .into(),
        ));
    };
    let provider = config.model_providers.get(&saved.provider).cloned().ok_or_else(|| {
        anyhow::anyhow!(
            "Saved provider `{}` is unavailable. Configure/authenticate that provider, \
             pass --provider or --model explicitly, or press Tab in the picker to keep the current selection.",
            saved.provider
        )
    })?;
    config.model = Some(saved.model);
    config.model_provider_id = saved.provider;
    config.model_provider = provider;
    if !intent.effort_override {
        config.model_reasoning_effort = saved.effort;
    }
    Ok(None)
}

pub async fn restore_process_selection(
    config: &mut Config,
    process_id: ProcessId,
    intent: RestoreSelection,
) -> anyhow::Result<Option<String>> {
    if intent.keep_current {
        return Ok(None);
    }
    let saved = load_saved_selection(&config.storage_home, process_id).await?;
    apply_selection(config, saved, intent)
}

pub async fn load_saved_selection(
    storage_home: &std::path::Path,
    process_id: ProcessId,
) -> std::io::Result<Option<SavedSelection>> {
    let client = crate::rollout::recorder::journal_client_for(storage_home)
        .await
        .map_err(std::io::Error::other)?;
    if matches!(client, chaos_journald::JournalClient::Postgres(_)) {
        let cursor = client
            .writer_window(process_id, 0, 0)
            .await
            .map_err(std::io::Error::other)?;
        let mut width = 64_i64;
        while cursor.next_seq > width {
            let first = cursor.next_seq - width;
            let tail = client
                .writer_window(process_id, first, width as usize)
                .await
                .map_err(std::io::Error::other)?;
            if tail.next_seq != cursor.next_seq || tail.items.len() != width as usize {
                break;
            }
            if let Some(saved) =
                selection_from_window(tail.items.iter().map(|entry| &entry.item), false)
            {
                return Ok(Some(saved));
            }
            width = width.saturating_mul(4);
        }
    }
    let journal = RolloutRecorder::get_journal_for_process(storage_home, process_id).await?;
    Ok(selection_from_items(
        journal.items.iter().map(|entry| &entry.item),
    ))
}

#[cfg(test)]
mod tests;
