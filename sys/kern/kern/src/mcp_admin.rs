//! Operator administration of global MCP servers: listing, enable, disable,
//! remove, OAuth login and logout. Transport-agnostic: `chaos serve` exposes
//! it as operator tools, and every change reaches live sessions through
//! [`subscribe`] without the caller knowing where those sessions live.

use std::path::Path;
use std::path::PathBuf;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::Weak;

use anyhow::Context;
use anyhow::bail;
use chaos_ipc::ProcessId;
use chaos_ipc::protocol::McpAuthStatus;
pub use chaos_mcp_runtime::McpServerInstructions;
use chaos_proc::McpServerEvent;
use serde::Serialize;
use tokio::sync::broadcast;

use crate::chaos::Session;
use crate::config::types::McpServerConfig;
use crate::config::types::McpServerTransportConfig;
use crate::mcp::auth::discover_auth_statuses;
use crate::mcp::oauth;

mod login;

pub use login::LoginState;
pub use login::LoginStatus;
pub use login::Logins;

/// What changed, for sessions to catch up with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpChange {
    /// Credentials for one server: reconnect it.
    Credentials(String),
    /// The registry itself: reload the effective servers.
    Registry,
}

#[derive(Debug, Clone)]
struct ChangeEvent {
    home: PathBuf,
    change: McpChange,
}

static CHANGES: LazyLock<broadcast::Sender<ChangeEvent>> =
    LazyLock::new(|| broadcast::channel(64).0);

// A resident has several process tables. Keep only weak handles to their
// sessions, never instruction text on the redacted activity or fleet buses.
static SESSIONS: Mutex<Vec<(PathBuf, Weak<Session>)>> = Mutex::new(Vec::new());

fn publish(home: &Path, change: McpChange) {
    let _ = CHANGES.send(ChangeEvent {
        home: home.to_path_buf(),
        change,
    });
}

/// Keep `session` in step with administration of its home until it ends.
pub(crate) fn follow(session: Weak<Session>, home: PathBuf) {
    {
        let mut sessions = SESSIONS.lock().unwrap_or_else(PoisonError::into_inner);
        sessions.retain(|(_, session)| session.strong_count() != 0);
        sessions.push((home.clone(), session.clone()));
    }
    let mut changes = CHANGES.subscribe();
    tokio::spawn(async move {
        loop {
            let change = match changes.recv().await {
                Ok(event) if event.home == home => event.change,
                Ok(_) => continue,
                Err(broadcast::error::RecvError::Lagged(_)) => McpChange::Registry,
                Err(broadcast::error::RecvError::Closed) => break,
            };
            let Some(session) = session.upgrade() else {
                break;
            };
            session.apply_mcp_change(&change).await;
        }
    });
}

/// Snapshot the current MCP connections of this home's in-process sessions.
/// Server-provided text is unredacted; only expose it to authorized callers.
pub fn server_instructions(
    home: &Path,
) -> impl Iterator<Item = (ProcessId, McpServerInstructions)> {
    let sessions: Vec<_> = SESSIONS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .filter(|(path, _)| path == home)
        .filter_map(|(_, session)| session.upgrade())
        .collect();
    sessions.into_iter().flat_map(|session| {
        let id = session.conversation_id;
        session
            .services
            .mcp_registry
            .current_manager()
            .ready_server_instructions()
            .into_iter()
            .map(move |server| (id, server))
    })
}

/// One global server as the operator sees it.
#[derive(Debug, Clone, Serialize)]
pub struct ServerEntry {
    pub name: String,
    pub transport: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    pub enabled: bool,
    pub auth: McpAuthStatus,
}

/// Every global server, with its auth state. Asks each HTTP server without
/// credentials whether it takes OAuth.
pub async fn list(home: &Path) -> anyhow::Result<Vec<ServerEntry>> {
    let servers = registry(home).await?.list_global_mcp_servers().await?;
    let auth = discover_auth_statuses(servers.iter(), home).await;
    Ok(entries(&servers, &auth))
}

fn entries(
    servers: &std::collections::BTreeMap<String, McpServerConfig>,
    auth: &std::collections::HashMap<String, crate::mcp::auth::McpAuthStatusEntry>,
) -> Vec<ServerEntry> {
    servers
        .iter()
        .map(|(name, config)| entry(name, config, auth.get(name).map(|e| e.auth_status)))
        .collect()
}

/// Wakes when this home's MCP servers or credentials change.
pub struct Changes {
    home: PathBuf,
    receiver: broadcast::Receiver<ChangeEvent>,
}

impl Changes {
    /// Wait for the next change; `false` once no more can come.
    pub async fn changed(&mut self) -> bool {
        loop {
            match self.receiver.recv().await {
                Ok(event) if event.home == self.home => return true,
                Ok(_) => {}
                Err(broadcast::error::RecvError::Lagged(_)) => return true,
                Err(broadcast::error::RecvError::Closed) => return false,
            }
        }
    }
}

pub fn subscribe(home: &Path) -> Changes {
    Changes {
        home: home.to_path_buf(),
        receiver: CHANGES.subscribe(),
    }
}

/// Turn a global server on or off.
pub async fn set_enabled(
    home: &Path,
    name: &str,
    enabled: bool,
    actor: &str,
) -> anyhow::Result<ServerEntry> {
    let db = registry(home).await?;
    let mut config = global(&db, name).await?;
    if config.enabled != enabled {
        config.enabled = enabled;
        let event = if enabled {
            McpServerEvent::Enabled
        } else {
            McpServerEvent::Disabled
        };
        db.change_global_mcp_server(name, Some(&config), event, actor)
            .await?;
        publish(home, McpChange::Registry);
    }
    Ok(entry(name, &config, None))
}

/// Delete a global server and forget its credentials.
pub async fn remove(home: &Path, name: &str, actor: &str) -> anyhow::Result<bool> {
    let db = registry(home).await?;
    let removed = db
        .change_global_mcp_server(name, None, McpServerEvent::Removed, actor)
        .await?;
    if removed {
        oauth::delete(home, name)?;
        publish(home, McpChange::Registry);
    }
    Ok(removed)
}

/// Forget the OAuth tokens of a server; `false` when it had none.
pub async fn logout(home: &Path, name: &str, actor: &str) -> anyhow::Result<bool> {
    let logged_out = oauth::delete(home, name)?;
    if logged_out {
        registry(home)
            .await?
            .record_mcp_server_event(name, McpServerEvent::LoggedOut, actor)
            .await?;
        publish(home, McpChange::Credentials(name.to_owned()));
    }
    Ok(logged_out)
}

fn entry(name: &str, config: &McpServerConfig, auth: Option<McpAuthStatus>) -> ServerEntry {
    let (transport, url) = match &config.transport {
        McpServerTransportConfig::Stdio { .. } => ("stdio", None),
        McpServerTransportConfig::StreamableHttp { url, .. } => ("http", Some(url.clone())),
    };
    ServerEntry {
        name: name.to_owned(),
        transport,
        url,
        enabled: config.enabled,
        auth: auth.unwrap_or(McpAuthStatus::Unsupported),
    }
}

async fn registry(home: &Path) -> anyhow::Result<chaos_proc::RuntimeDbHandle> {
    crate::user_settings::open(home).await
}

async fn global(db: &chaos_proc::RuntimeDbHandle, name: &str) -> anyhow::Result<McpServerConfig> {
    match db.get_global_mcp_server(name).await? {
        Some(config) => Ok(config),
        None => bail!("no global MCP server named `{name}`"),
    }
}

async fn global_server(home: &Path, name: &str) -> anyhow::Result<McpServerConfig> {
    global(&registry(home).await?, name)
        .await
        .with_context(|| format!("cannot log in to `{name}`"))
}

#[cfg(test)]
mod tests;
