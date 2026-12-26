//! Interactive sign-in adds accounts. Rotation and token refresh update a
//! specific existing account instead of guessing based on provider alone.

use std::path::Path;

use chaos_ipc::api::AuthMode;

use super::{AuthCredentialsStoreMode, AuthDotJson, DEFAULT_ACCOUNT_LABEL, ProviderAuthRecord};

fn same_login(a: &ProviderAuthRecord, b: &ProviderAuthRecord) -> bool {
    let mode = a.resolved_mode();
    if mode != b.resolved_mode() {
        return false;
    }
    if mode == AuthMode::ApiKey {
        return a.api_key.is_some() && a.api_key == b.api_key;
    }
    let (Some(a), Some(b)) = (&a.tokens, &b.tokens) else {
        return false;
    };
    // A ChatGPT workspace can have multiple members. Never merge them by
    // workspace alone or derive a visible account label from personal data.
    if a.account_id
        .as_ref()
        .or(a.id_token.chatgpt_account_id.as_ref())
        != b.account_id
            .as_ref()
            .or(b.id_token.chatgpt_account_id.as_ref())
    {
        return false;
    }
    if mode == AuthMode::Xai {
        return a.account_id.is_some();
    }
    if a.id_token.chatgpt_user_id.is_some() || b.id_token.chatgpt_user_id.is_some() {
        return a.id_token.chatgpt_user_id == b.id_token.chatgpt_user_id;
    }
    a.id_token.email.is_some() && a.id_token.email == b.id_token.email
}

impl AuthDotJson {
    fn login_label(&self, provider: &str, record: &ProviderAuthRecord) -> String {
        let Some(current) = self.providers.get(provider) else {
            return DEFAULT_ACCOUNT_LABEL.into();
        };
        let active = self
            .active_labels
            .get(provider)
            .map_or(DEFAULT_ACCOUNT_LABEL, String::as_str);
        if same_login(current, record) {
            return active.into();
        }
        let others = self.standby.get(provider);
        if let Some((label, _)) =
            others.and_then(|accounts| accounts.iter().find(|(_, old)| same_login(old, record)))
        {
            return label.clone();
        }
        let prefix = match record.resolved_mode() {
            AuthMode::ApiKey => "api-key",
            AuthMode::Xai => "xai",
            AuthMode::Chatgpt | AuthMode::ChatgptAuthTokens => "chatgpt",
        };
        let mut label = prefix.to_owned();
        let mut n = 2;
        while label == active || others.is_some_and(|accounts| accounts.contains_key(&label)) {
            label = format!("{prefix}-{n}");
            n += 1;
        }
        label
    }
}

/// Explicit labels update that slot without changing the current selection.
/// An interactive login without a label selects the new or returning account.
pub fn save_provider_login(
    home: &Path,
    provider: &str,
    label: Option<&str>,
    record: ProviderAuthRecord,
    mode: AuthCredentialsStoreMode,
) -> std::io::Result<()> {
    let label = label
        .map(super::permissions::validate_account_label)
        .transpose()?;
    let mut auth = super::load_auth_dot_json(home, mode)?.unwrap_or_default();
    if let Some(label) = label {
        auth.upsert_provider_account(provider, label, record);
    } else {
        let label = auth.login_label(provider, &record);
        auth.upsert_provider_account(provider, &label, record);
        auth.switch_provider_account(provider, &label);
    }
    super::save_auth(home, &auth, mode)
}
