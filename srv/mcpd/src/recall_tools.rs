//! Operator Recall maintenance over `chaos serve --mcp`, behind the operator
//! credential like trust administration and imports.

use std::path::{Path, PathBuf};

use chaos_kern::recall_admin;
use mcp_host::prelude::*;
use mcp_host::registry::router::{McpToolRouter, tool_info_with_output};
use serde_json::json;

use crate::McpServerHandle;
use crate::operator::{Fut, any_object, failed, object, structured};

pub(crate) struct RecallOperator {
    home: PathBuf,
}

pub fn register_operator_recall_tools(
    handle: &McpServerHandle,
    chaos_home: &Path,
) -> std::io::Result<()> {
    crate::operator::register(
        handle,
        tool_router(),
        RecallOperator {
            home: chaos_home.to_path_buf(),
        },
    )
}

fn reindex_info() -> ToolInfo {
    tool_info_with_output(
        "recall_reindex",
        None,
        Some(
            "Re-embed every Recall memory indexed by another model with the model sessions \
             now load, and bind it. Run it when recall refuses to start after an upgrade with \
             a model mismatch. Needs the model already cached by a session; returns how many \
             memories changed."
                .to_string(),
        ),
        object(json!({}), &[]),
        any_object(),
    )
}

fn reindex_handler<'a>(server: &'a RecallOperator, ctx: ExecutionContext<'a>) -> Fut<'a> {
    Box::pin(crate::telemetry::tool("recall_reindex", async move {
        crate::operator::actor(&ctx, "reindexing recall is an operator action")?;
        structured(recall_admin::reindex(&server.home).await.map_err(failed)?)
    }))
}

pub(crate) fn tool_router() -> McpToolRouter<RecallOperator> {
    McpToolRouter::new().with_tool(reindex_info(), reindex_handler, None)
}

#[cfg(test)]
mod tests;
