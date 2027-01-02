use chaos_ipc::protocol::{RolloutItem, SessionSource};
use serde_json::Value;
use sqlx::Row;
use sqlx::postgres::PgRow;

use crate::error::JournalError;
use crate::model::{ParentRef, ProcessRecord};
use crate::store::{parse_process_id, timestamp_from_epoch_seconds};

pub(super) fn process_row_to_record(row: &PgRow) -> Result<ProcessRecord, JournalError> {
    let process_id = parse_process_id(row.get("id"))?;
    let parent = match row.get::<Option<String>, _>("parent_process_id") {
        Some(parent_process_id_text) => Some(ParentRef {
            parent_process_id: parse_process_id(parent_process_id_text)?,
            fork_at_seq: row.get("fork_at_seq"),
        }),
        None => None,
    };
    let source = deserialize_source(row.get("source_json"))?;
    let cli_version: String = row.get("cli_version");
    Ok(ProcessRecord {
        process_id,
        parent,
        source,
        cwd: row.get::<String, _>("cwd").into(),
        created_at: timestamp_from_epoch_seconds(row.get("created_at"))?,
        updated_at: timestamp_from_epoch_seconds(row.get("updated_at"))?,
        archived_at: row
            .get::<Option<i64>, _>("archived_at")
            .map(timestamp_from_epoch_seconds)
            .transpose()?,
        title: row.get("title"),
        model_provider: row.get("model_provider"),
        cli_version: (!cli_version.is_empty()).then_some(cli_version),
        agent_nickname: row.get("agent_nickname"),
        agent_role: row.get("agent_role"),
    })
}

fn to_jsonb(value: &impl serde::Serialize, field: &'static str) -> Result<Value, JournalError> {
    serde_json::to_value(value)
        .map(jsonb_safe)
        .map_err(|source| JournalError::Serialize { field, source })
}

pub(super) fn serialize_source(source: &SessionSource) -> Result<Value, JournalError> {
    to_jsonb(source, "source_json")
}

fn from_jsonb<T: serde::de::DeserializeOwned>(
    value: Value,
    field: &'static str,
) -> Result<T, JournalError> {
    serde_json::from_value(value).map_err(|source| JournalError::Deserialize { field, source })
}

fn deserialize_source(value: Value) -> Result<SessionSource, JournalError> {
    from_jsonb(value, "source_json")
}

pub(super) fn serialize_item(item: &RolloutItem) -> Result<Value, JournalError> {
    to_jsonb(item, "payload_json")
}

/// PostgreSQL `jsonb` cannot store U+0000; it is stored as U+FFFD instead.
pub(super) fn jsonb_safe(mut value: Value) -> Value {
    replace_nul(&mut value);
    value
}

fn replace_nul(value: &mut Value) {
    match value {
        Value::String(text) => replace_nul_in(text),
        Value::Array(items) => items.iter_mut().for_each(replace_nul),
        Value::Object(map) => {
            if map.keys().any(|key| key.contains('\0')) {
                *map = std::mem::take(map)
                    .into_iter()
                    .map(|(mut key, value)| {
                        replace_nul_in(&mut key);
                        (key, value)
                    })
                    .collect();
            }
            map.values_mut().for_each(replace_nul);
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

fn replace_nul_in(text: &mut String) {
    if text.contains('\0') {
        *text = text.replace('\0', "\u{FFFD}");
    }
}

pub(super) fn deserialize_item(value: Value) -> Result<RolloutItem, JournalError> {
    from_jsonb(value, "payload_json")
}
