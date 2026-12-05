//! MCP server administration for the operator over `chaos serve --mcp`:
//! list, OAuth login and logout, enable, disable and remove global servers.
//! Registered only next to the trust tools, behind the operator credential.
//! The core lives in `chaos_kern::mcp_admin`; live sessions catch up on
//! their own.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use chaos_kern::mcp_admin::{self, Logins};
use mcp_host::prelude::*;
use mcp_host::registry::router::{McpToolRouter, tool_info_with_output};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::McpServerHandle;
use crate::operator::{Fut, any_object, failed, object, parse, structured};

pub(crate) struct McpOperator {
    home: PathBuf,
    logins: Logins,
}

/// Where OAuth logins started by the operator send the browser back.
#[derive(Debug, Clone, Default)]
pub struct OperatorLoginCallback {
    pub port: Option<u16>,
    pub url: Option<String>,
}

/// Register the operator MCP administration tools on an HTTP MCP server.
/// Call this only for a server behind the operator credential.
pub fn register_operator_mcp_tools(
    handle: &McpServerHandle,
    chaos_home: &Path,
    callback: OperatorLoginCallback,
) -> std::io::Result<()> {
    tool_router()
        .register_all(
            handle.server.tool_registry(),
            Arc::new(McpOperator {
                home: chaos_home.to_path_buf(),
                logins: Logins::new(chaos_home.to_path_buf(), callback.port, callback.url),
            }),
        )
        .map_err(std::io::Error::other)
}

fn operator_actor(ctx: &ExecutionContext<'_>) -> Result<String, ToolError> {
    crate::operator::actor(ctx, "MCP server administration is an operator decision")
}

fn server_param() -> Value {
    json!({"type": "string", "description": "Name of the global MCP server."})
}

fn login_param() -> Value {
    json!({"type": "string", "description": "The login_id mcp_login returned."})
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ServerParams {
    server: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LoginParams {
    login_id: String,
}

// mcp_list

fn list_info() -> ToolInfo {
    tool_info_with_output(
        "mcp_list",
        None,
        Some(
            "List the global MCP servers with transport, URL, whether each is enabled and its \
             auth state (unsupported, not_logged_in, bearer_token, o_auth), plus logins in \
             flight. Asks each HTTP server without credentials whether it takes OAuth. \
             Changes nothing."
                .to_string(),
        ),
        object(json!({}), &[]),
        any_object(),
    )
}

fn list_handler<'a>(server: &'a McpOperator, ctx: ExecutionContext<'a>) -> Fut<'a> {
    Box::pin(crate::telemetry::tool("mcp_list", async move {
        operator_actor(&ctx)?;
        let servers = mcp_admin::list(&server.home).await.map_err(failed)?;
        structured(json!({"servers": servers, "logins": server.logins.list()}))
    }))
}

// mcp_login

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StartParams {
    server: String,
    #[serde(default)]
    scopes: Option<Vec<String>>,
}

fn login_info() -> ToolInfo {
    tool_info_with_output(
        "mcp_login",
        None,
        Some(
            "Start an OAuth login to a global HTTP MCP server. Open authorization_url in any \
             browser and approve. On this machine the redirect finishes the login by itself: \
             poll mcp_login_status. From another machine the redirect fails to load; copy \
             the address the browser ended on into mcp_login_complete. Starting a login \
             cancels one still pending for the same server. Running sessions reconnect the \
             server once it succeeds."
                .to_string(),
        ),
        object(
            json!({
                "server": server_param(),
                "scopes": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "Scopes to request instead of the configured or discovered ones."
                }
            }),
            &["server"],
        ),
        any_object(),
    )
}

fn login_handler<'a>(server: &'a McpOperator, ctx: ExecutionContext<'a>) -> Fut<'a> {
    Box::pin(crate::telemetry::tool("mcp_login", async move {
        let actor = operator_actor(&ctx)?;
        let params: StartParams = parse(ctx.params.clone())?;
        structured(
            server
                .logins
                .start(&params.server, params.scopes, &actor)
                .await
                .map_err(failed)?,
        )
    }))
}

// mcp_login_complete

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CompleteParams {
    login_id: String,
    redirect_url: String,
}

fn complete_info() -> ToolInfo {
    tool_info_with_output(
        "mcp_login_complete",
        None,
        Some(
            "Finish a pending login with the full address the browser ended on after \
             approval (it carries code and state). A wrong state fails the login. Returns \
             the login's status."
                .to_string(),
        ),
        object(
            json!({
                "login_id": login_param(),
                "redirect_url": {
                    "type": "string",
                    "description": "The browser's address after approval."
                }
            }),
            &["login_id", "redirect_url"],
        ),
        any_object(),
    )
}

fn complete_handler<'a>(server: &'a McpOperator, ctx: ExecutionContext<'a>) -> Fut<'a> {
    Box::pin(crate::telemetry::tool("mcp_login_complete", async move {
        operator_actor(&ctx)?;
        let params: CompleteParams = parse(ctx.params.clone())?;
        structured(
            server
                .logins
                .complete(&params.login_id, &params.redirect_url)
                .await
                .map_err(failed)?,
        )
    }))
}

// mcp_login_status / mcp_login_cancel

fn status_info() -> ToolInfo {
    tool_info_with_output(
        "mcp_login_status",
        None,
        Some(
            "Where a login stands: pending, succeeded, failed (with error), cancelled or \
             expired. Changes nothing."
                .to_string(),
        ),
        object(json!({"login_id": login_param()}), &["login_id"]),
        any_object(),
    )
}

fn status_handler<'a>(server: &'a McpOperator, ctx: ExecutionContext<'a>) -> Fut<'a> {
    Box::pin(crate::telemetry::tool("mcp_login_status", async move {
        operator_actor(&ctx)?;
        let params: LoginParams = parse(ctx.params.clone())?;
        structured(server.logins.status(&params.login_id).map_err(failed)?)
    }))
}

fn cancel_info() -> ToolInfo {
    tool_info_with_output(
        "mcp_login_cancel",
        None,
        Some("Abandon a pending login. A settled login is left as it is.".to_string()),
        object(json!({"login_id": login_param()}), &["login_id"]),
        any_object(),
    )
}

fn cancel_handler<'a>(server: &'a McpOperator, ctx: ExecutionContext<'a>) -> Fut<'a> {
    Box::pin(crate::telemetry::tool("mcp_login_cancel", async move {
        operator_actor(&ctx)?;
        let params: LoginParams = parse(ctx.params.clone())?;
        structured(
            server
                .logins
                .cancel(&params.login_id)
                .await
                .map_err(failed)?,
        )
    }))
}

// mcp_logout

fn logout_info() -> ToolInfo {
    tool_info_with_output(
        "mcp_logout",
        None,
        Some(
            "Forget a server's OAuth tokens. Running sessions reconnect it without them. \
             Audited with the operator as actor."
                .to_string(),
        ),
        object(json!({"server": server_param()}), &["server"]),
        any_object(),
    )
}

fn logout_handler<'a>(server: &'a McpOperator, ctx: ExecutionContext<'a>) -> Fut<'a> {
    Box::pin(crate::telemetry::tool("mcp_logout", async move {
        let actor = operator_actor(&ctx)?;
        let params: ServerParams = parse(ctx.params.clone())?;
        let logged_out = mcp_admin::logout(&server.home, &params.server, &actor)
            .await
            .map_err(failed)?;
        structured(json!({"server": params.server, "logged_out": logged_out}))
    }))
}

// mcp_set_enabled

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EnabledParams {
    server: String,
    enabled: bool,
}

fn set_enabled_info() -> ToolInfo {
    tool_info_with_output(
        "mcp_set_enabled",
        None,
        Some(
            "Enable or disable a global MCP server. Running sessions reload their servers. \
             Audited with the operator as actor."
                .to_string(),
        ),
        object(
            json!({"server": server_param(), "enabled": {"type": "boolean"}}),
            &["server", "enabled"],
        ),
        any_object(),
    )
}

fn set_enabled_handler<'a>(server: &'a McpOperator, ctx: ExecutionContext<'a>) -> Fut<'a> {
    Box::pin(crate::telemetry::tool("mcp_set_enabled", async move {
        let actor = operator_actor(&ctx)?;
        let params: EnabledParams = parse(ctx.params.clone())?;
        structured(
            mcp_admin::set_enabled(&server.home, &params.server, params.enabled, &actor)
                .await
                .map_err(failed)?,
        )
    }))
}

// mcp_remove

fn remove_info() -> ToolInfo {
    tool_info_with_output(
        "mcp_remove",
        None,
        Some(
            "Delete a global MCP server and its OAuth tokens. Running sessions reload their \
             servers. Audited with the operator as actor."
                .to_string(),
        ),
        object(json!({"server": server_param()}), &["server"]),
        any_object(),
    )
}

fn remove_handler<'a>(server: &'a McpOperator, ctx: ExecutionContext<'a>) -> Fut<'a> {
    Box::pin(crate::telemetry::tool("mcp_remove", async move {
        let actor = operator_actor(&ctx)?;
        let params: ServerParams = parse(ctx.params.clone())?;
        let removed = mcp_admin::remove(&server.home, &params.server, &actor)
            .await
            .map_err(failed)?;
        structured(json!({"server": params.server, "removed": removed}))
    }))
}

pub(crate) fn tool_router() -> McpToolRouter<McpOperator> {
    McpToolRouter::new()
        .with_tool(list_info(), list_handler, None)
        .with_tool(login_info(), login_handler, None)
        .with_tool(complete_info(), complete_handler, None)
        .with_tool(status_info(), status_handler, None)
        .with_tool(cancel_info(), cancel_handler, None)
        .with_tool(logout_info(), logout_handler, None)
        .with_tool(set_enabled_info(), set_enabled_handler, None)
        .with_tool(remove_info(), remove_handler, None)
}

#[cfg(test)]
mod tests;
