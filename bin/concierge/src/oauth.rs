//! OAuth for remote MCP servers: the browser login, the vault entry it
//! leaves behind, and the authorizer a connection refreshes it through.

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use anyhow::Result;
use chaos_snitch::tracing::warn;
use chaos_vault::LocalSecretsBackend;
use mcp_guest::oauth::ClientCredentials;
use mcp_guest::oauth::ClientRegistration;
use mcp_guest::oauth::LoopbackListener;
use mcp_guest::oauth::OAuthAuthorizer;
use mcp_guest::oauth::OAuthClient;
use mcp_guest::oauth::OAuthError;
use mcp_guest::oauth::OAuthTokens;
use mcp_guest::oauth::Pkce;
use mcp_guest::oauth::random_state;
use serde::Deserialize;
use serde::Serialize;

use crate::auth::OAuthProviderError;

const KEY_PREFIX: &str = "chaos-mcp-oauth/";
const CLIENT_NAME: &str = "Chaos";
const LOGIN_TIMEOUT: Duration = Duration::from_secs(300);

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
    vault(chaos_home).save_credential(&key(server_name), &serde_json::to_string(credentials)?)
}

/// Forget the credentials for `server_name`; `false` when there were none.
pub fn delete(chaos_home: &Path, server_name: &str) -> Result<bool> {
    vault(chaos_home).delete_credential(&key(server_name))
}

/// The authorizer for a connection to `url`, when `server_name` is logged
/// in. Refreshed tokens are written back to the vault.
pub fn authorizer(
    chaos_home: &Path,
    server_name: &str,
    url: &str,
) -> Result<Option<Arc<OAuthAuthorizer>>> {
    let Some(StoredCredentials {
        url,
        client,
        tokens,
    }) = load(chaos_home, server_name, url)?
    else {
        return Ok(None);
    };
    let home = chaos_home.to_path_buf();
    let name = server_name.to_owned();
    let stored_client = client.clone();
    let authorizer = OAuthAuthorizer::new(client, tokens).on_refresh(move |tokens| {
        let credentials = StoredCredentials {
            url: url.clone(),
            client: stored_client.clone(),
            tokens: tokens.clone(),
        };
        if let Err(error) = save(&home, &name, &credentials) {
            warn!("failed to store refreshed OAuth tokens for MCP server `{name}`: {error:#}");
        }
    });
    Ok(Some(Arc::new(authorizer)))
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
}

/// Run the authorization code flow and store the tokens. `open` is handed
/// the page the user approves access on.
pub async fn login(
    chaos_home: PathBuf,
    request: LoginRequest,
    open: impl FnOnce(&url::Url),
) -> Result<()> {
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

    let mut client = match &request.client_id {
        Some(client_id) => discovery.client(ClientCredentials::public(client_id.clone())),
        None => discovery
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
    open(&authorization_url);

    let callback = tokio::time::timeout(LOGIN_TIMEOUT, listener.accept(&state))
        .await
        .context("timed out waiting for the browser to finish authorization")?
        .map_err(oauth_error)?;
    let tokens = client
        .exchange(&callback, &redirect_uri, &pkce)
        .await
        .map_err(oauth_error)?;

    save(
        &chaos_home,
        &request.server_name,
        &StoredCredentials {
            url: request.url,
            client,
            tokens,
        },
    )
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
