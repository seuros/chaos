//! Opaque credential references in configuration. No plaintext fallback.
use std::path::Path;

use anyhow::Context;
use chaos_vault::LocalSecretsBackend;
use serde_json::Value;

const PREFIX: &str = "keyring:chaos-settings/";
const SERVICE: &str = "chaos-settings";

/// Safe to show in diagnostics: never includes a reference, value or backend error.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CredentialError {
    #[error("invalid credential reference")]
    InvalidReference,
    #[error(
        "credential is missing from the local vault; re-enter it or restore the vault \
         and its unlock key"
    )]
    Missing,
    #[error(
        "local credential vault is locked or inaccessible; check permissions and the unlock key"
    )]
    VaultUnavailable,
}

fn credential_key(account: &str) -> String {
    format!("{SERVICE}/{account}")
}

fn reference_key(reference: &str) -> Result<String, CredentialError> {
    let account = reference
        .strip_prefix(PREFIX)
        .ok_or(CredentialError::InvalidReference)?;
    uuid::Uuid::parse_str(account).map_err(|_| CredentialError::InvalidReference)?;
    Ok(credential_key(account))
}

#[cfg(test)]
mod tests;

pub fn is_reference(value: &str) -> bool {
    value.starts_with(PREFIX)
}

/// Resolve through the shared encrypted vault, never through legacy Keychain items.
pub fn resolve(home: &Path, value: &str) -> anyhow::Result<String> {
    if !is_reference(value) {
        return Ok(value.into());
    }
    let key = reference_key(value)?;
    LocalSecretsBackend::shared(home.to_path_buf())
        .load_credential(&key)
        .map_err(|_| CredentialError::VaultUnavailable)?
        .context(CredentialError::Missing)
}

pub fn externalize(home: &Path, value: &str) -> anyhow::Result<String> {
    if is_reference(value) {
        // Validate references offline; resolve them at execution.
        reference_key(value)?;
        return Ok(value.into());
    }
    let id = uuid::Uuid::new_v4().to_string();
    LocalSecretsBackend::shared(home.to_path_buf()).save_credential(&credential_key(&id), value)?;
    Ok(format!("{PREFIX}{id}"))
}

/// Delete an unused credential.
pub fn remove(home: &Path, reference: &str) -> anyhow::Result<()> {
    let key = reference_key(reference)?;
    LocalSecretsBackend::shared(home.to_path_buf()).delete_credential(&key)?;
    Ok(())
}

pub fn has_literals(value: &Value) -> bool {
    any_credential(value, &mut |_, text| !is_reference(text))
}

fn any_credential(value: &Value, predicate: &mut impl FnMut(&str, &str) -> bool) -> bool {
    if let Some(values) = value.as_array() {
        return values.iter().any(|value| any_credential(value, predicate));
    }
    let Some(object) = value.as_object() else {
        return false;
    };
    object.iter().any(|(key, value)| {
        if matches!(
            key.as_str(),
            "bearer_token" | "experimental_bearer_token" | "api_key"
        ) {
            value.as_str().is_some_and(|text| predicate(key, text))
        } else if matches!(key.as_str(), "env" | "http_headers" | "headers") {
            value.as_object().is_some_and(|map| {
                map.values()
                    .any(|value| value.as_str().is_some_and(|text| predicate(key, text)))
            })
        } else {
            any_credential(value, predicate)
        }
    })
}

#[derive(Debug, Default)]
pub struct CredentialReport {
    pub checked: usize,
    pub issues: Vec<(String, CredentialError)>,
}

/// Check labeled configuration sections in one vault read. Only section labels
/// and credential field types are reported, never environment or header names.
pub fn check_credentials<'a>(
    home: &Path,
    sections: impl IntoIterator<Item = (String, &'a Value)>,
) -> Result<CredentialReport, CredentialError> {
    let mut report = CredentialReport::default();
    let mut keys = Vec::new();
    let mut labels = Vec::new();
    for (section, value) in sections {
        any_credential(value, &mut |field, text| {
            let label = format!("{section}.{field}");
            report.checked += 1;
            match reference_key(text) {
                Ok(key) => {
                    keys.push(key);
                    labels.push(label);
                }
                Err(error) => report.issues.push((label, error)),
            }
            false
        });
    }
    if !keys.is_empty() {
        let presence = LocalSecretsBackend::shared(home.to_path_buf())
            .credential_presence(&keys)
            .map_err(|_| CredentialError::VaultUnavailable)?;
        for (label, present) in labels.into_iter().zip(presence) {
            if !present {
                report.issues.push((label, CredentialError::Missing));
            }
        }
    }
    Ok(report)
}

/// Transform credential fields only, never instructions or tool arguments.
pub fn transform(home: &Path, value: &mut Value, store: bool) -> anyhow::Result<()> {
    if let Some(values) = value.as_array_mut() {
        for value in values {
            transform(home, value, store)?;
        }
        return Ok(());
    }
    let Some(object) = value.as_object_mut() else {
        return Ok(());
    };
    for (key, value) in object {
        if matches!(
            key.as_str(),
            "bearer_token" | "experimental_bearer_token" | "api_key"
        ) {
            if let Some(text) = value.as_str() {
                *value = Value::String(if store {
                    externalize(home, text)?
                } else {
                    resolve(home, text)?
                });
            }
        } else if matches!(key.as_str(), "env" | "http_headers" | "headers") {
            if let Some(map) = value.as_object_mut() {
                for value in map.values_mut() {
                    if let Some(text) = value.as_str() {
                        *value = Value::String(if store {
                            externalize(home, text)?
                        } else {
                            resolve(home, text)?
                        });
                    }
                }
            }
        } else {
            transform(home, value, store)?;
        }
    }
    Ok(())
}

pub fn externalize_mcp(
    home: &Path,
    config: &crate::types::McpServerConfig,
) -> anyhow::Result<crate::types::McpServerConfig> {
    let mut value = serde_json::to_value(config)?;
    transform(home, &mut value, true)?;
    Ok(serde_json::from_value(value)?)
}
