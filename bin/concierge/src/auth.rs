use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use anyhow::Result;
use anyhow::anyhow;
use chaos_ipc::protocol::McpAuthStatus;
use chaos_snitch::tracing::warn;
use chaos_sysctl::types::McpServerConfig;
use chaos_sysctl::types::McpServerTransportConfig;
use futures::future::join_all;

/// How long to wait for a server's OAuth metadata before calling it unknown.
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(5);

/// Error returned by an OAuth provider (e.g. invalid_scope).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthProviderError {
    error: Option<String>,
    error_description: Option<String>,
}

impl OAuthProviderError {
    pub fn new(error: Option<String>, error_description: Option<String>) -> Self {
        Self {
            error,
            error_description,
        }
    }
}

impl std::fmt::Display for OAuthProviderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (self.error.as_deref(), self.error_description.as_deref()) {
            (Some(error), Some(error_description)) => {
                write!(f, "OAuth provider returned `{error}`: {error_description}")
            }
            (Some(error), None) => write!(f, "OAuth provider returned `{error}`"),
            (None, Some(error_description)) => write!(f, "OAuth error: {error_description}"),
            (None, None) => write!(f, "OAuth provider returned an error"),
        }
    }
}

impl std::error::Error for OAuthProviderError {}

#[derive(Debug, Clone)]
pub struct McpOAuthLoginConfig {
    pub url: String,
    pub http_headers: Option<HashMap<String, String>>,
    pub env_http_headers: Option<HashMap<String, String>>,
    pub discovered_scopes: Option<Vec<String>>,
}

#[derive(Debug)]
pub enum McpOAuthLoginSupport {
    Supported(McpOAuthLoginConfig),
    Unsupported,
    Unknown(anyhow::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpOAuthScopesSource {
    Explicit,
    Configured,
    Discovered,
    Empty,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedMcpOAuthScopes {
    pub scopes: Vec<String>,
    pub source: McpOAuthScopesSource,
}

pub async fn oauth_login_support(transport: &McpServerTransportConfig) -> McpOAuthLoginSupport {
    let McpServerTransportConfig::StreamableHttp {
        url,
        bearer_token,
        bearer_token_env_var,
        http_headers,
        env_http_headers,
    } = transport
    else {
        return McpOAuthLoginSupport::Unsupported;
    };

    if bearer_token.is_some() || bearer_token_env_var.is_some() {
        return McpOAuthLoginSupport::Unsupported;
    }

    match tokio::time::timeout(DISCOVERY_TIMEOUT, mcp_guest::oauth::discover(url, None)).await {
        Ok(Ok(discovery)) if discovery.advertised() => {
            McpOAuthLoginSupport::Supported(McpOAuthLoginConfig {
                url: url.clone(),
                http_headers: http_headers.clone(),
                env_http_headers: env_http_headers.clone(),
                discovered_scopes: Some(discovery.scopes()),
            })
        }
        Ok(Ok(_)) => McpOAuthLoginSupport::Unsupported,
        Ok(Err(error)) => McpOAuthLoginSupport::Unknown(error.into()),
        Err(_) => McpOAuthLoginSupport::Unknown(anyhow!(
            "no OAuth metadata from {url} within {}s",
            DISCOVERY_TIMEOUT.as_secs()
        )),
    }
}

pub async fn discover_supported_scopes(
    transport: &McpServerTransportConfig,
) -> Option<Vec<String>> {
    match oauth_login_support(transport).await {
        McpOAuthLoginSupport::Supported(config) => config.discovered_scopes,
        McpOAuthLoginSupport::Unsupported | McpOAuthLoginSupport::Unknown(_) => None,
    }
}

pub fn resolve_oauth_scopes(
    explicit_scopes: Option<Vec<String>>,
    configured_scopes: Option<Vec<String>>,
    discovered_scopes: Option<Vec<String>>,
) -> ResolvedMcpOAuthScopes {
    if let Some(scopes) = explicit_scopes {
        return ResolvedMcpOAuthScopes {
            scopes,
            source: McpOAuthScopesSource::Explicit,
        };
    }

    if let Some(scopes) = configured_scopes {
        return ResolvedMcpOAuthScopes {
            scopes,
            source: McpOAuthScopesSource::Configured,
        };
    }

    if let Some(scopes) = discovered_scopes
        && !scopes.is_empty()
    {
        return ResolvedMcpOAuthScopes {
            scopes,
            source: McpOAuthScopesSource::Discovered,
        };
    }

    ResolvedMcpOAuthScopes {
        scopes: Vec::new(),
        source: McpOAuthScopesSource::Empty,
    }
}

pub fn should_retry_without_scopes(scopes: &ResolvedMcpOAuthScopes, error: &anyhow::Error) -> bool {
    scopes.source == McpOAuthScopesSource::Discovered
        && error.downcast_ref::<OAuthProviderError>().is_some()
}

#[derive(Debug, Clone)]
pub struct McpAuthStatusEntry {
    pub config: McpServerConfig,
    pub auth_status: McpAuthStatus,
}

/// Auth status from local state alone: credentials in config or the vault.
/// A server that might want a login reads as `Unsupported` until it says so.
pub async fn compute_auth_statuses<'a, I>(
    servers: I,
    chaos_home: &Path,
) -> HashMap<String, McpAuthStatusEntry>
where
    I: IntoIterator<Item = (&'a String, &'a McpServerConfig)>,
{
    auth_statuses(servers, chaos_home, false).await
}

/// Like [`compute_auth_statuses`], but asks each HTTP server without
/// credentials whether it takes OAuth, so listings can say "not logged in".
pub async fn discover_auth_statuses<'a, I>(
    servers: I,
    chaos_home: &Path,
) -> HashMap<String, McpAuthStatusEntry>
where
    I: IntoIterator<Item = (&'a String, &'a McpServerConfig)>,
{
    auth_statuses(servers, chaos_home, true).await
}

async fn auth_statuses<'a, I>(
    servers: I,
    chaos_home: &Path,
    discover: bool,
) -> HashMap<String, McpAuthStatusEntry>
where
    I: IntoIterator<Item = (&'a String, &'a McpServerConfig)>,
{
    let futures = servers.into_iter().map(|(name, config)| {
        let name = name.clone();
        let config = config.clone();
        async move {
            let auth_status = match auth_status(&name, &config, chaos_home, discover).await {
                Ok(status) => status,
                Err(error) => {
                    warn!("failed to determine auth status for MCP server `{name}`: {error:?}");
                    McpAuthStatus::Unsupported
                }
            };
            let entry = McpAuthStatusEntry {
                config,
                auth_status,
            };
            (name, entry)
        }
    });

    join_all(futures).await.into_iter().collect()
}

async fn auth_status(
    server_name: &str,
    config: &McpServerConfig,
    chaos_home: &Path,
    discover: bool,
) -> Result<McpAuthStatus> {
    let McpServerTransportConfig::StreamableHttp {
        url,
        bearer_token,
        bearer_token_env_var,
        ..
    } = &config.transport
    else {
        return Ok(McpAuthStatus::Unsupported);
    };
    if bearer_token.is_some() || bearer_token_env_var.is_some() {
        return Ok(McpAuthStatus::BearerToken);
    }
    if crate::oauth::load(chaos_home, server_name, url)?.is_some() {
        return Ok(McpAuthStatus::OAuth);
    }
    if !discover {
        return Ok(McpAuthStatus::Unsupported);
    }
    Ok(match oauth_login_support(&config.transport).await {
        McpOAuthLoginSupport::Supported(_) => McpAuthStatus::NotLoggedIn,
        McpOAuthLoginSupport::Unsupported | McpOAuthLoginSupport::Unknown(_) => {
            McpAuthStatus::Unsupported
        }
    })
}

#[cfg(test)]
mod tests;
