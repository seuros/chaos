use jiff::Timestamp;
use serde::Deserialize;
use serde::Serialize;
use sha2::Digest;
use sha2::Sha256;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::fmt::Debug;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::Read;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use tracing::warn;
use uuid::Uuid;

use crate::token_data::TokenData;
use chaos_ipc::api::AuthMode;
use std::sync::LazyLock;

pub use chaos_sysctl::types::AuthCredentialsStoreMode;

/// Distinguishes concurrent temp files when several saves race within one
/// process; pairs with the pid to stay unique across processes too.
static COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
pub struct ProviderAuthRecord {
    /// Stable, locally generated identity for this credential record.
    ///
    /// This value is never derived from credential material. Callers that need
    /// an external identity must use `credential_subject_fingerprint` instead
    /// of sending this storage identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_subject: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_mode: Option<AuthMode>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<TokenData>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_refresh: Option<Timestamp>,
}

/// Expected structure for $CHAOS_HOME/auth.json.
#[derive(Deserialize, Serialize, Clone, Debug, Default, PartialEq)]
pub struct AuthDotJson {
    /// The active account for each provider. Every credential lookup and
    /// refresh path reads and writes this map.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub providers: HashMap<String, ProviderAuthRecord>,

    /// Inactive accounts per provider, keyed by label.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub standby: HashMap<String, BTreeMap<String, ProviderAuthRecord>>,

    /// Label of the active account per provider. Absent means
    /// `DEFAULT_ACCOUNT_LABEL`.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub active_labels: HashMap<String, String>,
}

pub const DEFAULT_ACCOUNT_LABEL: &str = "default";

/// One stored account of a provider, as listed to the user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderAccountSummary {
    pub label: String,
    pub active: bool,
    pub mode: AuthMode,
}

pub(super) fn get_auth_file(chaos_home: &Path) -> PathBuf {
    chaos_home.join("auth.json")
}

pub(super) fn delete_file_if_exists(chaos_home: &Path) -> std::io::Result<bool> {
    let auth_file = get_auth_file(chaos_home);
    match std::fs::remove_file(&auth_file) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

pub(crate) trait AuthStorageBackend: Debug + Send + Sync {
    fn load(&self) -> std::io::Result<Option<AuthDotJson>>;
    fn save(&self, auth: &AuthDotJson) -> std::io::Result<()>;
    fn delete(&self) -> std::io::Result<bool>;
}

#[derive(Clone, Debug)]
pub(super) struct FileAuthStorage {
    chaos_home: PathBuf,
}

impl FileAuthStorage {
    pub(super) fn new(chaos_home: PathBuf) -> Self {
        Self { chaos_home }
    }

    /// Attempt to read and parse the `auth.json` file in the given `CHAOS_HOME` directory.
    /// Returns the full AuthDotJson structure.
    pub(super) fn try_read_auth_json(&self, auth_file: &Path) -> std::io::Result<AuthDotJson> {
        let mut file = File::open(auth_file)?;
        let mut contents = String::new();
        file.read_to_string(&mut contents)?;
        let auth_dot_json: AuthDotJson = serde_json::from_str(&contents)?;

        Ok(auth_dot_json)
    }
}

impl AuthStorageBackend for FileAuthStorage {
    fn load(&self) -> std::io::Result<Option<AuthDotJson>> {
        let auth_file = get_auth_file(&self.chaos_home);
        let auth_dot_json = match self.try_read_auth_json(&auth_file) {
            Ok(auth) => auth,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };
        let normalized = auth_dot_json.normalized();
        if normalized != auth_dot_json {
            self.save(&normalized)?;
        }
        Ok(Some(normalized))
    }

    fn save(&self, auth_dot_json: &AuthDotJson) -> std::io::Result<()> {
        let auth_file = get_auth_file(&self.chaos_home);

        let parent = auth_file
            .parent()
            .ok_or_else(|| std::io::Error::other("auth.json path has no parent directory"))?;
        std::fs::create_dir_all(parent)?;

        let normalized = auth_dot_json.normalized();
        let json_data = serde_json::to_string_pretty(&normalized)?;

        // Write to a sibling temp file, fsync, then atomically rename over the
        // target. A crash between truncate and write must never leave a
        // truncated auth.json that drops a freshly rotated refresh token: with
        // token rotation the server has already invalidated the old token, so a
        // lost write strands the account with no usable credentials.
        let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp_path = parent.join(format!("auth.json.tmp.{}.{unique}", std::process::id()));

        let write_result = (|| {
            let mut options = OpenOptions::new();
            options.truncate(true).write(true).create(true).mode(0o600);
            let mut file = options.open(&tmp_path)?;
            file.write_all(json_data.as_bytes())?;
            file.flush()?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(&tmp_path, &auth_file)
        })();

        if write_result.is_err() {
            let _ = std::fs::remove_file(&tmp_path);
        }
        write_result
    }

    fn delete(&self) -> std::io::Result<bool> {
        delete_file_if_exists(&self.chaos_home)
    }
}

const KEYRING_SERVICE: &str = "Chaos Auth";

// turns chaos_home path into a stable, short key string
fn compute_store_key(chaos_home: &Path) -> String {
    let canonical = chaos_home
        .canonicalize()
        .unwrap_or_else(|_| chaos_home.to_path_buf());
    let path_str = canonical.to_string_lossy();
    let mut hasher = Sha256::new();
    hasher.update(path_str.as_bytes());
    let digest = hasher.finalize();
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    format!("cli|{}", &hex[..16])
}

#[derive(Clone, Debug)]
struct VaultAuthStorage {
    chaos_home: PathBuf,
    vault: chaos_vault::LocalSecretsBackend,
}

impl VaultAuthStorage {
    #[cfg(test)]
    fn new(chaos_home: PathBuf, key: &chaos_vault::testing::MemorySource) -> Self {
        let sources = chaos_vault::testing::sources(key);
        let vault = chaos_vault::LocalSecretsBackend::new(chaos_home.clone(), sources);
        Self { chaos_home, vault }
    }

    fn load_from_vault(&self, key: &str) -> std::io::Result<Option<AuthDotJson>> {
        match self
            .vault
            .load_credential(&format!("{KEYRING_SERVICE}/{key}"))
        {
            Ok(Some(serialized)) => serde_json::from_str(&serialized)
                .map(Some)
                .map_err(|_| std::io::Error::other("invalid provider credentials in vault")),
            Ok(None) => Ok(None),
            Err(error) => Err(std::io::Error::other(format!(
                "failed to load CLI auth from vault: {error:#}"
            ))),
        }
    }

    fn save_to_vault(&self, key: &str, value: &str) -> std::io::Result<()> {
        self.vault
            .save_credential(&format!("{KEYRING_SERVICE}/{key}"), value)
            .map_err(|error| std::io::Error::other(format!("{error:#}")))
    }
}

impl AuthStorageBackend for VaultAuthStorage {
    fn load(&self) -> std::io::Result<Option<AuthDotJson>> {
        let key = compute_store_key(&self.chaos_home);
        let Some(auth) = self.load_from_vault(&key)? else {
            return Ok(None);
        };
        let normalized = auth.normalized();
        if normalized != auth {
            self.save(&normalized)?;
        }
        Ok(Some(normalized))
    }

    fn save(&self, auth: &AuthDotJson) -> std::io::Result<()> {
        let key = compute_store_key(&self.chaos_home);
        // Simpler error mapping per style: prefer method reference over closure
        let normalized = auth.normalized();
        let serialized = serde_json::to_string(&normalized).map_err(std::io::Error::other)?;
        self.save_to_vault(&key, &serialized)?;
        if let Err(err) = delete_file_if_exists(&self.chaos_home) {
            warn!("failed to remove CLI auth fallback file: {err}");
        }
        Ok(())
    }

    fn delete(&self) -> std::io::Result<bool> {
        let key = compute_store_key(&self.chaos_home);
        let keyring_removed = self
            .vault
            .delete_credential(&format!("{KEYRING_SERVICE}/{key}"))
            .map_err(|error| std::io::Error::other(format!("{error:#}")))?;
        let file_removed = delete_file_if_exists(&self.chaos_home)?;
        Ok(keyring_removed || file_removed)
    }
}

// A global in-memory store for mapping chaos_home -> AuthDotJson.
static EPHEMERAL_AUTH_STORE: LazyLock<Mutex<HashMap<String, AuthDotJson>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[derive(Clone, Debug)]
struct EphemeralAuthStorage {
    chaos_home: PathBuf,
}

impl EphemeralAuthStorage {
    fn new(chaos_home: PathBuf) -> Self {
        Self { chaos_home }
    }

    fn with_store<F, T>(&self, action: F) -> std::io::Result<T>
    where
        F: FnOnce(&mut HashMap<String, AuthDotJson>, String) -> std::io::Result<T>,
    {
        let key = compute_store_key(&self.chaos_home);
        let mut store = EPHEMERAL_AUTH_STORE
            .lock()
            .map_err(|_| std::io::Error::other("failed to lock ephemeral auth storage"))?;
        action(&mut store, key)
    }
}

impl AuthStorageBackend for EphemeralAuthStorage {
    fn load(&self) -> std::io::Result<Option<AuthDotJson>> {
        self.with_store(|store, key| {
            let Some(auth) = store.get(&key).cloned() else {
                return Ok(None);
            };
            let normalized = auth.normalized();
            if normalized != auth {
                store.insert(key, normalized.clone());
            }
            Ok(Some(normalized))
        })
    }

    fn save(&self, auth: &AuthDotJson) -> std::io::Result<()> {
        self.with_store(|store, key| {
            store.insert(key, auth.normalized());
            Ok(())
        })
    }

    fn delete(&self) -> std::io::Result<bool> {
        self.with_store(|store, key| Ok(store.remove(&key).is_some()))
    }
}

/// Opens the credential store for `chaos_home`.
///
/// Credentials live in `CHAOS_AUTH_HOME` when it is set (see
/// [`chaos_pwd::find_chaos_auth_home`]), otherwise in `chaos_home` itself. An
/// invalid `CHAOS_AUTH_HOME` is an error rather than a fallback, so a run never
/// reads or overwrites another login's credentials by accident.
pub(super) fn create_auth_storage(
    chaos_home: PathBuf,
    mode: AuthCredentialsStoreMode,
) -> std::io::Result<Arc<dyn AuthStorageBackend>> {
    let auth_home_env = chaos_pwd::chaos_auth_home_env();
    create_auth_storage_from_env(chaos_home, mode, auth_home_env.as_deref())
}

/// [`create_auth_storage`] with the `CHAOS_AUTH_HOME` value passed in, so the
/// resolution can be tested without mutating the process environment.
fn create_auth_storage_from_env(
    chaos_home: PathBuf,
    mode: AuthCredentialsStoreMode,
    auth_home_env: Option<&std::ffi::OsStr>,
) -> std::io::Result<Arc<dyn AuthStorageBackend>> {
    let auth_home = chaos_pwd::find_chaos_auth_home_from_env(&chaos_home, auth_home_env)?;
    Ok(create_auth_storage_at(auth_home, mode))
}

/// Opens the credential store rooted at an already-resolved `auth_home`.
pub(super) fn create_auth_storage_at(
    chaos_home: PathBuf,
    mode: AuthCredentialsStoreMode,
) -> Arc<dyn AuthStorageBackend> {
    match mode {
        AuthCredentialsStoreMode::File => Arc::new(FileAuthStorage::new(chaos_home)),
        AuthCredentialsStoreMode::Keyring | AuthCredentialsStoreMode::Auto => {
            Arc::new(VaultAuthStorage {
                vault: chaos_vault::LocalSecretsBackend::shared(chaos_home.clone()),
                chaos_home,
            })
        }
        AuthCredentialsStoreMode::Ephemeral => Arc::new(EphemeralAuthStorage::new(chaos_home)),
    }
}

#[cfg(test)]
fn create_auth_storage_with_key(
    chaos_home: PathBuf,
    mode: AuthCredentialsStoreMode,
    key: &chaos_vault::testing::MemorySource,
) -> Arc<dyn AuthStorageBackend> {
    match mode {
        AuthCredentialsStoreMode::File => Arc::new(FileAuthStorage::new(chaos_home)),
        AuthCredentialsStoreMode::Keyring | AuthCredentialsStoreMode::Auto => {
            Arc::new(VaultAuthStorage::new(chaos_home, key))
        }
        AuthCredentialsStoreMode::Ephemeral => Arc::new(EphemeralAuthStorage::new(chaos_home)),
    }
}

#[cfg(test)]
mod tests;

impl ProviderAuthRecord {
    fn ensure_credential_subject(&mut self) {
        if self
            .credential_subject
            .as_deref()
            .is_none_or(|subject| subject.trim().is_empty())
        {
            self.credential_subject = Some(Uuid::new_v4().to_string());
        }
    }

    /// Return an opaque, domain-separated identity for this credential record.
    ///
    /// The digest is based only on a random local subject and never on API
    /// keys, access tokens, refresh tokens, account ids, or email addresses.
    pub fn credential_subject_fingerprint(
        &self,
        domain: &str,
    ) -> Option<CredentialSubjectFingerprint> {
        let subject = self.credential_subject.as_deref()?;
        let mut hasher = Sha256::new();
        hasher.update(b"chaos/credential-subject/v1\0");
        hasher.update((domain.len() as u64).to_be_bytes());
        hasher.update(domain.as_bytes());
        hasher.update((subject.len() as u64).to_be_bytes());
        hasher.update(subject.as_bytes());
        let digest = hasher.finalize();
        Some(CredentialSubjectFingerprint(format!(
            "credential:v1:{}",
            digest
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        )))
    }

    pub fn resolved_mode(&self) -> AuthMode {
        if let Some(mode) = self.auth_mode {
            return mode;
        }
        if self.api_key.is_some() {
            return AuthMode::ApiKey;
        }
        AuthMode::Chatgpt
    }

    pub fn storage_mode(
        &self,
        auth_credentials_store_mode: AuthCredentialsStoreMode,
    ) -> AuthCredentialsStoreMode {
        if self.resolved_mode() == AuthMode::ChatgptAuthTokens {
            AuthCredentialsStoreMode::Ephemeral
        } else {
            auth_credentials_store_mode
        }
    }
}

/// Opaque identity derived from a local credential subject.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CredentialSubjectFingerprint(String);

impl CredentialSubjectFingerprint {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_string(self) -> String {
        self.0
    }
}

impl AuthDotJson {
    pub fn provider_record(&self, provider_id: &str) -> Option<ProviderAuthRecord> {
        self.providers.get(provider_id).cloned()
    }

    pub fn set_provider_record(
        &mut self,
        provider_id: impl Into<String>,
        mut record: ProviderAuthRecord,
    ) {
        let provider_id = provider_id.into();
        if let Some(existing_subject) = self
            .providers
            .get(&provider_id)
            .and_then(|existing| existing.credential_subject.as_deref())
            .filter(|subject| !subject.trim().is_empty())
        {
            // Credential refresh/rotation must not reset reviewer identity.
            // Clearing the provider record is the explicit identity boundary.
            record.credential_subject = Some(existing_subject.to_string());
        } else if record
            .credential_subject
            .as_deref()
            .is_none_or(|subject| subject.trim().is_empty())
        {
            record.credential_subject = None;
        }
        record.ensure_credential_subject();
        self.providers.insert(provider_id, record);
    }

    pub fn clear_provider_record(&mut self, provider_id: &str) {
        self.providers.remove(provider_id);
        self.standby.remove(provider_id);
        self.active_labels.remove(provider_id);
    }

    fn active_label(&self, provider_id: &str) -> String {
        self.active_labels
            .get(provider_id)
            .cloned()
            .unwrap_or_else(|| DEFAULT_ACCOUNT_LABEL.to_string())
    }

    /// All accounts stored for a provider, active first, then by label.
    pub fn provider_accounts(&self, provider_id: &str) -> Vec<ProviderAccountSummary> {
        let mut accounts = Vec::new();
        if let Some(record) = self.providers.get(provider_id) {
            accounts.push(ProviderAccountSummary {
                label: self.active_label(provider_id),
                active: true,
                mode: record.resolved_mode(),
            });
        }
        if let Some(standby) = self.standby.get(provider_id) {
            accounts.extend(
                standby
                    .iter()
                    .map(|(label, record)| ProviderAccountSummary {
                        label: label.clone(),
                        active: false,
                        mode: record.resolved_mode(),
                    }),
            );
        }
        accounts
    }

    /// Store `record` under `label`, replacing the account with that label if
    /// one exists. The first account of a provider becomes active; later ones
    /// are held in standby until selected.
    pub fn upsert_provider_account(
        &mut self,
        provider_id: &str,
        label: &str,
        record: ProviderAuthRecord,
    ) {
        let has_active = self.providers.contains_key(provider_id);
        if !has_active || self.active_label(provider_id) == label {
            self.set_provider_record(provider_id, record);
            self.set_active_label(provider_id, label);
            return;
        }
        let mut record = record;
        record.credential_subject = self
            .standby
            .get(provider_id)
            .and_then(|accounts| accounts.get(label))
            .and_then(|existing| existing.credential_subject.clone());
        record.ensure_credential_subject();
        self.standby
            .entry(provider_id.to_string())
            .or_default()
            .insert(label.to_string(), record);
    }

    fn set_active_label(&mut self, provider_id: &str, label: &str) {
        if label == DEFAULT_ACCOUNT_LABEL {
            self.active_labels.remove(provider_id);
        } else {
            self.active_labels
                .insert(provider_id.to_string(), label.to_string());
        }
    }

    /// Make the account stored under `label` the active one. Returns `false`
    /// if the provider has no such account.
    pub fn switch_provider_account(&mut self, provider_id: &str, label: &str) -> bool {
        if self.providers.contains_key(provider_id) && self.active_label(provider_id) == label {
            return true;
        }
        let Some(chosen) = self
            .standby
            .get_mut(provider_id)
            .and_then(|accounts| accounts.remove(label))
        else {
            return false;
        };
        let previous_label = self.active_label(provider_id);
        if let Some(previous) = self.providers.insert(provider_id.to_string(), chosen) {
            self.standby
                .entry(provider_id.to_string())
                .or_default()
                .insert(previous_label, previous);
        }
        self.set_active_label(provider_id, label);
        true
    }

    /// Remove one account. Removing the active account promotes the first
    /// standby account by label. Returns `false` if the label is unknown.
    pub fn remove_provider_account(&mut self, provider_id: &str, label: &str) -> bool {
        let is_active =
            self.providers.contains_key(provider_id) && self.active_label(provider_id) == label;
        if is_active {
            self.providers.remove(provider_id);
            self.active_labels.remove(provider_id);
            let next = self
                .standby
                .get(provider_id)
                .and_then(|accounts| accounts.keys().next().cloned());
            if let Some(next) = next {
                self.switch_provider_account(provider_id, &next);
            }
        } else {
            let removed = self
                .standby
                .get_mut(provider_id)
                .and_then(|accounts| accounts.remove(label))
                .is_some();
            if !removed {
                return false;
            }
        }
        if self
            .standby
            .get(provider_id)
            .is_some_and(BTreeMap::is_empty)
        {
            self.standby.remove(provider_id);
        }
        true
    }

    pub fn normalized_provider_records(&self) -> HashMap<String, ProviderAuthRecord> {
        let mut providers = self.providers.clone();
        for record in providers.values_mut() {
            record.ensure_credential_subject();
        }
        providers
    }

    pub fn normalized(&self) -> Self {
        let mut standby = self.standby.clone();
        standby.retain(|_, accounts| !accounts.is_empty());
        for record in standby.values_mut().flat_map(BTreeMap::values_mut) {
            record.ensure_credential_subject();
        }
        Self {
            providers: self.normalized_provider_records(),
            standby,
            active_labels: self.active_labels.clone(),
        }
    }
}
