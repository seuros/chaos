use crate::metrics::error::MetricsError;
use crate::metrics::error::Result;
use std::collections::BTreeMap;

pub(crate) fn validate_tags(tags: &BTreeMap<String, String>) -> Result<()> {
    for (key, value) in tags {
        validate_tag_key(key)?;
        validate_tag_value(value)?;
    }
    Ok(())
}

pub(crate) fn validate_metric_name(name: &str) -> Result<()> {
    if name.is_empty() {
        return Err(MetricsError::EmptyMetricName);
    }
    if !all_allowed(name, &METRIC_BYTES) {
        return Err(MetricsError::InvalidMetricName {
            name: name.to_string(),
        });
    }
    Ok(())
}

pub(crate) fn validate_tag_key(key: &str) -> Result<()> {
    validate_tag_component(key, "tag key")?;
    Ok(())
}

pub(crate) fn validate_tag_value(value: &str) -> Result<()> {
    validate_tag_component(value, "tag value")
}

fn validate_tag_component(value: &str, label: &str) -> Result<()> {
    if value.is_empty() {
        return Err(MetricsError::EmptyTagComponent {
            label: label.to_string(),
        });
    }
    if !all_allowed(value, &TAG_BYTES) {
        return Err(MetricsError::InvalidTagComponent {
            label: label.to_string(),
            value: value.to_string(),
        });
    }
    Ok(())
}

const METRIC_BYTES: [bool; 256] = allowed_bytes(false);
const TAG_BYTES: [bool; 256] = allowed_bytes(true);

fn all_allowed(text: &str, allowed: &[bool; 256]) -> bool {
    text.bytes().all(|b| allowed[usize::from(b)])
}

// Both grammars are ASCII-only, so every non-ASCII UTF-8 byte stays invalid.
const fn allowed_bytes(allow_slash: bool) -> [bool; 256] {
    let mut allowed = [false; 256];
    let mut byte = 0u8;
    while byte.is_ascii() {
        allowed[byte as usize] = byte.is_ascii_alphanumeric()
            || matches!(byte, b'.' | b'_' | b'-')
            || (allow_slash && byte == b'/');
        byte += 1;
    }
    allowed
}
