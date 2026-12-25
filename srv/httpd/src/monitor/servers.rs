//! The global MCP servers and logins the pane shows, kept fresh off the
//! request path: renders read a snapshot, a task refreshes it, asking servers
//! without credentials whether they take OAuth so "not logged in" shows.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use chaos_kern::mcp_admin::{self, LoginStatus, Logins, ServerEntry};
use chaos_snitch::tracing;

/// Logins expire without a change to announce it.
const REFRESH: Duration = Duration::from_secs(30);

pub(crate) struct McpWatch {
    logins: Arc<Logins>,
    servers: Arc<Mutex<Vec<ServerEntry>>>,
}

impl McpWatch {
    pub(crate) fn new(logins: Arc<Logins>) -> Self {
        Self {
            logins,
            servers: Arc::default(),
        }
    }

    #[cfg(all(test, feature = "mcpd"))]
    pub(crate) fn logins(&self) -> Arc<Logins> {
        Arc::clone(&self.logins)
    }

    /// Refresh on every change to `home`'s servers, and now and then.
    pub(crate) fn follow(&self, home: PathBuf) {
        let servers = Arc::clone(&self.servers);
        let mut changes = mcp_admin::subscribe(&home);
        tokio::spawn(async move {
            loop {
                match mcp_admin::list(&home).await {
                    Ok(fresh) => *servers.lock().unwrap_or_else(PoisonError::into_inner) = fresh,
                    Err(error) => tracing::warn!(%error, "monitor cannot read MCP servers"),
                }
                tokio::select! {
                    open = changes.changed() => if !open { break },
                    () = tokio::time::sleep(REFRESH) => {}
                }
            }
        });
    }

    pub(super) fn servers(&self) -> Vec<ServerEntry> {
        self.servers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn login_statuses(&self) -> Vec<LoginStatus> {
        self.logins.list()
    }
}
