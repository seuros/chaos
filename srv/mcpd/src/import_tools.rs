//! Operator import of another agent's history over `chaos serve --mcp`:
//! sessions into the journal, memories into Recall. Registered only behind the
//! operator credential, like trust administration. The core and the format
//! live in `chaos_kern::import_admin`; an importer calls `import_capabilities`
//! first and refuses to run against a format it was not built for.

use std::path::{Path, PathBuf};

use chaos_ipc::ProcessId;
use chaos_kern::import_admin::{self, Item, Memory, SessionHeader};
use mcp_host::prelude::*;
use mcp_host::registry::router::{McpToolRouter, tool_info_with_output};
use serde::Deserialize;
use serde_json::json;

use crate::McpServerHandle;
use crate::operator::{Fut, any_object, failed, object, parse, structured};

pub(crate) struct ImportOperator {
    home: PathBuf,
}

pub fn register_operator_import_tools(
    handle: &McpServerHandle,
    chaos_home: &Path,
) -> std::io::Result<()> {
    crate::operator::register(
        handle,
        tool_router(),
        ImportOperator {
            home: chaos_home.to_path_buf(),
        },
    )
}

fn operator_actor(ctx: &ExecutionContext<'_>) -> Result<String, ToolError> {
    crate::operator::actor(ctx, "importing history is an operator action")
}

/// A refusal is the caller's to fix, so it must not count against the tool's
/// circuit breaker the way a broken chaos does.
fn rejected(err: anyhow::Error) -> ToolError {
    if err
        .chain()
        .any(<dyn std::error::Error>::is::<import_admin::Refused>)
    {
        ToolError::InvalidArguments(format!("{err:#}"))
    } else {
        failed(err)
    }
}

fn format_schema() -> serde_json::Value {
    json!({
        "type": "string",
        "description": "Import format; must equal import_capabilities.format."
    })
}

// import_capabilities

fn capabilities_info() -> ToolInfo {
    tool_info_with_output(
        "import_capabilities",
        None,
        Some(
            "The import format this chaos speaks and its batch limit. Importers call this \
             first and stop if the format is not theirs. Changes nothing."
                .to_string(),
        ),
        object(json!({}), &[]),
        any_object(),
    )
}

fn capabilities_handler<'a>(_server: &'a ImportOperator, ctx: ExecutionContext<'a>) -> Fut<'a> {
    Box::pin(crate::telemetry::tool("import_capabilities", async move {
        operator_actor(&ctx)?;
        structured(import_admin::capabilities())
    }))
}

// import_session_status

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StatusParams {
    format: String,
    process_id: ProcessId,
}

fn status_info() -> ToolInfo {
    tool_info_with_output(
        "import_session_status",
        None,
        Some(
            "Whether an imported session exists and the index of the next item it expects. \
             A finished import needs nothing; an interrupted one resumes from next_index. \
             Changes nothing."
                .to_string(),
        ),
        object(
            json!({"format": format_schema(), "process_id": {"type": "string"}}),
            &["format", "process_id"],
        ),
        any_object(),
    )
}

fn status_handler<'a>(server: &'a ImportOperator, ctx: ExecutionContext<'a>) -> Fut<'a> {
    Box::pin(crate::telemetry::tool(
        "import_session_status",
        async move {
            operator_actor(&ctx)?;
            let params: StatusParams = parse(ctx.params.clone())?;
            structured(
                import_admin::session_status(&server.home, &params.format, params.process_id)
                    .await
                    .map_err(rejected)?,
            )
        },
    ))
}

// import_session_append

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AppendParams {
    format: String,
    session: SessionHeader,
    start_index: u64,
    items: Vec<Item>,
}

fn append_info() -> ToolInfo {
    let item = json!({
        "type": "object",
        "required": ["kind", "timestamp"],
        "properties": {
            "kind": {
                "type": "string",
                "enum": ["user", "assistant", "reasoning", "tool_call", "tool_result", "compaction"]
            },
            "timestamp": {"type": "string", "format": "date-time"}
        }
    });
    tool_info_with_output(
        "import_session_append",
        None,
        Some(
            "Append a batch of items to an imported session, creating it when start_index is \
             0. A batch must start exactly where the session ends; anything else is refused \
             with the index to resume from, so a retried call never duplicates history. A \
             session with a parent is recorded as that session's subagent."
                .to_string(),
        ),
        object(
            json!({
                "format": format_schema(),
                "session": {
                    "type": "object",
                    "required": ["process_id", "origin", "cwd", "created_at"],
                    "properties": {
                        "process_id": {"type": "string"},
                        "parent": {
                            "type": "object",
                            "required": ["process_id", "depth"],
                            "properties": {
                                "process_id": {"type": "string"},
                                "depth": {"type": "integer"}
                            }
                        },
                        "origin": {
                            "type": "object",
                            "required": ["agent", "version"],
                            "properties": {
                                "agent": {"type": "string"},
                                "version": {"type": "string"}
                            }
                        },
                        "cwd": {"type": "string", "description": "Absolute directory."},
                        "created_at": {"type": "string", "format": "date-time"},
                        "title": {"type": "string"},
                        "model_provider": {"type": "string"}
                    }
                },
                "start_index": {"type": "integer", "minimum": 0},
                "items": {"type": "array", "items": item}
            }),
            &["format", "session", "start_index", "items"],
        ),
        any_object(),
    )
}

fn append_handler<'a>(server: &'a ImportOperator, ctx: ExecutionContext<'a>) -> Fut<'a> {
    Box::pin(crate::telemetry::tool(
        "import_session_append",
        async move {
            operator_actor(&ctx)?;
            let params: AppendParams = parse(ctx.params.clone())?;
            structured(
                import_admin::append_session(
                    &server.home,
                    &params.format,
                    params.session,
                    params.start_index,
                    params.items,
                )
                .await
                .map_err(rejected)?,
            )
        },
    ))
}

// import_memory

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MemoryParams {
    format: String,
    #[serde(default)]
    workspace: Option<String>,
    memory: Memory,
}

fn memory_info() -> ToolInfo {
    tool_info_with_output(
        "import_memory",
        None,
        Some(
            "Store a memory in the Recall scope of the project checked out at memory.cwd, \
             replacing one with the same id. An unregistered directory is registered in \
             `workspace` and bound to this installation; without a workspace it is refused. \
             Needs PostgreSQL and a Recall model already cached by a session."
                .to_string(),
        ),
        object(
            json!({
                "format": format_schema(),
                "workspace": {
                    "type": "string",
                    "description": "Workspace id or code for new projects."
                },
                "memory": {
                    "type": "object",
                    "required": ["cwd", "id", "content"],
                    "properties": {
                        "cwd": {"type": "string"},
                        "id": {"type": "string"},
                        "content": {"type": "string"},
                        "metadata": {"type": "object"},
                        "sources": {"type": "array", "items": {"type": "string"}}
                    }
                }
            }),
            &["format", "memory"],
        ),
        any_object(),
    )
}

fn memory_handler<'a>(server: &'a ImportOperator, ctx: ExecutionContext<'a>) -> Fut<'a> {
    Box::pin(crate::telemetry::tool("import_memory", async move {
        operator_actor(&ctx)?;
        let params: MemoryParams = parse(ctx.params.clone())?;
        structured(
            import_admin::import_memory(
                &server.home,
                &params.format,
                params.workspace.as_deref(),
                params.memory,
            )
            .await
            .map_err(rejected)?,
        )
    }))
}

pub(crate) fn tool_router() -> McpToolRouter<ImportOperator> {
    McpToolRouter::new()
        .with_tool(capabilities_info(), capabilities_handler, None)
        .with_tool(status_info(), status_handler, None)
        .with_tool(append_info(), append_handler, None)
        .with_tool(memory_info(), memory_handler, None)
}

#[cfg(test)]
mod tests;
