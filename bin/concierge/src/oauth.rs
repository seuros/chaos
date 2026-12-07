//! OAuth for remote MCP servers: the browser login, the vault entry it
//! leaves behind, and the authorizer a connection refreshes it through.

use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::Weak;
use std::time::Duration;

use anyhow::Context;
use anyhow::Result;
use chaos_snitch::tracing::warn;
use chaos_vault::LocalSecretsBackend;
pub use mcp_guest::oauth::Callback;
use mcp_guest::oauth::ClientCredentials;
use mcp_guest::oauth::ClientRegistration;
use mcp_guest::oauth::LockFuture;
use mcp_guest::oauth::LoopbackListener;
use mcp_guest::oauth::OAuthAuthorizer;
use mcp_guest::oauth::OAuthClient;
use mcp_guest::oauth::OAuthError;
use mcp_guest::oauth::OAuthTokens;
use mcp_guest::oauth::Pkce;
use mcp_guest::oauth::StoreLock;
use mcp_guest::oauth::TokenStore;
use mcp_guest::oauth::random_state;
use serde::Deserialize;
use serde::Serialize;

use chaos_sysctl::types::McpServerConfig;
use chaos_sysctl::types::McpServerTransportConfig;

use crate::auth::OAuthProviderError;
use crate::auth::discover_supported_scopes;
use crate::auth::resolve_oauth_scopes;

const KEY_PREFIX: &str = "chaos-mcp-oauth/";
/// Held across one refresh, so processes sharing a home spend a rotating
/// refresh token once between them.
const REFRESH_LOCK: &str = "mcp-oauth.lock";
const CLIENT_NAME: &str = "Chaos";
/// Chaos's client metadata document; servers that take one need no
/// registration. It lists only loopback redirects.
pub const DEFAULT_CLIENT_METADATA_URL: &str =
    "https://freechaos.github.io/oauth/client-metadata.json";
pub const LOGIN_TIMEOUT: Duration = Duration::from_secs(300);

/// What a login leaves in the vault for one server.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredCredentials {
    /// The endpoint the tokens were issued for; a server moved elsewhere
    /// needs a new login.
    pub url: String,
    pub client: OAuthClient,
    pub tokens: OAuthTokens,
}

fn key(server_name: &str) -> String {
    format!("{KEY_PREFIX}{server_name}")
}

fn vault(chaos_home: &Path) -> LocalSecretsBackend {
    LocalSecretsBackend::shared(chaos_home.to_path_buf())
}

/// The credentials stored for `server_name`, if they were issued for `url`.
pub fn load(chaos_home: &Path, server_name: &str, url: &str) -> Result<Option<StoredCredentials>> {
    let Some(raw) = vault(chaos_home).load_credential(&key(server_name))? else {
        return Ok(None);
    };
    let stored: StoredCredentials =
        serde_json::from_str(&raw).context("stored MCP OAuth credentials are unreadable")?;
    Ok((stored.url == url).then_some(stored))
}

pub fn save(chaos_home: &Path, server_name: &str, credentials: &StoredCredentials) -> Result<()> {
    write(chaos_home, server_name, credentials)?;
    forget_shared(chaos_home, server_name);
    Ok(())
}

fn write(chaos_home: &Path, server_name: &str, credentials: &StoredCredentials) -> Result<()> {
    vault(chaos_home).save_credential(&key(server_name), &serde_json::to_string(credentials)?)
}

/// Forget the credentials for `server_name`; `false` when there were none.
pub fn delete(chaos_home: &Path, server_name: &str) -> Result<bool> {
    let deleted = vault(chaos_home).delete_credential(&key(server_name))?;
    forget_shared(chaos_home, server_name);
    Ok(deleted)
}

/// The authorizer for a connection to `url`, when `server_name` is logged
/// in. Connections in this process share one per server, so a refresh is
/// spent once; refreshed tokens go back to the vault for everyone else.
pub fn authorizer(
    chaos_home: &Path,
    server_name: &str,
    url: &str,
) -> Result<Option<Arc<OAuthAuthorizer>>> {
    let key = (
        chaos_home.to_path_buf(),
        server_name.to_owned(),
        url.to_owned(),
    );
    let mut shared = SHARED.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(authorizer) = shared.get(&key).and_then(Weak::upgrade) {
        return Ok(Some(authorizer));
    }
    let Some(StoredCredentials { client, tokens, .. }) = load(chaos_home, server_name, url)? else {
        return Ok(None);
    };
    let store = VaultTokenStore {
        home: key.0.clone(),
        name: key.1.clone(),
        url: key.2.clone(),
        client: client.clone(),
    };
    let authorizer = Arc::new(OAuthAuthorizer::new(client, tokens).store(store));
    shared.retain(|_, authorizer| authorizer.strong_count() > 0);
    shared.insert(key, Arc::downgrade(&authorizer));
    Ok(Some(authorizer))
}

type SharedKey = (PathBuf, String, String);

static SHARED: LazyLock<Mutex<HashMap<SharedKey, Weak<OAuthAuthorizer>>>> =
    LazyLock::new(Mutex::default);

/// New credentials are not handed to connections already holding the old ones.
fn forget_shared(chaos_home: &Path, server_name: &str) {
    SHARED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .retain(|(home, name, _), _| !(home == chaos_home && name == server_name));
}

struct VaultTokenStore {
    home: PathBuf,
    name: String,
    url: String,
    client: OAuthClient,
}

impl TokenStore for VaultTokenStore {
    fn load(&self) -> Option<OAuthTokens> {
        match load(&self.home, &self.name, &self.url) {
            Ok(stored) => stored.map(|stored| stored.tokens),
            Err(error) => {
                warn!(
                    "failed to read OAuth tokens for MCP server `{}`: {error:#}",
                    self.name
                );
                None
            }
        }
    }

    fn save(&self, tokens: &OAuthTokens) {
        let credentials = StoredCredentials {
            url: self.url.clone(),
            client: self.client.clone(),
            tokens: tokens.clone(),
        };
        if let Err(error) = write(&self.home, &self.name, &credentials) {
            warn!(
                "failed to store refreshed OAuth tokens for MCP server `{}`: {error:#}",
                self.name
            );
        }
    }

    fn lock(&self) -> LockFuture<'_> {
        let path = self.home.join(REFRESH_LOCK);
        Box::pin(async move {
            let locked = tokio::task::spawn_blocking(move || -> std::io::Result<std::fs::File> {
                use std::os::unix::fs::OpenOptionsExt;
                let file = std::fs::OpenOptions::new()
                    .create(true)
                    .truncate(false)
                    .write(true)
                    .mode(0o600)
                    .open(path)?;
                file.lock()?;
                Ok(file)
            })
            .await
            .map_err(std::io::Error::other)
            .flatten();
            match locked {
                Ok(file) => Box::new(file) as StoreLock,
                Err(error) => {
                    warn!("refreshing MCP OAuth tokens without the refresh lock: {error}");
                    Box::new(())
                }
            }
        })
    }
}

/// One browser login.
#[derive(Debug, Clone, Default)]
pub struct LoginRequest {
    pub server_name: String,
    pub url: String,
    pub scopes: Vec<String>,
    /// Overrides the discovered resource indicator (RFC 8707).
    pub resource: Option<String>,
    /// A client registered beforehand; otherwise one is registered now.
    pub client_id: Option<String>,
    pub callback_port: Option<u16>,
    /// Redirect URI to advertise when a proxy forwards to the listener.
    pub callback_url: Option<String>,
    /// A client metadata document of one's own, needed when `callback_url`
    /// is not a loopback address the default document lists.
    pub client_metadata_url: Option<String>,
}

impl LoginRequest {
    /// The metadata document to identify with: the configured one, else the
    /// default unless the redirect goes somewhere the default does not list.
    fn client_metadata_url(&self) -> Option<&str> {
        match (&self.client_metadata_url, &self.callback_url) {
            (Some(url), _) => Some(url),
            (None, None) => Some(DEFAULT_CLIENT_METADATA_URL),
            (None, Some(_)) => None,
        }
    }
}

impl LoginRequest {
    /// The login for `server_name` as configured: its client from the shared
    /// `oauth` block, then scopes from `explicit`, the config, or discovery.
    pub async fn for_server(
        server_name: &str,
        server: &McpServerConfig,
        explicit: Option<Vec<String>>,
    ) -> Result<Self> {
        let McpServerTransportConfig::StreamableHttp { url, .. } = &server.transport else {
            anyhow::bail!("OAuth login is only supported for streamable HTTP servers.");
        };
        let discovered = if explicit.is_none() && server.scopes.is_none() {
            discover_supported_scopes(&server.transport).await
        } else {
            None
        };
        let scopes = resolve_oauth_scopes(explicit, server.scopes.clone(), discovered).scopes;
        let oauth = server.oauth.as_ref();
        Ok(Self {
            server_name: server_name.to_owned(),
            url: url.clone(),
            scopes,
            resource: server.oauth_resource.clone(),
            client_id: oauth
                .and_then(|oauth| oauth.get("clientId"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned),
            callback_port: oauth
                .and_then(|oauth| oauth.get("callbackPort"))
                .and_then(serde_json::Value::as_u64)
                .and_then(|port| u16::try_from(port).ok()),
            callback_url: None,
            client_metadata_url: None,
        })
    }
}

/// A login waiting for the user to approve it in a browser.
pub struct PendingLogin {
    server_name: String,
    url: String,
    client: OAuthClient,
    pkce: Pkce,
    state: String,
    redirect_uri: String,
    authorization_url: url::Url,
    listener: LoopbackListener,
}

impl std::fmt::Debug for PendingLogin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingLogin")
            .field("server_name", &self.server_name)
            .field("redirect_uri", &self.redirect_uri)
            .finish_non_exhaustive()
    }
}

/// Discover the server, pick a client and listen for the redirect.
pub async fn begin_login(request: LoginRequest) -> Result<PendingLogin> {
    let discovery = mcp_guest::oauth::discover(&request.url, None)
        .await
        .map_err(oauth_error)?;
    let mut listener = LoopbackListener::bind(request.callback_port.unwrap_or(0))
        .await
        .map_err(oauth_error)?;
    if let Some(callback_url) = &request.callback_url {
        let callback_url = url::Url::parse(callback_url)
            .with_context(|| format!("invalid mcp_oauth_callback_url `{callback_url}`"))?;
        listener = listener.redirect_to(&callback_url);
    }
    let redirect_uri = listener.redirect_uri().to_owned();

    // MCP authorization's order: a pre-registered client, a metadata
    // document when the server takes one, then dynamic registration.
    let metadata_url = request
        .client_metadata_url()
        .filter(|_| discovery.supports_client_metadata_documents());
    let mut client = match (&request.client_id, metadata_url) {
        (Some(client_id), _) => discovery.client(ClientCredentials::public(client_id.clone())),
        (None, Some(url)) => discovery.client(ClientCredentials::public(url.to_owned())),
        (None, None) => discovery
            .register(&ClientRegistration::new(CLIENT_NAME, &redirect_uri))
            .await
            .map_err(oauth_error)?,
    };
    if let Some(resource) = &request.resource {
        client.resource.clone_from(resource);
    }

    let pkce = Pkce::generate();
    let state = random_state();
    let authorization_url = client
        .authorization_url(&redirect_uri, &pkce, &state, &request.scopes)
        .map_err(oauth_error)?;
    Ok(PendingLogin {
        server_name: request.server_name,
        url: request.url,
        client,
        pkce,
        state,
        redirect_uri,
        authorization_url,
        listener,
    })
}

impl PendingLogin {
    pub fn server_name(&self) -> &str {
        &self.server_name
    }

    /// The page the user approves access on.
    pub fn authorization_url(&self) -> &url::Url {
        &self.authorization_url
    }

    /// Wait for the browser to come back to the loopback listener.
    pub async fn wait(&self) -> Result<Callback> {
        self.listener.accept(&self.state).await.map_err(oauth_error)
    }

    /// The redirect address the user copied from a browser that could not
    /// reach the listener, such as one on another machine.
    pub fn callback_from_redirect(&self, redirect: &str) -> Result<Callback> {
        Callback::from_redirect(redirect, &self.state).map_err(oauth_error)
    }

    /// Trade the callback for tokens and store them.
    pub async fn finish(&self, chaos_home: &Path, callback: &Callback) -> Result<()> {
        let tokens = self
            .client
            .exchange(callback, &self.redirect_uri, &self.pkce)
            .await
            .map_err(oauth_error)?;
        save(
            chaos_home,
            &self.server_name,
            &StoredCredentials {
                url: self.url.clone(),
                client: self.client.clone(),
                tokens,
            },
        )
    }
}

/// Run the authorization code flow and store the tokens. `open` is handed
/// the page the user approves access on.
pub async fn login(
    chaos_home: PathBuf,
    request: LoginRequest,
    open: impl FnOnce(&url::Url),
) -> Result<()> {
    let pending = begin_login(request).await?;
    open(pending.authorization_url());
    let callback = tokio::time::timeout(LOGIN_TIMEOUT, pending.wait())
        .await
        .context("timed out waiting for the browser to finish authorization")??;
    pending.finish(&chaos_home, &callback).await
}

/// Provider refusals stay recognisable to `should_retry_without_scopes`.
fn oauth_error(error: OAuthError) -> anyhow::Error {
    match error {
        OAuthError::Provider { error, description } => {
            OAuthProviderError::new(Some(error), description).into()
        }
        other => other.into(),
    }
}

#[cfg(test)]
mod tests;
