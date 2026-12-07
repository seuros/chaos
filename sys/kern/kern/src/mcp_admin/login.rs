//! Pending OAuth logins. A login settles once: by the browser reaching the
//! loopback listener, by a redirect pasted back from a browser that could
//! not, by cancellation, or by running out of time.

use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::time::Duration;

use chaos_proc::McpServerEvent;
use serde::Serialize;
use tokio::task::AbortHandle;

use super::McpChange;
use super::global_server;
use super::publish;
use super::registry;
use crate::mcp::oauth;
use crate::mcp::oauth::LoginRequest;
use crate::mcp::oauth::PendingLogin;

/// Settled logins are kept this long for status queries.
const SETTLED_RETENTION: Duration = Duration::from_secs(600);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LoginState {
    Pending,
    Succeeded,
    Failed,
    Cancelled,
    Expired,
}

/// Where one login stands.
#[derive(Debug, Clone, Serialize)]
pub struct LoginStatus {
    pub login_id: String,
    pub server: String,
    pub state: LoginState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The page to approve access on; open it in any browser.
    pub authorization_url: String,
    /// Seconds since the Unix epoch.
    pub expires_at: i64,
}

struct Login {
    pending: PendingLogin,
    actor: String,
    status: Mutex<LoginStatus>,
    settling: tokio::sync::Mutex<()>,
    settled_at: Mutex<Option<std::time::Instant>>,
    waiter: Mutex<Option<AbortHandle>>,
}

impl Login {
    fn status(&self) -> LoginStatus {
        self.status
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn is_pending(&self) -> bool {
        self.status().state == LoginState::Pending
    }

    fn mark(&self, state: LoginState, error: Option<String>) {
        let mut status = self.status.lock().unwrap_or_else(PoisonError::into_inner);
        status.state = state;
        status.error = error;
        *self
            .settled_at
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(std::time::Instant::now());
    }

    /// Stop listening for the browser once settled from elsewhere.
    fn stop_waiting(&self) {
        if let Some(waiter) = self
            .waiter
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            waiter.abort();
        }
    }

    /// Finish with `callback` unless the login already settled.
    async fn settle(&self, home: &Path, callback: anyhow::Result<oauth::Callback>) -> LoginStatus {
        let _settling = self.settling.lock().await;
        if !self.is_pending() {
            return self.status();
        }
        let server = self.pending.server_name().to_owned();
        let outcome = match callback {
            Ok(callback) => self.pending.finish(home, &callback).await,
            Err(error) => Err(error),
        };
        match outcome {
            Ok(()) => {
                if let Err(error) = record(home, &server, &self.actor).await {
                    tracing::warn!("failed to audit MCP login to `{server}`: {error:#}");
                }
                self.mark(LoginState::Succeeded, None);
                publish(home, McpChange::Credentials(server));
            }
            Err(error) => self.mark(LoginState::Failed, Some(format!("{error:#}"))),
        }
        self.status()
    }
}

async fn record(home: &Path, server: &str, actor: &str) -> anyhow::Result<()> {
    registry(home)
        .await?
        .record_mcp_server_event(server, McpServerEvent::LoggedIn, actor)
        .await
}

/// The logins in flight for one home.
pub struct Logins {
    home: PathBuf,
    callback_port: Option<u16>,
    callback_url: Option<String>,
    client_metadata_url: Option<String>,
    logins: Mutex<HashMap<String, Arc<Login>>>,
}

impl Logins {
    pub fn new(home: PathBuf, callback_port: Option<u16>, callback_url: Option<String>) -> Self {
        Self {
            home,
            callback_port,
            callback_url,
            client_metadata_url: None,
            logins: Mutex::default(),
        }
    }

    /// Identify with this client metadata document instead of the default.
    #[must_use]
    pub fn client_metadata_url(mut self, url: Option<String>) -> Self {
        self.client_metadata_url = url;
        self
    }

    /// Begin a login to a global server. Any login still pending for it is
    /// cancelled. Approve at the returned URL; the browser's redirect, or
    /// the address it landed on passed to [`Self::complete`], finishes it.
    pub async fn start(
        &self,
        server: &str,
        scopes: Option<Vec<String>>,
        actor: &str,
    ) -> anyhow::Result<LoginStatus> {
        let config = global_server(&self.home, server).await?;
        self.start_for(server, &config, scopes, actor).await
    }

    /// [`Self::start`] for a server as a session sees it, global or project.
    pub async fn start_for(
        &self,
        server: &str,
        config: &crate::config::types::McpServerConfig,
        scopes: Option<Vec<String>>,
        actor: &str,
    ) -> anyhow::Result<LoginStatus> {
        let mut request = LoginRequest::for_server(server, config, scopes).await?;
        request.callback_port = request.callback_port.or(self.callback_port);
        request.callback_url.clone_from(&self.callback_url);
        request
            .client_metadata_url
            .clone_from(&self.client_metadata_url);
        let pending = oauth::begin_login(request).await?;

        let now = jiff::Timestamp::now().as_second();
        let status = LoginStatus {
            login_id: uuid::Uuid::new_v4().to_string(),
            server: server.to_owned(),
            state: LoginState::Pending,
            error: None,
            authorization_url: pending.authorization_url().to_string(),
            expires_at: now.saturating_add(oauth::LOGIN_TIMEOUT.as_secs().cast_signed()),
        };
        let login = Arc::new(Login {
            pending,
            actor: actor.to_owned(),
            status: Mutex::new(status.clone()),
            settling: tokio::sync::Mutex::default(),
            settled_at: Mutex::default(),
            waiter: Mutex::default(),
        });

        let waiter = {
            let login = Arc::clone(&login);
            let home = self.home.clone();
            tokio::spawn(async move {
                match tokio::time::timeout(oauth::LOGIN_TIMEOUT, login.pending.wait()).await {
                    Ok(callback) => {
                        login.settle(&home, callback).await;
                    }
                    Err(_) => {
                        let _settling = login.settling.lock().await;
                        if login.is_pending() {
                            login.mark(LoginState::Expired, None);
                        }
                    }
                }
            })
        };
        *login.waiter.lock().unwrap_or_else(PoisonError::into_inner) = Some(waiter.abort_handle());

        let mut logins = self.logins.lock().unwrap_or_else(PoisonError::into_inner);
        logins.retain(|_, login| !login.expired());
        for previous in logins.values() {
            if previous.pending.server_name() == server && previous.is_pending() {
                previous.mark(
                    LoginState::Cancelled,
                    Some("replaced by a new login".into()),
                );
                previous.stop_waiting();
            }
        }
        logins.insert(status.login_id.clone(), login);
        Ok(status)
    }

    /// Finish a login with the address the browser landed on.
    pub async fn complete(&self, login_id: &str, redirect: &str) -> anyhow::Result<LoginStatus> {
        let login = self.get(login_id)?;
        let callback = login.pending.callback_from_redirect(redirect);
        let status = login.settle(&self.home, callback).await;
        login.stop_waiting();
        Ok(status)
    }

    pub fn status(&self, login_id: &str) -> anyhow::Result<LoginStatus> {
        Ok(self.get(login_id)?.status())
    }

    pub async fn cancel(&self, login_id: &str) -> anyhow::Result<LoginStatus> {
        let login = self.get(login_id)?;
        let _settling = login.settling.lock().await;
        if login.is_pending() {
            login.mark(LoginState::Cancelled, None);
        }
        login.stop_waiting();
        Ok(login.status())
    }

    /// Every login still pending or recently settled, newest last.
    pub fn list(&self) -> Vec<LoginStatus> {
        let mut logins = self.logins.lock().unwrap_or_else(PoisonError::into_inner);
        logins.retain(|_, login| !login.expired());
        let mut statuses: Vec<_> = logins.values().map(|login| login.status()).collect();
        statuses.sort_by_key(|status| status.expires_at);
        statuses
    }

    fn get(&self, login_id: &str) -> anyhow::Result<Arc<Login>> {
        self.logins
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(login_id)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("no MCP login `{login_id}`"))
    }
}

impl Login {
    fn expired(&self) -> bool {
        self.settled_at
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some_and(|at| at.elapsed() > SETTLED_RETENTION)
    }
}
