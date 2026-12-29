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
    /// How it signs in; none for a server with no sign-in to speak of (stdio), which shows no badge.
    pub auth: Option<&'static str>,
    pub tone: &'static str,
    /// The server's own colour.
    pub hue: usize,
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
            servers: servers
                .iter()
                .enumerate()
                .map(|(index, server)| ServerRow::from(server, index))
                .collect(),
            logins: logins
                .iter()
                .map(|login| LoginRow::from(login, now_s))
                .collect(),
        }
    }
}

impl ServerRow {
    /// `index`: the row's place in the list, so neighbours never share a colour.
    fn from(server: &ServerEntry, index: usize) -> Self {
        let (auth, tone) = match server.auth {
            McpAuthStatus::OAuth => (Some("oauth"), "ok"),
            McpAuthStatus::BearerToken => (Some("token"), "ok"),
            McpAuthStatus::NotLoggedIn => (Some("not logged in"), "warn"),
            McpAuthStatus::Unsupported => (None, "unknown"),
        };
        Self {
            name: server.name.clone(),
            transport: server.transport,
            enabled: server.enabled,
            auth,
            tone: if server.enabled { tone } else { "unknown" },
            hue: index % super::map::HUES,
        }
    }
}

impl LoginRow {
    fn from(login: &LoginStatus, now_s: i64) -> Self {
        let (state, tone) = match login.state {
            LoginState::Pending => ("waiting for approval", "warn"),
            LoginState::Succeeded => ("logged in", "ok"),
            LoginState::Failed => ("failed", "bad"),
            LoginState::Cancelled => ("cancelled", "unknown"),
            LoginState::Expired => ("expired", "unknown"),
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
