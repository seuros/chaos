//! Permission checking, account restriction enforcement, and disconnect helpers.

use std::path::Path;

use crate::auth::AuthCredentialsStoreMode;
use crate::auth::AuthMode;
use crate::auth::DEFAULT_AUTH_PROVIDER_ID;
use crate::auth::load_auth;
use crate::auth::logout;
use crate::auth::storage::AuthDotJson;
use crate::auth::storage::ProviderAccountSummary;
use crate::auth::storage::ProviderAuthRecord;
use crate::config::Config;
use crate::model_provider_info::XAI_PROVIDER_ID;
use chaos_ipc::config_types::ForcedLoginMethod;
use jiff::Timestamp;

/// Enforce login method and workspace restrictions from the current config.
///
/// Logs out and returns an error if the active credentials violate any
/// configured constraint.
pub fn enforce_login_restrictions(config: &Config) -> std::io::Result<()> {
    let Some(auth) = load_auth(
        &config.chaos_home,
        /*enable_codex_api_key_env*/ true,
        config.cli_auth_credentials_store_mode,
    )?
    else {
        return Ok(());
    };

    if let Some(required_method) = config.forced_login_method {
        let method_violation = match (required_method, auth.auth_mode()) {
            (ForcedLoginMethod::Api, AuthMode::ApiKey) => None,
            (ForcedLoginMethod::Chatgpt, AuthMode::Chatgpt) => None,
            (ForcedLoginMethod::Api, AuthMode::Chatgpt | AuthMode::Xai) => Some(
                "API key login is required, but ChatGPT is currently being used. Logging out."
                    .to_string(),
            ),
            (ForcedLoginMethod::Chatgpt, AuthMode::ApiKey | AuthMode::Xai) => Some(
                "ChatGPT login is required, but an API key is currently being used. Logging out."
                    .to_string(),
            ),
        };

        if let Some(message) = method_violation {
            return logout_with_message(
                &config.chaos_home,
                message,
                config.cli_auth_credentials_store_mode,
            );
        }
    }

    if let Some(expected_account_id) = config.forced_chatgpt_workspace_id.as_deref() {
        if !auth.is_chatgpt_auth() {
            return Ok(());
        }

        let token_data = match auth.get_token_data() {
            Ok(data) => data,
            Err(err) => {
                return logout_with_message(
                    &config.chaos_home,
                    format!(
                        "Failed to load ChatGPT credentials while enforcing workspace restrictions: {err}. Logging out."
                    ),
                    config.cli_auth_credentials_store_mode,
                );
            }
        };

        // workspace is the external identifier for account id.
        let chatgpt_account_id = token_data.id_token.chatgpt_account_id.as_deref();
        if chatgpt_account_id != Some(expected_account_id) {
            let message = match chatgpt_account_id {
                Some(actual) => format!(
                    "Login is restricted to workspace {expected_account_id}, but current credentials belong to {actual}. Logging out."
                ),
                None => format!(
                    "Login is restricted to workspace {expected_account_id}, but current credentials lack a workspace identifier. Logging out."
                ),
            };
            return logout_with_message(
                &config.chaos_home,
                message,
                config.cli_auth_credentials_store_mode,
            );
        }
    }

    Ok(())
}

pub(super) fn logout_with_message(
    chaos_home: &Path,
    message: String,
    auth_credentials_store_mode: AuthCredentialsStoreMode,
) -> std::io::Result<()> {
    // External auth tokens live in the ephemeral store, but persistent auth may still exist
    // from earlier logins. Clear both so a forced logout truly removes all active auth.
    let removal_result = logout_all_stores(chaos_home, auth_credentials_store_mode);
    let error_message = match removal_result {
        Ok(_) => message,
        Err(err) => format!("{message}. Failed to remove auth.json: {err}"),
    };
    Err(std::io::Error::other(error_message))
}

pub(super) fn logout_all_stores(
    chaos_home: &Path,
    auth_credentials_store_mode: AuthCredentialsStoreMode,
) -> std::io::Result<bool> {
    if auth_credentials_store_mode == AuthCredentialsStoreMode::Ephemeral {
        return logout(chaos_home, AuthCredentialsStoreMode::Ephemeral);
    }
    let removed_ephemeral = logout(chaos_home, AuthCredentialsStoreMode::Ephemeral)?;
    let removed_managed = logout(chaos_home, auth_credentials_store_mode)?;
    Ok(removed_ephemeral || removed_managed)
}

fn disconnect_provider_in_store(
    chaos_home: &Path,
    provider_id: &str,
    auth_credentials_store_mode: AuthCredentialsStoreMode,
) -> std::io::Result<bool> {
    let Some(mut auth_dot_json) =
        super::load_auth_dot_json(chaos_home, auth_credentials_store_mode)?
    else {
        return Ok(false);
    };

    if auth_dot_json.provider_record(provider_id).is_none() {
        return Ok(false);
    }

    auth_dot_json.clear_provider_record(provider_id);
    if auth_dot_json.normalized_provider_records().is_empty() {
        return logout(chaos_home, auth_credentials_store_mode);
    }

    super::save_auth(chaos_home, &auth_dot_json, auth_credentials_store_mode)?;
    Ok(true)
}

/// Remove stored credentials for a single provider from every relevant store.
pub fn disconnect_provider_account(
    chaos_home: &Path,
    provider_id: &str,
    auth_credentials_store_mode: AuthCredentialsStoreMode,
) -> std::io::Result<bool> {
    if auth_credentials_store_mode == AuthCredentialsStoreMode::Ephemeral {
        return disconnect_provider_in_store(
            chaos_home,
            provider_id,
            AuthCredentialsStoreMode::Ephemeral,
        );
    }

    let removed_ephemeral =
        disconnect_provider_in_store(chaos_home, provider_id, AuthCredentialsStoreMode::Ephemeral)?;
    let removed_managed =
        disconnect_provider_in_store(chaos_home, provider_id, auth_credentials_store_mode)?;
    Ok(removed_ephemeral || removed_managed)
}

/// Remove all stored provider credentials from every relevant store.
pub fn disconnect_all_provider_accounts(
    chaos_home: &Path,
    auth_credentials_store_mode: AuthCredentialsStoreMode,
) -> std::io::Result<bool> {
    logout_all_stores(chaos_home, auth_credentials_store_mode)
}

/// Writes an `auth.json` that contains only the API key.
pub fn login_with_api_key(
    chaos_home: &Path,
    api_key: &str,
    auth_credentials_store_mode: AuthCredentialsStoreMode,
) -> std::io::Result<()> {
    login_with_provider_api_key(
        chaos_home,
        DEFAULT_AUTH_PROVIDER_ID,
        api_key,
        auth_credentials_store_mode,
    )
}

/// Validates and then writes or updates a provider-scoped API key record.
///
/// Invalid input returns `InvalidInput` before accessing any credential store,
/// preserving existing credentials. Both interactive and CLI account entry use
/// this boundary.
pub fn login_with_provider_api_key(
    chaos_home: &Path,
    provider_id: &str,
    api_key: &str,
    auth_credentials_store_mode: AuthCredentialsStoreMode,
) -> std::io::Result<()> {
    login_with_provider_api_key_account(
        chaos_home,
        provider_id,
        /*label*/ None,
        api_key,
        auth_credentials_store_mode,
    )
}

/// Like [`login_with_provider_api_key`], but stores the key as the account
/// named `label`. A provider's first account becomes active; later labels are
/// kept in standby until selected with [`switch_provider_account`]. Without a
/// label the active account is replaced.
pub fn login_with_provider_api_key_account(
    chaos_home: &Path,
    provider_id: &str,
    label: Option<&str>,
    api_key: &str,
    auth_credentials_store_mode: AuthCredentialsStoreMode,
) -> std::io::Result<()> {
    use chaos_ipc::api::AuthMode as ApiAuthMode;

    let api_key = api_key.trim();
    super::validate_provider_api_key(provider_id, api_key)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidInput, err))?;
    let label = label.map(validate_account_label).transpose()?;

    let mut auth_dot_json =
        super::load_auth_dot_json(chaos_home, auth_credentials_store_mode)?.unwrap_or_default();
    let record = ProviderAuthRecord {
        credential_subject: None,
        auth_mode: Some(ApiAuthMode::ApiKey),
        api_key: Some(api_key.to_string()),
        tokens: None,
        last_refresh: None,
    };
    match label {
        Some(label) => auth_dot_json.upsert_provider_account(provider_id, label, record),
        None => auth_dot_json.set_provider_record(provider_id, record),
    }
    super::save_auth(chaos_home, &auth_dot_json, auth_credentials_store_mode)
}

fn validate_account_label(label: &str) -> std::io::Result<&str> {
    let label = label.trim();
    if label.is_empty()
        || label.len() > 64
        || !label
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "account label must be 1-64 characters of letters, digits, '-', '_' or '.'",
        ));
    }
    Ok(label)
}

/// List the accounts stored for a provider, active first.
pub fn list_provider_accounts(
    chaos_home: &Path,
    provider_id: &str,
    auth_credentials_store_mode: AuthCredentialsStoreMode,
) -> std::io::Result<Vec<ProviderAccountSummary>> {
    Ok(
        super::load_auth_dot_json(chaos_home, auth_credentials_store_mode)?
            .map(|auth| auth.provider_accounts(provider_id))
            .unwrap_or_default(),
    )
}

/// Make the account named `label` the active one for a provider.
/// Returns `false` when the provider has no account with that label.
pub fn switch_provider_account(
    chaos_home: &Path,
    provider_id: &str,
    label: &str,
    auth_credentials_store_mode: AuthCredentialsStoreMode,
) -> std::io::Result<bool> {
    let Some(mut auth_dot_json) =
        super::load_auth_dot_json(chaos_home, auth_credentials_store_mode)?
    else {
        return Ok(false);
    };
    if !auth_dot_json.switch_provider_account(provider_id, label) {
        return Ok(false);
    }
    super::save_auth(chaos_home, &auth_dot_json, auth_credentials_store_mode)?;
    Ok(true)
}

/// Remove a single named account. Removing the active account promotes
/// another one if any remain. Returns `false` for an unknown label.
pub fn disconnect_provider_account_label(
    chaos_home: &Path,
    provider_id: &str,
    label: &str,
    auth_credentials_store_mode: AuthCredentialsStoreMode,
) -> std::io::Result<bool> {
    let Some(mut auth_dot_json) =
        super::load_auth_dot_json(chaos_home, auth_credentials_store_mode)?
    else {
        return Ok(false);
    };
    if !auth_dot_json.remove_provider_account(provider_id, label) {
        return Ok(false);
    }
    if auth_dot_json.normalized_provider_records().is_empty() {
        return logout(chaos_home, auth_credentials_store_mode);
    }
    super::save_auth(chaos_home, &auth_dot_json, auth_credentials_store_mode)?;
    Ok(true)
}

/// Writes or updates the xAI OAuth record inside `auth.json`.
pub fn login_with_xai_oauth_tokens(
    chaos_home: &Path,
    id_token: Option<&str>,
    access_token: &str,
    refresh_token: &str,
    auth_credentials_store_mode: AuthCredentialsStoreMode,
) -> std::io::Result<()> {
    use chaos_ipc::api::AuthMode as ApiAuthMode;

    // xAI normally returns an ID token for the requested `openid` scope, but
    // the field is optional in the token response. Its access token is also a
    // JWT, so retain provider identity and status metadata if the ID token is
    // omitted rather than rejecting an otherwise valid login.
    let identity_token = id_token.unwrap_or(access_token);
    let account_id =
        crate::token_data::parse_jwt_subject(identity_token).map_err(std::io::Error::other)?;
    let id_token = crate::token_data::parse_chatgpt_jwt_claims(identity_token)
        .map_err(std::io::Error::other)?;
    let mut auth_dot_json =
        super::load_auth_dot_json(chaos_home, auth_credentials_store_mode)?.unwrap_or_default();
    auth_dot_json.set_provider_record(
        XAI_PROVIDER_ID,
        ProviderAuthRecord {
            credential_subject: None,
            auth_mode: Some(ApiAuthMode::Xai),
            api_key: None,
            tokens: Some(crate::token_data::TokenData {
                id_token,
                access_token: access_token.to_string(),
                refresh_token: refresh_token.to_string(),
                account_id,
            }),
            last_refresh: Some(Timestamp::now()),
        },
    );
    super::save_auth(chaos_home, &auth_dot_json, auth_credentials_store_mode)
}

/// Writes an in-memory auth payload for externally managed ChatGPT tokens.
pub fn login_with_chatgpt_auth_tokens(
    chaos_home: &Path,
    access_token: &str,
    chatgpt_account_id: &str,
    chatgpt_plan_type: Option<&str>,
) -> std::io::Result<()> {
    let auth_dot_json = AuthDotJson::from_external_access_token(
        access_token,
        chatgpt_account_id,
        chatgpt_plan_type,
    )?;
    super::save_auth(
        chaos_home,
        &auth_dot_json,
        AuthCredentialsStoreMode::Ephemeral,
    )
}
