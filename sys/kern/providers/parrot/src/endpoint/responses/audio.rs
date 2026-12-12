use serde_json::Map;
use serde_json::Value;

/// Replace the permanent note for the live clip in a serialized Responses request.
/// Historical notes without a live nonce are left alone.
pub(super) fn splice(body: &mut Value, nonce: &str, url: String) -> Result<(), &'static str> {
    let input = body
        .get_mut("input")
        .and_then(Value::as_array_mut)
        .ok_or("Responses audio requires an input array")?;
    let mut target = None;
    for message in input {
        if message.get("type").and_then(Value::as_str) != Some("message")
            || message.get("role").and_then(Value::as_str) != Some("user")
        {
            continue;
        }
        let Some(parts) = message.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        for part in parts {
            if part.get("type").and_then(Value::as_str) == Some("input_text")
                && part
                    .get("text")
                    .and_then(Value::as_str)
                    .and_then(clip_nonce)
                    == Some(nonce)
                && target.replace(part).is_some()
            {
                return Err("duplicate Responses audio placeholder nonce");
            }
        }
    }

    // Do not change the body until the placeholder is known to be unique.
    let part = target.ok_or("missing Responses audio placeholder")?;
    *part = Value::Object(Map::from_iter([
        ("type".into(), Value::String("input_audio".into())),
        ("audio_url".into(), Value::String(url)),
    ]));
    Ok(())
}

fn clip_nonce(text: &str) -> Option<&str> {
    // ValidatedAudio::placeholder emits "[audio clip: <filename>, <duration>, id <nonce>]".
    // Split from the end because the filename can contain delimiter text.
    let note = text.strip_prefix("[audio clip: ")?.strip_suffix(']')?;
    let (label, nonce) = note.rsplit_once(", id ")?;
    label.rsplit_once(", ")?;
    Some(nonce)
}

#[cfg(test)]
mod tests;
