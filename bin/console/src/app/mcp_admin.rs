//! `/mcp` server administration, run off the UI loop and reported into the
//! transcript. Global servers go through `chaos_kern::mcp_admin`, which live
//! sessions follow on their own; project servers are edited in `.mcp.json`
//! and the session reloads them.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use chaos_kern::McpServerActionParams;
use chaos_kern::config::types::McpServerConfig;
use chaos_kern::mcp_admin::{self, LoginState, Logins};
use chaos_kern::project_server_action;
use libui::app_event::{AppEvent, McpAdminAction, McpAdminRequest};
use libui::app_event_sender::AppEventSender;
use libui::history_cell;

use super::App;

/// Recorded as the actor of changes made from the console.
const ACTOR: &str = "console";
const LOGIN_POLL: Duration = Duration::from_millis(500);

impl App {
    pub(super) fn run_mcp_admin(&self, request: McpAdminRequest) {
        let tx = self.app_event_tx.clone();
        let home = self.config.chaos_home.clone();
        let logins = Arc::clone(&self.mcp_logins);
        tokio::spawn(async move {
            let server = request.server.clone();
            match administer(&home, &logins, &tx, request).await {
                Ok(message) => info(&tx, message),
                Err(error) => tx.send(AppEvent::InsertHistoryCell(Box::new(
                    history_cell::new_error_event(format!("MCP server `{server}`: {error:#}")),
                ))),
            }
        });
    }
}

fn info(tx: &AppEventSender, message: String) {
    tx.send(AppEvent::InsertHistoryCell(Box::new(
        history_cell::new_info_event(message, None),
    )));
}

async fn administer(
    home: &Path,
    logins: &Logins,
    tx: &AppEventSender,
    request: McpAdminRequest,
) -> anyhow::Result<String> {
    let McpAdminRequest {
        server,
        action,
        project,
        process_id,
        config,
    } = request;
    match action {
        McpAdminAction::Login => {
            let config = config.ok_or_else(|| anyhow::anyhow!("not configured in this session"))?;
            login(logins, tx, &server, &config).await
        }
        McpAdminAction::Logout => Ok(if mcp_admin::logout(home, &server, ACTOR).await? {
            format!("Logged out of `{server}`.")
        } else {
            format!("`{server}` had no OAuth tokens.")
        }),
        McpAdminAction::SetEnabled(_) | McpAdminAction::Remove => {
            let verb = match action {
                McpAdminAction::SetEnabled(true) => "enable",
                McpAdminAction::SetEnabled(false) => "disable",
                _ => "remove",
            };
            match project {
                Some(path) => {
                    project_server_action(
                        &path,
                        McpServerActionParams {
                            name: server.clone(),
                            action: verb.to_owned(),
                        },
                    )
                    .map_err(anyhow::Error::msg)?;
                    if let Some(process_id) = process_id {
                        tx.send(AppEvent::ReloadProjectMcpForProcess(process_id));
                    }
                }
                None => match action {
                    McpAdminAction::SetEnabled(enabled) => {
                        mcp_admin::set_enabled(home, &server, enabled, ACTOR).await?;
                    }
                    _ => {
                        mcp_admin::remove(home, &server, ACTOR).await?;
                    }
                },
            }
            Ok(format!("MCP server `{server}`: {verb}d."))
        }
    }
}

async fn login(
    logins: &Logins,
    tx: &AppEventSender,
    server: &str,
    config: &McpServerConfig,
) -> anyhow::Result<String> {
    let started = logins.start_for(server, config, None, ACTOR).await?;
    let url = &started.authorization_url;
    info(
        tx,
        match webbrowser::open(url) {
            Ok(()) => {
                format!("Opened your browser to sign in to `{server}`. Waiting for approval.")
            }
            Err(_) => format!("Open this page to sign in to `{server}`:\n{url}"),
        },
    );
    loop {
        tokio::time::sleep(LOGIN_POLL).await;
        let status = logins.status(&started.login_id)?;
        match status.state {
            LoginState::Pending => {}
            LoginState::Succeeded => {
                return Ok(format!("Signed in to `{server}`; reconnecting it."));
            }
            LoginState::Failed => anyhow::bail!(
                "sign-in failed: {}",
                status.error.unwrap_or_else(|| "unknown error".to_owned())
            ),
            LoginState::Cancelled => {
                return Ok(format!(
                    "Sign-in to `{server}` was replaced by a newer one."
                ));
            }
            LoginState::Expired => {
                return Ok(format!(
                    "Sign-in to `{server}` expired before it was approved."
                ));
            }
        }
    }
}
