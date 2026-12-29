//! A session's MCP servers, lit while one of their tools runs.

use chaos_kern::activity::{McpState, Station};
use serde::Serialize;

use super::super::board::Session;
use super::super::view::name;

#[derive(Serialize)]
pub(in crate::monitor) struct McpChip {
    pub name: String,
    pub state: String,
    pub busy: bool,
    pub tone: &'static str,
}

pub(super) fn chips(session: &Session) -> Vec<McpChip> {
    session
        .mcp
        .iter()
        .map(|(server, state)| {
            let busy = session.calls.values().any(|call| {
                call.station == Station::Mcp
                    && call
                        .label
                        .strip_prefix(server.as_str())
                        .is_some_and(|tool| tool.starts_with('.'))
            });
            McpChip {
                name: server.clone(),
                state: name(state),
                busy,
                tone: match state {
                    _ if busy => "accent",
                    McpState::Ready => "ok",
                    McpState::Failed => "bad",
                    McpState::Starting => "info",
                    McpState::Cancelled => "unknown",
                },
            }
        })
        .collect()
}
