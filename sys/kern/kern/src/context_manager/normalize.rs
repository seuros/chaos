use chaos_ipc::models::ContentItem;
use chaos_ipc::models::FunctionCallOutputContentItem;
use chaos_ipc::models::FunctionCallOutputPayload;
use chaos_ipc::models::ResponseItem;
use chaos_ipc::openai_models::InputModality;
use std::collections::HashMap;

use crate::util::error_or_panic;
use tracing::info;

const IMAGE_CONTENT_OMITTED_PLACEHOLDER: &str =
    "image content omitted because you do not support image input";

/// IDs are scoped to the output type. Local shell calls use function outputs.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum CallKey<'a> {
    Function(&'a str),
    Custom(&'a str),
    Search(&'a str),
}

fn call_key(item: &ResponseItem) -> Option<CallKey<'_>> {
    match item {
        ResponseItem::FunctionCall { call_id, .. }
        | ResponseItem::LocalShellCall {
            call_id: Some(call_id),
            ..
        } => Some(CallKey::Function(call_id)),
        ResponseItem::CustomToolCall { call_id, .. } => Some(CallKey::Custom(call_id)),
        ResponseItem::ToolSearchCall {
            call_id: Some(call_id),
            ..
        } => Some(CallKey::Search(call_id)),
        _ => None,
    }
}

fn output_key(item: &ResponseItem) -> Option<CallKey<'_>> {
    match item {
        ResponseItem::FunctionCallOutput { call_id, .. } => Some(CallKey::Function(call_id)),
        ResponseItem::CustomToolCallOutput { call_id, .. } => Some(CallKey::Custom(call_id)),
        ResponseItem::ToolSearchOutput {
            call_id: Some(call_id),
            ..
        } => Some(CallKey::Search(call_id)),
        _ => None,
    }
}

#[derive(Default)]
struct Pair {
    has_call: bool,
    has_output: bool,
}

pub(super) fn normalize_call_outputs(items: &mut Vec<ResponseItem>) {
    // Match by presence, not position or count: outputs may precede calls and
    // repeated IDs may share an output. Borrow IDs until we know what to repair.
    let mut pairs = HashMap::<_, Pair>::with_capacity(items.len() / 2);
    for item in items.iter() {
        if let Some(key) = call_key(item) {
            pairs.entry(key).or_default().has_call = true;
        } else if let Some(key) = output_key(item) {
            pairs.entry(key).or_default().has_output = true;
        }
    }
    if pairs.values().all(|pair| pair.has_call && pair.has_output) {
        return;
    }

    let mut missing = Vec::new();
    for (index, item) in items.iter().enumerate() {
        if let Some(key) = call_key(item)
            && !pairs[&key].has_output
        {
            missing.push((index, missing_output(key, item)));
        }
    }

    let mut orphans = Vec::new();
    for (index, item) in items.iter().enumerate() {
        // Server searches can produce results without a client call.
        if let ResponseItem::ToolSearchOutput { execution, .. } = item
            && execution == "server"
        {
            continue;
        }
        if let Some(key) = output_key(item)
            && !pairs[&key].has_call
        {
            let (kind, id) = match key {
                CallKey::Function(id) => ("function call", id),
                CallKey::Custom(id) => ("custom tool call", id),
                CallKey::Search(id) => ("tool search", id),
            };
            error_or_panic(format!("Orphan {kind} output for call id: {id}"));
            orphans.push(index);
        }
    }
    if missing.is_empty() && orphans.is_empty() {
        return;
    }

    // Merge both lists in history order without repeatedly shifting the tail.
    let mut repaired = Vec::with_capacity(items.len() + missing.len() - orphans.len());
    let mut missing = missing.into_iter().peekable();
    let mut orphans = orphans.into_iter().peekable();
    for (index, item) in items.drain(..).enumerate() {
        if orphans.next_if_eq(&index).is_some() {
            continue;
        }
        repaired.push(item);
        if let Some((_, output)) = missing.next_if(|(i, _)| *i == index) {
            repaired.push(output);
        }
    }
    *items = repaired;
}

fn missing_output(key: CallKey<'_>, call: &ResponseItem) -> ResponseItem {
    match key {
        CallKey::Function(id) => {
            if matches!(call, ResponseItem::LocalShellCall { .. }) {
                error_or_panic(format!(
                    "Local shell call output is missing for call id: {id}"
                ));
            } else {
                info!("Function call output is missing for call id: {id}");
            }
            ResponseItem::FunctionCallOutput {
                call_id: id.to_string(),
                output: FunctionCallOutputPayload::from_text("aborted".to_string()),
                tool_name: None,
            }
        }
        CallKey::Custom(id) => {
            error_or_panic(format!(
                "Custom tool call output is missing for call id: {id}"
            ));
            ResponseItem::CustomToolCallOutput {
                call_id: id.to_string(),
                output: FunctionCallOutputPayload::from_text("aborted".to_string()),
                tool_name: None,
            }
        }
        CallKey::Search(id) => {
            info!("Tool search output is missing for call id: {id}");
            ResponseItem::ToolSearchOutput {
                call_id: Some(id.to_string()),
                status: "completed".to_string(),
                execution: "client".to_string(),
                tools: Vec::new(),
            }
        }
    }
}

/// Keep shared IDs if the suffix still has both sides of the pair.
pub(super) fn remove_prefix(items: &mut Vec<ResponseItem>, count: usize) {
    let (prefix, suffix) = items.split_at(count);
    let mut touched = HashMap::new();
    for item in prefix {
        if let Some(key) = call_key(item).or_else(|| output_key(item)) {
            touched.insert(key, Pair::default());
        }
    }
    if touched.is_empty() {
        items.drain(..count);
        return;
    }
    for item in suffix {
        if let Some(pair) = call_key(item).and_then(|key| touched.get_mut(&key)) {
            pair.has_call = true;
        } else if let Some(pair) = output_key(item).and_then(|key| touched.get_mut(&key)) {
            pair.has_output = true;
        }
    }
    let mut keep = vec![false; count];
    keep.extend(suffix.iter().map(|item| {
        call_key(item)
            .or_else(|| output_key(item))
            .and_then(|key| touched.get(&key))
            .is_none_or(|pair| pair.has_call && pair.has_output)
    }));
    let mut flags = keep.into_iter();
    items.retain(|_| flags.next().unwrap_or(false));
}

pub(super) fn replace_tool_images(
    output: &mut FunctionCallOutputPayload,
    placeholder: &str,
) -> bool {
    let Some(content) = output.content_items_mut() else {
        return false;
    };
    let mut replaced = false;
    for item in content {
        if matches!(item, FunctionCallOutputContentItem::InputImage { .. }) {
            *item = FunctionCallOutputContentItem::InputText {
                text: placeholder.to_string(),
            };
            replaced = true;
        }
    }
    replaced
}

/// Strip image content from messages and tool outputs when the model does not support images.
pub(super) fn strip_images_when_unsupported(
    input_modalities: &[InputModality],
    items: &mut [ResponseItem],
) {
    if input_modalities.contains(&InputModality::Image) {
        return;
    }

    for item in items {
        match item {
            ResponseItem::Message { content, .. } => {
                for part in content {
                    if matches!(part, ContentItem::InputImage { .. }) {
                        *part = ContentItem::InputText {
                            text: IMAGE_CONTENT_OMITTED_PLACEHOLDER.to_string(),
                        };
                    }
                }
            }
            ResponseItem::FunctionCallOutput { output, .. }
            | ResponseItem::CustomToolCallOutput { output, .. } => {
                replace_tool_images(output, IMAGE_CONTENT_OMITTED_PLACEHOLDER);
            }
            ResponseItem::ImageGenerationCall { result, .. } => result.clear(),
            _ => {}
        }
    }
}
