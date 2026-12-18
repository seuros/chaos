//! What every operator tool shares: the gate on the operator credential and
//! the plumbing for structured results.

use std::sync::Arc;

use mcp_host::prelude::*;
use mcp_host::registry::router::McpToolRouter;
use serde_json::{Value, json};

use crate::McpServerHandle;

#[cfg(test)]
pub(crate) mod testing;

/// The principal the `chaos serve --operator-token` credential authenticates as.
pub const OPERATOR_PRINCIPAL: &str = "chaos-operator";

/// Register an operator tool family on an HTTP MCP server. Call this only for a
/// server behind the operator credential.
pub(crate) fn register<S: Send + Sync + 'static>(
    handle: &McpServerHandle,
    router: McpToolRouter<S>,
    operator: S,
) -> std::io::Result<()> {
    router
        .register_all(handle.server.tool_registry(), Arc::new(operator))
        .map_err(std::io::Error::other)
}

/// The recorded actor for a call, or a refusal naming `what` unless the
/// caller authenticated as the operator.
pub(crate) fn actor(ctx: &ExecutionContext<'_>, what: &str) -> Result<String, ToolError> {
    match ctx.authenticated_principal() {
        Some(principal)
            if principal.source == mcp_host::HTTP_BEARER_PRINCIPAL_SOURCE
                && principal.subject == OPERATOR_PRINCIPAL =>
        {
            Ok(format!(
                "{OPERATOR_PRINCIPAL} (serve --mcp session {})",
                ctx.session_id()
            ))
        }
        _ => Err(ToolError::Execution(format!(
            "{what}: this endpoint requires the operator token"
        ))),
    }
}

pub(crate) fn structured(value: impl serde::Serialize) -> Result<ToolOutput, ToolError> {
    let value = serde_json::to_value(value).map_err(|err| ToolError::Execution(err.to_string()))?;
    ToolOutput::structured(value).map_err(|err| ToolError::Execution(err.to_string()))
}

pub(crate) fn failed(err: anyhow::Error) -> ToolError {
    ToolError::Execution(format!("{err:#}"))
}

pub(crate) fn parse<T: serde::de::DeserializeOwned>(params: Value) -> Result<T, ToolError> {
    serde_json::from_value(params).map_err(|err| ToolError::InvalidArguments(err.to_string()))
}

pub(crate) type Fut<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<ToolOutput, ToolError>> + Send + 'a>>;

pub(crate) fn object(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false
    })
}

pub(crate) fn any_object() -> Value {
    json!({"type": "object"})
}
