//! This machine's global MCP servers: whether each is on and how it signs
//! in, and logins waiting for approval. Read-only like the rest of the
//! pane: no authorization URLs, which would let a viewer approve them.

use chaos_ipc::protocol::McpAuthStatus;
use chaos_kern::mcp_admin::{LoginState, LoginStatus, ServerEntry};
use serde::Serialize;

use super::super::board;
use super::super::view::Widget;

#[derive(Serialize)]
pub(in crate::monitor) struct McpServers {
    /// Another machine's view: its servers are not on this board.
    pub shown: bool,
    pub servers: Vec<ServerRow>,
    pub logins: Vec<LoginRow>,
}

#[derive(Serialize)]
pub(in crate::monitor) struct ServerRow {
    pub name: String,
    pub transport: &'static str,
    pub enabled: bool,
    pub auth: &'static str,
    pub tone: &'static str,
}

#[derive(Serialize)]
pub(in crate::monitor) struct LoginRow {
    pub server: String,
    pub state: &'static str,
    pub tone: &'static str,
    /// Time left while pending.
    pub left: Option<String>,
}

impl Widget for McpServers {
    const NAME: &'static str = "mcp_servers";
}

impl McpServers {
    /// `now_s`: seconds since the Unix epoch.
    pub(in crate::monitor) fn from(
        servers: &[ServerEntry],
        logins: &[LoginStatus],
        host: Option<&str>,
        now_s: i64,
    ) -> Self {
        let shown = host.is_none_or(|host| host == chaos_kern::activity::fleet::local_host());
        if !shown {
            return Self {
                shown,
                servers: Vec::new(),
                logins: Vec::new(),
            };
        }
        Self {
            shown,
            servers: servers.iter().map(ServerRow::from).collect(),
            logins: logins
                .iter()
                .map(|login| LoginRow::from(login, now_s))
                .collect(),
        }
    }
}

impl ServerRow {
    fn from(server: &ServerEntry) -> Self {
        let (auth, tone) = match server.auth {
            McpAuthStatus::OAuth => ("oauth", "good"),
            McpAuthStatus::BearerToken => ("token", "good"),
            McpAuthStatus::NotLoggedIn => ("not logged in", "ask"),
            McpAuthStatus::Unsupported => ("no sign-in", "quiet"),
        };
        Self {
            name: server.name.clone(),
            transport: server.transport,
            enabled: server.enabled,
            auth,
            tone: if server.enabled { tone } else { "quiet" },
        }
    }
}

impl LoginRow {
    fn from(login: &LoginStatus, now_s: i64) -> Self {
        let (state, tone) = match login.state {
            LoginState::Pending => ("waiting for approval", "ask"),
            LoginState::Succeeded => ("logged in", "good"),
            LoginState::Failed => ("failed", "bad"),
            LoginState::Cancelled => ("cancelled", "quiet"),
            LoginState::Expired => ("expired", "quiet"),
        };
        let left = (login.state == LoginState::Pending).then(|| {
            let seconds = u64::try_from(login.expires_at.saturating_sub(now_s)).unwrap_or(0);
            board::duration(seconds.saturating_mul(1000))
        });
        Self {
            server: login.server.clone(),
            state,
            tone,
            left,
        }
    }
}
