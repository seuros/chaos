//! Token storage, rotation, and validation logic.
//!
//! This module owns the `AuthManager` type and the low-level helpers for
//! persisting and refreshing managed provider OAuth tokens.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::RwLock;

use crate::auth::AuthCredentialsStoreMode;
use crate::auth::ChaosAuth;
use crate::auth::ChatgptAuth;
use crate::auth::DEFAULT_AUTH_PROVIDER_ID;
use crate::auth::ExternalAuthRefreshContext;
use crate::auth::ExternalAuthRefreshReason;
use crate::auth::ExternalAuthRefresher;
use crate::auth::RefreshTokenError;
use crate::auth::load_auth;
use crate::auth::load_auth_for_provider;
use crate::auth::save_auth;
use crate::auth::storage::AuthDotJson;
use crate::auth::storage::AuthStorageBackend;
use crate::error::RefreshTokenFailedError;
use crate::error::RefreshTokenFailedReason;
use crate::token_data::TokenData;
use crate::token_data::parse_chatgpt_jwt_claims;
use crate::util::try_parse_error_message;
use base64::Engine;
use chaos_client::ChaosHttpClient;
use jiff::Timestamp;
use rama::http::StatusCode;
use serde::Deserialize;
use serde::Serialize;

use super::permissions::logout_all_stores;

const REFRESH_TOKEN_EXPIRED_MESSAGE: &str = "Your access token could not be refreshed because your refresh token has expired. Please log out and sign in again.";
const REFRESH_TOKEN_REUSED_MESSAGE: &str = "Your access token could not be refreshed because your refresh token was already used. Please log out and sign in again.";
const REFRESH_TOKEN_INVALIDATED_MESSAGE: &str = "Your access token could not be refreshed because your refresh token was revoked. Please log out and sign in again.";
const REFRESH_TOKEN_UNKNOWN_MESSAGE: &str =
    "Your access token could not be refreshed. Please log out and sign in again.";
const REFRESH_TOKEN_ACCOUNT_MISMATCH_MESSAGE: &str = "Your access token could not be refreshed because you have since logged out or signed in to another account. Please sign in again.";
const REFRESH_TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
const XAI_REFRESH_TOKEN_URL: &str = "https://auth.x.ai/oauth2/token";
const XAI_CLIENT_ID: &str = "b1a00492-073a-47ea-816f-4c329264a828";
const XAI_REFRESH_SKEW_SECONDS: i64 = 60;
const XAI_OPAQUE_TOKEN_REFRESH_INTERVAL_MINUTES: i64 = 5;
pub(super) use super::REFRESH_TOKEN_URL_OVERRIDE_ENV_VAR;
pub(super) use super::XAI_REFRESH_TOKEN_URL_OVERRIDE_ENV_VAR;

// Shared constant for token refresh (client id used for oauth token refresh flow)
pub const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";

fn jwt_expiration(token: &str) -> Option<Timestamp> {
    let payload = token.split('.').nth(1)?;
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .ok()?;
    let claims = serde_json::from_slice::<serde_json::Value>(&payload).ok()?;
    let expires_at = claims.get("exp")?.as_i64()?;
    Timestamp::from_second(expires_at).ok()
}

#[derive(Serialize)]
pub(super) struct RefreshRequest {
    pub(super) client_id: &'static str,
    pub(super) grant_type: &'static str,
    pub(super) refresh_token: String,
}

#[derive(Deserialize, Clone)]
pub(super) struct RefreshResponse {
    pub(super) id_token: Option<String>,
    pub(super) access_token: Option<String>,
    pub(super) refresh_token: Option<String>,
}

#[derive(Serialize)]
struct XaiRefreshRequest {
    client_id: &'static str,
    grant_type: &'static str,
    refresh_token: String,
}

pub(super) fn refresh_token_endpoint() -> String {
    std::env::var(REFRESH_TOKEN_URL_OVERRIDE_ENV_VAR)
        .unwrap_or_else(|_| REFRESH_TOKEN_URL.to_string())
}

/// Persist refreshed tokens into auth storage and update last_refresh.
pub(crate) fn persist_tokens(
    storage: &Arc<dyn AuthStorageBackend>,
    provider_id: &str,
    id_token: Option<String>,
    access_token: Option<String>,
    refresh_token: Option<String>,
) -> std::io::Result<AuthDotJson> {
    let mut auth_dot_json = storage
        .load()?
        .ok_or(std::io::Error::other("Token data is not available."))?;

    let mut record = auth_dot_json
        .provider_record(provider_id)
        .ok_or(std::io::Error::other("Token data is not available."))?;
    let tokens = record.tokens.get_or_insert_with(TokenData::default);
    if let Some(id_token) = id_token {
        tokens.id_token = parse_chatgpt_jwt_claims(&id_token).map_err(std::io::Error::other)?;
    }
    if let Some(access_token) = access_token {
        tokens.access_token = access_token;
    }
    if let Some(refresh_token) = refresh_token {
        tokens.refresh_token = refresh_token;
    }
    record.last_refresh = Some(Timestamp::now());
    auth_dot_json.set_provider_record(provider_id, record);
    storage.save(&auth_dot_json)?;
    Ok(auth_dot_json)
}

/// Requests refreshed ChatGPT OAuth tokens from the auth service using a refresh token.
pub(super) async fn request_chatgpt_token_refresh(
    refresh_token: String,
    client: &ChaosHttpClient,
) -> Result<RefreshResponse, RefreshTokenError> {
    let refresh_request = RefreshRequest {
        client_id: CLIENT_ID,
        grant_type: "refresh_token",
        refresh_token,
    };

    let endpoint = refresh_token_endpoint();

    let response = client
        .post(endpoint.as_str())
        .header("Content-Type", "application/json")
        .json(&refresh_request)
        .send()
        .await
        .map_err(|err| RefreshTokenError::Transient(std::io::Error::other(err)))?;

    let status = response.status();
    if status.is_success() {
        let refresh_response = response
            .json::<RefreshResponse>()
            .await
            .map_err(|err| RefreshTokenError::Transient(std::io::Error::other(err)))?;
        Ok(refresh_response)
    } else {
        let body = response.text().await.unwrap_or_default();
        tracing::error!("Failed to refresh token: {status}: {body}");
        if status == StatusCode::UNAUTHORIZED {
            let failed = classify_refresh_token_failure(&body);
            Err(RefreshTokenError::Permanent(failed))
        } else {
            let message = try_parse_error_message(&body);
            Err(RefreshTokenError::Transient(std::io::Error::other(
                format!("Failed to refresh token: {status}: {message}"),
            )))
        }
    }
}

async fn request_xai_token_refresh(
    refresh_token: String,
    client: &ChaosHttpClient,
) -> Result<RefreshResponse, RefreshTokenError> {
    let request = XaiRefreshRequest {
        client_id: XAI_CLIENT_ID,
        grant_type: "refresh_token",
        refresh_token,
    };
    let body = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs([
            ("client_id", request.client_id),
            ("grant_type", request.grant_type),
            ("refresh_token", request.refresh_token.as_str()),
        ])
        .finish();
    let endpoint = std::env::var(XAI_REFRESH_TOKEN_URL_OVERRIDE_ENV_VAR)
        .unwrap_or_else(|_| XAI_REFRESH_TOKEN_URL.to_string());
    let response = client
        .post(&endpoint)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("Accept", "application/json")
        .body(body)
        .send()
        .await
        .map_err(|err| RefreshTokenError::Transient(std::io::Error::other(err)))?;
    let status = response.status();
    if status.is_success() {
        return response
            .json::<RefreshResponse>()
            .await
            .map_err(|err| RefreshTokenError::Transient(std::io::Error::other(err)));
    }

    let body = response.text().await.unwrap_or_default();
    let oauth_error = serde_json::from_str::<serde_json::Value>(&body).unwrap_or_default();
    let error_code = oauth_error["error"].as_str();
    let message = oauth_error["error_description"]
        .as_str()
        .map_or_else(|| try_parse_error_message(&body), str::to_owned);
    if matches!(error_code, Some("invalid_grant" | "invalid_client"))
        || matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN)
    {
        let reason = if error_code == Some("invalid_grant") {
            RefreshTokenFailedReason::Revoked
        } else {
            RefreshTokenFailedReason::Other
        };
        return Err(RefreshTokenError::Permanent(RefreshTokenFailedError::new(
            reason,
            format!("Your xAI connection could not be refreshed: {message}. Please sign in again."),
        )));
    }
    Err(RefreshTokenError::Transient(std::io::Error::other(
        format!("Failed to refresh xAI token: {status}: {message}"),
    )))
}

pub(super) fn classify_refresh_token_failure(body: &str) -> RefreshTokenFailedError {
    let code = extract_refresh_token_error_code(body);

    let normalized_code = code.as_deref().map(str::to_ascii_lowercase);
    let reason = match normalized_code.as_deref() {
        Some("refresh_token_expired") => RefreshTokenFailedReason::Expired,
        Some("refresh_token_reused") => RefreshTokenFailedReason::Exhausted,
        Some("refresh_token_invalidated") => RefreshTokenFailedReason::Revoked,
        _ => RefreshTokenFailedReason::Other,
    };

    if reason == RefreshTokenFailedReason::Other {
        tracing::warn!(
            backend_code = normalized_code.as_deref(),
            backend_body = body,
            "Encountered unknown 401 response while refreshing token"
        );
    }

    let message = match reason {
        RefreshTokenFailedReason::Expired => REFRESH_TOKEN_EXPIRED_MESSAGE.to_string(),
        RefreshTokenFailedReason::Exhausted => REFRESH_TOKEN_REUSED_MESSAGE.to_string(),
        RefreshTokenFailedReason::Revoked => REFRESH_TOKEN_INVALIDATED_MESSAGE.to_string(),
        RefreshTokenFailedReason::Other => REFRESH_TOKEN_UNKNOWN_MESSAGE.to_string(),
    };

    RefreshTokenFailedError::new(reason, message)
}

fn extract_refresh_token_error_code(body: &str) -> Option<String> {
    if body.trim().is_empty() {
        return None;
    }

    let serde_json::Value::Object(map) = serde_json::from_str::<serde_json::Value>(body).ok()?
    else {
        return None;
    };

    if let Some(error_value) = map.get("error") {
        match error_value {
            serde_json::Value::Object(obj) => {
                if let Some(code) = obj.get("code").and_then(serde_json::Value::as_str) {
                    return Some(code.to_string());
                }
            }
            serde_json::Value::String(code) => {
                return Some(code.to_string());
            }
            _ => {}
        }
    }

    map.get("code")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
}

/// Internal cached auth state.
#[derive(Clone)]
pub(super) struct CachedAuth {
    pub(super) auth: Option<ChaosAuth>,
    /// Callback used to refresh external auth by asking the parent app for new tokens.
    pub(super) external_refresher: Option<Arc<dyn ExternalAuthRefresher>>,
}

impl std::fmt::Debug for CachedAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CachedAuth")
            .field(
                "auth_mode",
                &self.auth.as_ref().map(ChaosAuth::api_auth_mode),
            )
            .field(
                "external_refresher",
                &self.external_refresher.as_ref().map(|_| "present"),
            )
            .finish()
    }
}

pub(super) enum ReloadOutcome {
    /// Reload was performed and the cached auth changed
    ReloadedChanged,
    /// Reload was performed and the cached auth remained the same
    ReloadedNoChange,
    /// Reload was skipped (missing or mismatched account id)
    Skipped,
}

/// Central manager providing a single source of truth for auth.json derived
/// authentication data. It loads once (or on preference change) and then
/// hands out cloned `ChaosAuth` values so the rest of the program has a
/// consistent snapshot.
///
/// External modifications to `auth.json` will NOT be observed until
/// `reload()` is called explicitly. This matches the design goal of avoiding
/// different parts of the program seeing inconsistent auth data mid-run.
#[derive(Debug)]
pub struct AuthManager {
    pub(super) chaos_home: PathBuf,
    pub(super) provider_id: String,
    pub(super) inner: RwLock<CachedAuth>,
    pub(super) enable_codex_api_key_env: bool,
    pub(super) auth_credentials_store_mode: AuthCredentialsStoreMode,
    pub(super) forced_chatgpt_workspace_id: RwLock<Option<String>>,
    /// Single-flights `refresh_token_from_authority`.
    pub(super) refresh_lock: Arc<tokio::sync::Mutex<()>>,
    rejected_refreshes: Arc<RejectedRefreshes>,
    pinned_sources: Option<Arc<PinnedSources>>,
}

#[derive(Default)]
struct RejectedRefreshes(RwLock<HashMap<String, RefreshTokenFailedError>>);

impl RejectedRefreshes {
    fn get(&self, refresh_token: &str) -> Option<RefreshTokenFailedError> {
        self.0.read().ok()?.get(refresh_token).cloned()
    }

    fn record(&self, refresh_token: String, error: &RefreshTokenError) {
        if let RefreshTokenError::Permanent(failed) = error
            && failed.reason != RefreshTokenFailedReason::Other
            && let Ok(mut rejected) = self.0.write()
        {
            rejected.insert(refresh_token, failed.clone());
        }
    }
}

impl std::fmt::Debug for RejectedRefreshes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RejectedRefreshes").finish_non_exhaustive()
    }
}

struct PinnedSources(BTreeMap<String, Option<ChaosAuth>>);

impl std::fmt::Debug for PinnedSources {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PinnedSources")
            .field("providers", &self.0.len())
            .finish()
    }
}

impl AuthManager {
    /// Configured provider id this manager is scoped to.
    pub fn provider_id(&self) -> &str {
        &self.provider_id
    }

    /// Create a new manager loading the initial auth using the provided
    /// preferred auth method. Errors loading auth are swallowed; `auth()` will
    /// simply return `None` in that case so callers can treat it as an
    /// unauthenticated state.
    pub fn new(
        chaos_home: PathBuf,
        enable_codex_api_key_env: bool,
        auth_credentials_store_mode: AuthCredentialsStoreMode,
    ) -> Self {
        let managed_auth = load_auth(
            &chaos_home,
            enable_codex_api_key_env,
            auth_credentials_store_mode,
        )
        .ok()
        .flatten();
        Self {
            chaos_home,
            provider_id: DEFAULT_AUTH_PROVIDER_ID.to_string(),
            inner: RwLock::new(CachedAuth {
                auth: managed_auth,
                external_refresher: None,
            }),
            enable_codex_api_key_env,
            auth_credentials_store_mode,
            forced_chatgpt_workspace_id: RwLock::new(None),
            refresh_lock: Arc::new(tokio::sync::Mutex::new(())),
            rejected_refreshes: Arc::default(),
            pinned_sources: None,
        }
    }

    /// Create an AuthManager with a specific ChaosAuth, for testing only.
    pub(crate) fn from_auth_for_testing(auth: ChaosAuth) -> Arc<Self> {
        let provider_id = auth.provider_id().to_string();
        let cached = CachedAuth {
            auth: Some(auth),
            external_refresher: None,
        };

        Arc::new(Self {
            chaos_home: PathBuf::from("non-existent"),
            provider_id,
            inner: RwLock::new(cached),
            enable_codex_api_key_env: false,
            auth_credentials_store_mode: AuthCredentialsStoreMode::File,
            forced_chatgpt_workspace_id: RwLock::new(None),
            refresh_lock: Arc::new(tokio::sync::Mutex::new(())),
            rejected_refreshes: Arc::default(),
            pinned_sources: None,
        })
    }

    /// Create an AuthManager with a specific ChaosAuth and chaos home, for testing only.
    pub(crate) fn from_auth_for_testing_with_home(
        auth: ChaosAuth,
        chaos_home: PathBuf,
    ) -> Arc<Self> {
        let provider_id = auth.provider_id().to_string();
        let cached = CachedAuth {
            auth: Some(auth),
            external_refresher: None,
        };
        Arc::new(Self {
            chaos_home,
            provider_id,
            inner: RwLock::new(cached),
            enable_codex_api_key_env: false,
            auth_credentials_store_mode: AuthCredentialsStoreMode::File,
            forced_chatgpt_workspace_id: RwLock::new(None),
            refresh_lock: Arc::new(tokio::sync::Mutex::new(())),
            rejected_refreshes: Arc::default(),
            pinned_sources: None,
        })
    }

    /// Current cached auth (clone) without attempting a refresh.
    pub fn auth_cached(&self) -> Option<ChaosAuth> {
        self.inner.read().ok().and_then(|c| c.auth.clone())
    }

    /// Current cached auth (clone). May be `None` if not logged in or load failed.
    /// Refreshes cached managed OAuth tokens if they are stale before returning.
    pub async fn auth(&self) -> Option<ChaosAuth> {
        let auth = self.auth_cached()?;
        if let Err(err) = self.refresh_if_stale(&auth).await {
            tracing::error!("Failed to refresh token: {}", err);
            return Some(auth);
        }
        self.auth_cached()
    }

    pub fn refresh_failure(&self, provider_id: &str) -> Option<RefreshTokenFailedError> {
        match self.auth_for_provider(provider_id)? {
            ChaosAuth::Chatgpt(auth) | ChaosAuth::Xai(auth) => self
                .rejected_refreshes
                .get(&auth.current_token_data()?.refresh_token),
            ChaosAuth::ApiKey(_) | ChaosAuth::ChatgptAuthTokens(_) => None,
        }
    }

    /// Force a reload of the auth information from auth.json. Returns
    /// whether the auth value changed.
    pub fn reload(&self) -> bool {
        tracing::info!("Reloading auth");
        let new_auth = self.load_auth_from_storage();
        self.set_cached_auth(new_auth)
    }

    pub(super) fn reload_if_account_id_matches(
        &self,
        expected_account_id: Option<&str>,
    ) -> ReloadOutcome {
        let expected_account_id = match expected_account_id {
            Some(account_id) => account_id,
            None => {
                tracing::info!("Skipping auth reload because no account id is available.");
                return ReloadOutcome::Skipped;
            }
        };

        let new_auth = self.load_auth_from_storage();
        let new_account_id = new_auth.as_ref().and_then(ChaosAuth::get_account_id);

        if !self.pinned_identity_matches(new_auth.as_ref()) {
            return ReloadOutcome::Skipped;
        }
        if new_account_id.as_deref() != Some(expected_account_id) {
            let found_account_id = new_account_id.as_deref().unwrap_or("unknown");
            tracing::info!(
                "Skipping auth reload due to account id mismatch (expected: {expected_account_id}, found: {found_account_id})"
            );
            return ReloadOutcome::Skipped;
        }

        tracing::info!("Reloading auth for account {expected_account_id}");
        let cached_before_reload = self.auth_cached();
        let auth_changed =
            !Self::auths_equal_for_refresh(cached_before_reload.as_ref(), new_auth.as_ref());
        self.set_cached_auth(new_auth);
        if auth_changed {
            ReloadOutcome::ReloadedChanged
        } else {
            ReloadOutcome::ReloadedNoChange
        }
    }

    fn auths_equal_for_refresh(a: Option<&ChaosAuth>, b: Option<&ChaosAuth>) -> bool {
        use chaos_ipc::api::AuthMode as ApiAuthMode;
        match (a, b) {
            (None, None) => true,
            (Some(a), Some(b)) => match (a.api_auth_mode(), b.api_auth_mode()) {
                (ApiAuthMode::ApiKey, ApiAuthMode::ApiKey) => a.api_key() == b.api_key(),
                (ApiAuthMode::Chatgpt, ApiAuthMode::Chatgpt)
                | (ApiAuthMode::Xai, ApiAuthMode::Xai)
                | (ApiAuthMode::ChatgptAuthTokens, ApiAuthMode::ChatgptAuthTokens) => {
                    a.get_current_auth_json() == b.get_current_auth_json()
                }
                _ => false,
            },
            _ => false,
        }
    }

    fn auths_equal(a: Option<&ChaosAuth>, b: Option<&ChaosAuth>) -> bool {
        match (a, b) {
            (None, None) => true,
            (Some(a), Some(b)) => a == b,
            _ => false,
        }
    }

    fn load_auth_from_storage(&self) -> Option<ChaosAuth> {
        if self.provider_id == DEFAULT_AUTH_PROVIDER_ID {
            load_auth(
                &self.chaos_home,
                self.enable_codex_api_key_env,
                self.auth_credentials_store_mode,
            )
            .ok()
            .flatten()
        } else {
            load_auth_for_provider(
                &self.chaos_home,
                &self.provider_id,
                /*enable_codex_api_key_env*/ false,
                self.auth_credentials_store_mode,
            )
            .ok()
            .flatten()
        }
    }

    pub fn auth_for_provider(&self, provider_id: &str) -> Option<ChaosAuth> {
        if provider_id == self.provider_id {
            return self.auth_cached();
        }
        if let Some(sources) = &self.pinned_sources {
            return sources.0.get(provider_id).cloned().flatten();
        }

        load_auth_for_provider(
            &self.chaos_home,
            provider_id,
            /*enable_codex_api_key_env*/ false,
            self.auth_credentials_store_mode,
        )
        .ok()
        .flatten()
    }

    /// Resolve an opaque credential identity for a provider without exposing
    /// any stored credential material.
    pub fn credential_subject_fingerprint_for_provider(
        &self,
        provider_id: &str,
        domain: &str,
    ) -> Option<crate::auth::CredentialSubjectFingerprint> {
        self.auth_for_provider(provider_id)
            .and_then(|auth| auth.credential_subject_fingerprint(domain))
    }

    /// Resolve provider-scoped auth and refresh managed OAuth credentials when stale.
    pub async fn fresh_auth_for_provider(self: &Arc<Self>, provider_id: &str) -> Option<ChaosAuth> {
        if provider_id == self.provider_id {
            return self.auth().await;
        }
        self.for_provider(provider_id).auth().await
    }

    /// Create a provider-scoped manager sharing this manager's credential store settings.
    pub fn for_provider(self: &Arc<Self>, provider_id: &str) -> Arc<Self> {
        if provider_id == self.provider_id {
            return Arc::clone(self);
        }
        let managed_auth = self.auth_for_provider(provider_id);
        Arc::new(Self {
            chaos_home: self.chaos_home.clone(),
            provider_id: provider_id.to_string(),
            inner: RwLock::new(CachedAuth {
                auth: managed_auth,
                external_refresher: None,
            }),
            enable_codex_api_key_env: false,
            auth_credentials_store_mode: self.auth_credentials_store_mode,
            forced_chatgpt_workspace_id: RwLock::new(None),
            refresh_lock: Arc::clone(&self.refresh_lock),
            rejected_refreshes: Arc::clone(&self.rejected_refreshes),
            pinned_sources: self.pinned_sources.clone(),
        })
    }

    /// Independent cached identity for a retained executor. Changes to the
    /// caller's selected account cannot replace this cache; OAuth refresh still
    /// uses the existing guarded same-account recovery path.
    pub fn pinned_for_providers(
        self: &Arc<Self>,
        provider_id: &str,
        provider_ids: &[String],
    ) -> Arc<Self> {
        let scoped = self.for_provider(provider_id);
        let mut ids: std::collections::BTreeSet<_> = provider_ids.iter().cloned().collect();
        ids.insert(provider_id.to_owned());
        let sources = Arc::new(PinnedSources(
            ids.into_iter()
                .map(|id| {
                    let auth = self.auth_for_provider(&id);
                    (id, auth)
                })
                .collect(),
        ));
        let external_refresher = scoped
            .inner
            .read()
            .ok()
            .and_then(|cached| cached.external_refresher.clone());
        Arc::new(Self {
            chaos_home: scoped.chaos_home.clone(),
            provider_id: scoped.provider_id.clone(),
            inner: RwLock::new(CachedAuth {
                auth: sources.0.get(provider_id).cloned().flatten(),
                external_refresher,
            }),
            enable_codex_api_key_env: scoped.enable_codex_api_key_env,
            auth_credentials_store_mode: scoped.auth_credentials_store_mode,
            forced_chatgpt_workspace_id: RwLock::new(scoped.forced_chatgpt_workspace_id()),
            refresh_lock: Arc::clone(&scoped.refresh_lock),
            rejected_refreshes: Arc::clone(&scoped.rejected_refreshes),
            pinned_sources: Some(sources),
        })
    }

    fn pinned_identity_matches(&self, candidate: Option<&ChaosAuth>) -> bool {
        let Some(sources) = &self.pinned_sources else {
            return true;
        };
        let original = sources.0.get(&self.provider_id).and_then(Option::as_ref);
        match (original, candidate) {
            (None, None) => true,
            (Some(original), Some(candidate)) => {
                original.api_auth_mode() == candidate.api_auth_mode()
                    && original.api_key() == candidate.api_key()
                    && original.credential_subject_fingerprint("pinned-auth/v1")
                        == candidate.credential_subject_fingerprint("pinned-auth/v1")
                    && original.get_account_id() == candidate.get_account_id()
                    && original.get_chatgpt_user_id() == candidate.get_chatgpt_user_id()
            }
            _ => false,
        }
    }

    fn set_cached_auth(&self, new_auth: Option<ChaosAuth>) -> bool {
        if !self.pinned_identity_matches(new_auth.as_ref()) {
            tracing::warn!("Rejected credential identity change for pinned executor");
            return false;
        }
        if let Ok(mut guard) = self.inner.write() {
            let previous = guard.auth.as_ref();
            let changed = !AuthManager::auths_equal(previous, new_auth.as_ref());
            tracing::info!("Reloaded auth, changed: {changed}");
            guard.auth = new_auth;
            changed
        } else {
            false
        }
    }

    pub fn set_external_auth_refresher(&self, refresher: Arc<dyn ExternalAuthRefresher>) {
        if let Ok(mut guard) = self.inner.write() {
            guard.external_refresher = Some(refresher);
        }
    }

    pub fn clear_external_auth_refresher(&self) {
        if let Ok(mut guard) = self.inner.write() {
            guard.external_refresher = None;
        }
    }

    pub fn set_forced_chatgpt_workspace_id(&self, workspace_id: Option<String>) {
        if let Ok(mut guard) = self.forced_chatgpt_workspace_id.write() {
            *guard = workspace_id;
        }
    }

    pub fn forced_chatgpt_workspace_id(&self) -> Option<String> {
        self.forced_chatgpt_workspace_id
            .read()
            .ok()
            .and_then(|guard| guard.clone())
    }

    pub fn has_external_auth_refresher(&self) -> bool {
        self.inner
            .read()
            .ok()
            .map(|guard| guard.external_refresher.is_some())
            .unwrap_or(false)
    }

    pub fn is_external_auth_active(&self) -> bool {
        self.auth_cached()
            .as_ref()
            .is_some_and(ChaosAuth::is_external_chatgpt_tokens)
    }

    /// Convenience constructor returning an `Arc` wrapper.
    pub fn shared(
        chaos_home: PathBuf,
        enable_codex_api_key_env: bool,
        auth_credentials_store_mode: AuthCredentialsStoreMode,
    ) -> Arc<Self> {
        Arc::new(Self::new(
            chaos_home,
            enable_codex_api_key_env,
            auth_credentials_store_mode,
        ))
    }

    pub fn unauthorized_recovery(self: &Arc<Self>) -> super::policies::UnauthorizedRecovery {
        super::policies::UnauthorizedRecovery::new(Arc::clone(self))
    }

    /// Attempt to refresh the token by first performing a guarded reload.
    pub async fn refresh_token(&self) -> Result<(), RefreshTokenError> {
        let auth_before_reload = self.auth_cached();
        let expected_account_id = auth_before_reload
            .as_ref()
            .and_then(ChaosAuth::get_account_id);

        match self.reload_if_account_id_matches(expected_account_id.as_deref()) {
            ReloadOutcome::ReloadedChanged => {
                tracing::info!("Skipping token refresh because auth changed after guarded reload.");
                Ok(())
            }
            ReloadOutcome::ReloadedNoChange => self.refresh_token_from_authority().await,
            ReloadOutcome::Skipped => {
                Err(RefreshTokenError::Permanent(RefreshTokenFailedError::new(
                    RefreshTokenFailedReason::Other,
                    REFRESH_TOKEN_ACCOUNT_MISMATCH_MESSAGE.to_string(),
                )))
            }
        }
    }

    /// Attempt to refresh the current auth token from the authority that issued
    /// the token. Serialized via `refresh_lock`.
    pub async fn refresh_token_from_authority(&self) -> Result<(), RefreshTokenError> {
        let auth = match self.auth_cached() {
            Some(auth) => auth,
            None => return Ok(()),
        };
        if matches!(auth, ChaosAuth::ApiKey(_)) {
            return Ok(());
        }

        let pre_lock_token = auth.get_token().ok();
        let _guard = self.refresh_lock.lock().await;

        if let Some(current) = self.auth_cached()
            && current.get_token().ok() != pre_lock_token
        {
            tracing::info!("Skipping token refresh: already refreshed by a concurrent caller.");
            return Ok(());
        }

        tracing::info!("Refreshing token");
        match auth {
            ChaosAuth::ChatgptAuthTokens(_) => {
                self.refresh_external_auth(ExternalAuthRefreshReason::Unauthorized)
                    .await
            }
            ChaosAuth::Chatgpt(chatgpt_auth) => {
                let token_data = chatgpt_auth.current_token_data().ok_or_else(|| {
                    RefreshTokenError::Transient(std::io::Error::other(
                        "Token data is not available.",
                    ))
                })?;
                self.refresh_and_persist_chatgpt_token(&chatgpt_auth, token_data.refresh_token)
                    .await?;
                Ok(())
            }
            ChaosAuth::Xai(xai_auth) => {
                let token_data = xai_auth.current_token_data().ok_or_else(|| {
                    RefreshTokenError::Transient(std::io::Error::other(
                        "Token data is not available.",
                    ))
                })?;
                self.refresh_and_persist_xai_token(&xai_auth, token_data.refresh_token)
                    .await?;
                Ok(())
            }
            ChaosAuth::ApiKey(_) => unreachable!("returned above"),
        }
    }

    /// Log out by deleting the on-disk auth.json (if present).
    pub fn logout(&self) -> std::io::Result<bool> {
        let removed = logout_all_stores(&self.chaos_home, self.auth_credentials_store_mode)?;
        // Always reload to clear any cached auth (even if file absent).
        self.reload();
        Ok(removed)
    }

    pub fn get_api_auth_mode(&self) -> Option<chaos_ipc::api::AuthMode> {
        self.auth_cached().as_ref().map(ChaosAuth::api_auth_mode)
    }

    pub fn auth_mode(&self) -> Option<super::AuthMode> {
        self.auth_cached().as_ref().map(ChaosAuth::auth_mode)
    }

    pub(super) async fn refresh_if_stale(
        &self,
        auth: &ChaosAuth,
    ) -> Result<bool, RefreshTokenError> {
        use jiff::ToSpan;

        let managed_auth = match auth {
            ChaosAuth::Chatgpt(auth) | ChaosAuth::Xai(auth) => auth,
            _ => return Ok(false),
        };

        let auth_dot_json = match managed_auth.current_auth_json() {
            Some(auth_dot_json) => auth_dot_json,
            None => return Ok(false),
        };
        let Some(record) = auth_dot_json.provider_record(managed_auth.provider_id()) else {
            return Ok(false);
        };
        let tokens = match record.tokens {
            Some(tokens) => tokens,
            None => return Ok(false),
        };
        let last_refresh = match record.last_refresh {
            Some(last_refresh) => last_refresh,
            None => return Ok(false),
        };

        let now = Timestamp::now();
        let should_refresh = match auth {
            ChaosAuth::Xai(_) => {
                let refresh_deadline = now
                    .checked_add(XAI_REFRESH_SKEW_SECONDS.seconds())
                    .unwrap_or(now);
                jwt_expiration(&tokens.access_token).map_or_else(
                    || {
                        last_refresh
                            < now
                                .checked_sub(XAI_OPAQUE_TOKEN_REFRESH_INTERVAL_MINUTES.minutes())
                                .unwrap_or(now)
                    },
                    |expires_at| expires_at <= refresh_deadline,
                )
            }
            _ => last_refresh < now.checked_sub((8 * 24).hours()).unwrap_or(now),
        };
        if !should_refresh {
            return Ok(false);
        }
        let _guard = self.refresh_lock.lock().await;
        let expected_account_id = tokens.account_id.clone();
        let refresh_token = tokens.refresh_token;
        if let Some(expected_account_id) = expected_account_id.as_deref() {
            match self.reload_if_account_id_matches(Some(expected_account_id)) {
                ReloadOutcome::ReloadedChanged => {
                    tracing::info!(
                        "Skipping stale token refresh because auth changed after guarded reload."
                    );
                    return Ok(true);
                }
                ReloadOutcome::ReloadedNoChange => {}
                ReloadOutcome::Skipped => {
                    return Err(RefreshTokenError::Permanent(RefreshTokenFailedError::new(
                        RefreshTokenFailedReason::Other,
                        REFRESH_TOKEN_ACCOUNT_MISMATCH_MESSAGE.to_string(),
                    )));
                }
            }
        }

        match auth {
            ChaosAuth::Chatgpt(_) => {
                self.refresh_and_persist_chatgpt_token(managed_auth, refresh_token)
                    .await?;
            }
            ChaosAuth::Xai(_) => {
                self.refresh_and_persist_xai_token(managed_auth, refresh_token)
                    .await?;
            }
            _ => unreachable!("managed auth was matched above"),
        }
        Ok(true)
    }

    pub(super) async fn refresh_external_auth(
        &self,
        reason: ExternalAuthRefreshReason,
    ) -> Result<(), RefreshTokenError> {
        let forced_chatgpt_workspace_id = self.forced_chatgpt_workspace_id();
        let refresher = match self.inner.read() {
            Ok(guard) => guard.external_refresher.clone(),
            Err(_) => {
                return Err(RefreshTokenError::Transient(std::io::Error::other(
                    "failed to read external auth state",
                )));
            }
        };

        let Some(refresher) = refresher else {
            return Err(RefreshTokenError::Transient(std::io::Error::other(
                "external auth refresher is not configured",
            )));
        };

        let previous_account_id = self
            .auth_cached()
            .as_ref()
            .and_then(ChaosAuth::get_account_id);
        let context = ExternalAuthRefreshContext {
            reason,
            previous_account_id,
        };

        let refreshed = refresher.refresh(context).await?;
        if let Some(expected_workspace_id) = forced_chatgpt_workspace_id.as_deref()
            && refreshed.chatgpt_account_id != expected_workspace_id
        {
            return Err(RefreshTokenError::Transient(std::io::Error::other(
                format!(
                    "external auth refresh returned workspace {:?}, expected {expected_workspace_id:?}",
                    refreshed.chatgpt_account_id,
                ),
            )));
        }
        let mut auth_dot_json =
            AuthDotJson::from_external_tokens(&refreshed).map_err(RefreshTokenError::Transient)?;
        if self.pinned_sources.is_some() {
            let record = auth_dot_json
                .provider_record(&self.provider_id)
                .ok_or_else(|| {
                    RefreshTokenError::Transient(std::io::Error::other(
                        "external refresh omitted the pinned provider",
                    ))
                })?;
            // Refresh rotates tokens, not the local credential subject.
            if let Some(mut previous) = self
                .auth_cached()
                .and_then(|auth| auth.get_current_auth_json())
            {
                previous.set_provider_record(&self.provider_id, record);
                auth_dot_json = previous;
            }
            let record = auth_dot_json
                .provider_record(&self.provider_id)
                .ok_or_else(|| {
                    RefreshTokenError::Transient(std::io::Error::other(
                        "external refresh omitted the pinned provider",
                    ))
                })?;
            let candidate = ChaosAuth::from_provider_record(
                &self.provider_id,
                &self.chaos_home,
                auth_dot_json.clone(),
                record,
                AuthCredentialsStoreMode::Ephemeral,
                crate::default_client::create_client(),
            )
            .map_err(RefreshTokenError::Transient)?;
            if !self.pinned_identity_matches(Some(&candidate)) {
                return Err(RefreshTokenError::Permanent(RefreshTokenFailedError::new(
                    RefreshTokenFailedReason::Other,
                    "external refresh changed the pinned credential identity".to_string(),
                )));
            }
        }
        save_auth(
            &self.chaos_home,
            &auth_dot_json,
            AuthCredentialsStoreMode::Ephemeral,
        )
        .map_err(RefreshTokenError::Transient)?;
        self.reload();
        Ok(())
    }

    pub(super) async fn refresh_and_persist_chatgpt_token(
        &self,
        auth: &ChatgptAuth,
        refresh_token: String,
    ) -> Result<(), RefreshTokenError> {
        if let Some(failed) = self.rejected_refreshes.get(&refresh_token) {
            return Err(failed.into());
        }
        let refresh_response =
            match request_chatgpt_token_refresh(refresh_token.clone(), auth.client()).await {
                Ok(response) => response,
                Err(err) => {
                    self.rejected_refreshes.record(refresh_token, &err);
                    // A reused refresh token means the authority already rotated it
                    // (typically a write the previous run never persisted), so the
                    // on-disk token is permanently spent. Clear it now; otherwise
                    // every subsequent launch replays the same dead token and loops
                    // on "log out and sign in again" until the user does it by hand.
                    if err.failed_reason() == Some(RefreshTokenFailedReason::Exhausted)
                        && let Err(logout_err) = self.logout()
                    {
                        tracing::warn!(
                            "Failed to clear auth after reused refresh token: {logout_err}"
                        );
                    }
                    return Err(err);
                }
            };

        persist_tokens(
            auth.storage(),
            auth.provider_id(),
            refresh_response.id_token,
            refresh_response.access_token,
            refresh_response.refresh_token,
        )
        .map_err(RefreshTokenError::from)?;
        self.reload();

        Ok(())
    }

    async fn refresh_and_persist_xai_token(
        &self,
        auth: &ChatgptAuth,
        refresh_token: String,
    ) -> Result<(), RefreshTokenError> {
        if let Some(failed) = self.rejected_refreshes.get(&refresh_token) {
            return Err(failed.into());
        }
        let refresh_response =
            match request_xai_token_refresh(refresh_token.clone(), auth.client()).await {
                Ok(response) => response,
                Err(err) => {
                    self.rejected_refreshes.record(refresh_token, &err);
                    return Err(err);
                }
            };
        persist_tokens(
            auth.storage(),
            auth.provider_id(),
            refresh_response.id_token,
            refresh_response.access_token,
            refresh_response.refresh_token,
        )
        .map_err(RefreshTokenError::from)?;
        self.reload();
        Ok(())
    }
}
