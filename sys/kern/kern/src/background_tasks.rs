//! Session-owned work registry. Producers report lifecycle changes; only the
//! session runner admits model turns. No transport or UI policy belongs here.

mod mcp;
mod recovery;
mod registry;
pub(crate) use registry::TaskRegistry;

use chaos_ipc::background_tasks::{BackgroundTask, TaskSource, TaskState};

/// A wake that is ready to deliver: already succeeded, notifying, with no tool call behind it.
/// The id is derived from `key` (tuple-encoded, so names cannot collide on a delimiter), which
/// makes registering the same wake twice a no-op while it is waiting.
pub(crate) fn ready_wake(
    kind: &str,
    key: &serde_json::Value,
    source: TaskSource,
) -> BackgroundTask {
    let now = jiff::Timestamp::now().to_string();
    BackgroundTask {
        id: wake_id(kind, key),
        source: Some(source),
        state: TaskState::Succeeded,
        status_message: None,
        created_at: now.clone(),
        updated_at: now,
        result: None,
        origin_call_id: None,
        origin_turn_id: None,
        execution_id: None,
        ready: true,
        notify: true,
        delivered: false,
    }
}

fn wake_id(kind: &str, key: &serde_json::Value) -> String {
    format!(
        "{kind}:{}",
        uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_URL, key.to_string().as_bytes()),
    )
}

/// The wake for one resource: the same `(server, uri)` always has the same id.
pub(crate) fn mcp_wake(server: String, uri: String) -> BackgroundTask {
    let key = serde_json::json!([server, uri]);
    ready_wake("mcp-wake", &key, TaskSource::McpWake { server, uri })
}

pub(crate) fn mcp_wake_id(server: &str, uri: &str) -> String {
    wake_id("mcp-wake", &serde_json::json!([server, uri]))
}
