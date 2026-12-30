//! An on-demand snapshot, separate from the dashboard event stream.

use std::collections::BTreeMap;

use chaos_ipc::ProcessId;
use chaos_kern::mcp_admin::McpServerInstructions;
use serde::Serialize;

use super::super::view::Widget;

const SNAPSHOT_BYTES: usize = 1024 * 1024;

#[derive(Serialize)]
pub(in crate::monitor) struct McpInstructions {
    rows: Vec<Row>,
    truncated: bool,
}

#[derive(Serialize)]
struct Row {
    name: String,
    version: String,
    text: String,
    sessions: Vec<String>,
}

impl Widget for McpInstructions {
    const NAME: &'static str = "mcp_instructions";
}

impl McpInstructions {
    pub(in crate::monitor) fn from(
        instructions: impl Iterator<Item = (ProcessId, McpServerInstructions)>,
    ) -> Self {
        // A project can override a global server, and instructions can vary
        // by session. Only fold entries that agree on all three fields.
        let mut groups = BTreeMap::<_, Vec<String>>::new();
        let mut remaining = SNAPSHOT_BYTES;
        let mut truncated = false;
        for (id, server) in instructions {
            let key = (
                server.server_name,
                server.server_version,
                server.instructions,
            );
            let id = id.to_string();
            if let Some(sessions) = groups.get_mut(&key) {
                sessions.push(id);
                continue;
            }
            let (name, version, mut text) = key;
            let Some(budget) = remaining.checked_sub(name.len() + version.len()) else {
                truncated = true;
                break;
            };
            truncated = text.len() > budget;
            text.truncate(text.floor_char_boundary(budget));
            remaining = budget - text.len();
            groups.entry((name, version, text)).or_default().push(id);
            if truncated {
                break;
            }
        }
        let rows = groups
            .into_iter()
            .map(|((name, version, text), mut sessions)| {
                sessions.sort_unstable();
                Row {
                    name,
                    version,
                    text,
                    sessions,
                }
            })
            .collect();
        Self { rows, truncated }
    }
}
