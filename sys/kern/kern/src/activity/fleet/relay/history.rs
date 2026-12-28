//! Bounded, local context for an ordinary question, not a rollout export.
//! Never include reasoning, raw tool results or attachments. Operator-selected
//! sessions can contain sensitive text or diffs; pairing grants access to these.
use chaos_ipc::{ProcessId, protocol::EventMsg};
use serde::Serialize;
use std::{
    borrow::Cow,
    collections::{HashMap, VecDeque},
    sync::{LazyLock, Mutex},
};

#[derive(Clone, Serialize)]
pub(crate) struct Entry {
    kind: &'static str,
    text: String,
}
static HISTORY: LazyLock<Mutex<HashMap<ProcessId, VecDeque<Entry>>>> =
    LazyLock::new(Default::default);

const MAX_CHARS: usize = 4096;

fn prefix(raw: &str) -> &str {
    if raw.len() <= MAX_CHARS {
        return raw;
    }
    let mut chars = raw.chars();
    // Only the remaining slice matters; exhaustion means the entire text fits.
    let _ = chars.nth(MAX_CHARS - 1);
    &raw[..raw.len() - chars.as_str().len()]
}

pub(crate) fn record(id: ProcessId, event: &EventMsg) {
    let (kind, text) = match event {
        EventMsg::ItemCompleted(e) => {
            if std::env::var("CHAOS_MOBILE_OWNER").as_deref() != Ok("1") {
                return;
            }
            use chaos_ipc::items::{AgentMessageContent, TurnItem};
            use chaos_ipc::user_input::UserInput;
            let extracted: String;
            let kind = match &e.item {
                TurnItem::UserMessage(m) => {
                    extracted = m
                        .content
                        .iter()
                        .filter_map(|i| {
                            if let UserInput::Text { text, .. } = i {
                                Some(text.as_str())
                            } else {
                                None
                            }
                        })
                        .flat_map(str::chars)
                        .take(MAX_CHARS)
                        .collect();
                    "user"
                }
                TurnItem::AgentMessage(m) => {
                    extracted = m
                        .content
                        .iter()
                        .map(|AgentMessageContent::Text { text }| text.as_str())
                        .flat_map(str::chars)
                        .take(MAX_CHARS)
                        .collect();
                    "assistant"
                }
                _ => return,
            };
            (kind, Cow::Owned(extracted))
        }
        EventMsg::UserMessage(e) => ("user", Cow::Borrowed(e.message.as_str())),
        EventMsg::AgentMessage(e) => ("assistant", Cow::Borrowed(e.message.as_str())),
        EventMsg::TurnDiff(e) => ("diff", Cow::Borrowed(e.unified_diff.as_str())),
        EventMsg::ShutdownComplete => {
            HISTORY
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&id);
            return;
        }
        _ => return,
    };
    if std::env::var("CHAOS_MOBILE_OWNER").as_deref() != Ok("1") || text.is_empty() {
        return;
    }
    let mut history = HISTORY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if history.len() >= 128 && !history.contains_key(&id) {
        return;
    }
    let recent = history.entry(id).or_default();
    if recent.len() == 16 {
        recent.pop_front();
    }
    let text = match text {
        Cow::Owned(extracted) => extracted,
        Cow::Borrowed(raw) => prefix(raw).to_owned(),
    };
    recent.push_back(Entry { kind, text });
}

pub(super) fn snapshot(id: ProcessId) -> VecDeque<Entry> {
    HISTORY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&id)
        .cloned()
        .unwrap_or_default()
}

#[cfg(test)]
mod tests;
