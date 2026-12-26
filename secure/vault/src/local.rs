use std::collections::BTreeMap;
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::sync::atomic::Ordering;
use std::sync::atomic::compiler_fence;

use age::decrypt;
use age::encrypt;
use age::scrypt::Identity as ScryptIdentity;
use age::scrypt::Recipient as ScryptRecipient;
use age::secrecy::ExposeSecret;
use age::secrecy::SecretString;
use anyhow::Context;
use anyhow::Result;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use rand::TryRng;
use rand::rngs::SysRng;
use serde::Deserialize;
use serde::Serialize;
use tracing::warn;
use zeroize::Zeroize;
use zeroize::Zeroizing;

use super::SecretListEntry;
use super::SecretName;
use super::SecretScope;
use super::SecretsBackend;
use super::custody;
use super::custody::VaultCustodian;
use super::custody::VaultSources;

const SECRETS_VERSION: u8 = 2;
const LOCAL_SECRETS_FILENAME: &str = "local.age";
const GENERATED_KEY_BYTES: usize = 32;
/// Stretching adds nothing to a random 256-bit key, only a delay at every start.
const GENERATED_KEY_LOG_N: u8 = 10;

#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
struct SecretsFile {
    version: u8,
    secrets: BTreeMap<String, String>,
    #[serde(default)]
    // A null record marks a deleted credential in vault schema v2.
    credentials: BTreeMap<String, Option<String>>,
}

impl SecretsFile {
    fn new_empty() -> Self {
        Self {
            version: SECRETS_VERSION,
            secrets: BTreeMap::new(),
            credentials: BTreeMap::new(),
        }
    }
}

impl Drop for SecretsFile {
    fn drop(&mut self) {
        for value in self
            .secrets
            .values_mut()
            .chain(self.credentials.values_mut().flatten())
        {
            value.zeroize();
        }
    }
}

impl std::fmt::Debug for SecretsFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretsFile")
            .field("version", &self.version)
            .finish_non_exhaustive()
    }
}

#[derive(Default)]
struct VaultState {
    passphrase: Option<SecretString>,
    volatile: Option<String>,
    snapshot: Option<(Vec<u8>, SecretsFile)>,
}

// The unlock key belongs to the process, not a particular caller. A snapshot is
// reused only while the encrypted bytes on disk are unchanged, so other
// processes' rotations and deletions are observed without another Keychain read.
static VAULTS: LazyLock<Mutex<HashMap<PathBuf, Arc<Mutex<VaultState>>>>> =
    LazyLock::new(Mutex::default);

#[derive(Clone)]
pub struct LocalSecretsBackend {
    chaos_home: PathBuf,
    custodian: Arc<Result<VaultCustodian, String>>,
    state: Arc<Mutex<VaultState>>,
}

impl std::fmt::Debug for LocalSecretsBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalSecretsBackend")
            .field("chaos_home", &self.chaos_home)
            .finish_non_exhaustive()
    }
}

impl LocalSecretsBackend {
    /// Open the process-shared vault. No Keychain access until a value is used.
    pub fn shared(chaos_home: PathBuf) -> Self {
        let home = chaos_home.canonicalize().unwrap_or(chaos_home);
        let state = VAULTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(home.clone())
            .or_default()
            .clone();
        #[cfg(any(test, feature = "testing"))]
        let sources = crate::testing::isolated_sources(&home)
            .unwrap_or_else(|| custody::platform_sources(&home));
        #[cfg(not(any(test, feature = "testing")))]
        let sources = custody::platform_sources(&home);
        Self {
            custodian: Self::custodian(sources),
            chaos_home: home,
            state,
        }
    }

    /// A vault of its own over `sources`, sharing no unlock state.
    pub fn new(chaos_home: PathBuf, sources: VaultSources) -> Self {
        Self {
            chaos_home,
            custodian: Self::custodian(sources),
            state: Arc::new(Mutex::new(VaultState::default())),
        }
    }

    fn custodian(sources: VaultSources) -> Arc<Result<VaultCustodian, String>> {
        Arc::new(custody::custodian(sources).map_err(|error| format!("{error:#}")))
    }

    pub fn set(&self, scope: &SecretScope, name: &SecretName, value: &str) -> Result<()> {
        anyhow::ensure!(!value.is_empty(), "secret value must not be empty");
        let canonical_key = scope.canonical_key(name);
        self.update(|file| {
            file.secrets
                .insert(canonical_key, value.to_string())
                .zeroize();
        })
    }

    pub fn get(&self, scope: &SecretScope, name: &SecretName) -> Result<Option<String>> {
        let canonical_key = scope.canonical_key(name);
        let file = self.load_file()?;
        Ok(file.secrets.get(&canonical_key).cloned())
    }

    pub fn delete(&self, scope: &SecretScope, name: &SecretName) -> Result<bool> {
        let canonical_key = scope.canonical_key(name);
        self.update(|file| {
            let mut removed = file.secrets.remove(&canonical_key);
            let existed = removed.is_some();
            removed.zeroize();
            existed
        })
    }

    /// Internal credentials are separate from operator-managed named secrets.
    pub fn load_credential(&self, key: &str) -> Result<Option<String>> {
        Ok(self.load_file()?.credentials.get(key).cloned().flatten())
    }

    /// Check a batch against one vault snapshot without returning credential values.
    pub fn credential_presence(&self, keys: &[String]) -> Result<Vec<bool>> {
        let file = self.load_file()?;
        Ok(keys
            .iter()
            .map(|key| file.credentials.get(key).is_some_and(Option::is_some))
            .collect())
    }

    pub fn save_credential(&self, key: &str, value: &str) -> Result<()> {
        self.update(|file| {
            file.credentials
                .insert(key.to_owned(), Some(value.to_owned()))
                .zeroize();
        })
    }

    pub fn delete_credential(&self, key: &str) -> Result<bool> {
        self.update(|file| {
            let mut removed = file.credentials.insert(key.to_owned(), None).flatten();
            let existed = removed.is_some();
            removed.zeroize();
            existed
        })
    }

    pub fn list(&self, scope_filter: Option<&SecretScope>) -> Result<Vec<SecretListEntry>> {
        let file = self.load_file()?;
        let mut entries = Vec::new();
        for canonical_key in file.secrets.keys() {
            let Some(entry) = parse_canonical_key(canonical_key) else {
                warn!("skipping invalid canonical secret key: {canonical_key}");
                continue;
            };
            if let Some(scope) = scope_filter
                && entry.scope != *scope
            {
                continue;
            }
            entries.push(entry);
        }
        Ok(entries)
    }

    fn secrets_dir(&self) -> PathBuf {
        self.chaos_home.join("secrets")
    }

    fn secrets_path(&self) -> PathBuf {
        self.secrets_dir().join(LOCAL_SECRETS_FILENAME)
    }

    fn load_file(&self) -> Result<SecretsFile> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("vault lock poisoned"))?;
        if !self.secrets_path().try_exists()? {
            state.snapshot = None;
            return Ok(SecretsFile::new_empty());
        }
        let _lock = self.lock_file()?;
        self.read_locked(&mut state)
    }

    fn lock_file(&self) -> Result<fs::File> {
        use std::os::unix::fs::DirBuilderExt;
        use std::os::unix::fs::OpenOptionsExt;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(self.secrets_dir())?;
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(self.secrets_dir().join(".lock"))?;
        lock.lock().context("failed to lock credential vault")?;
        Ok(lock)
    }

    fn update<T>(&self, edit: impl FnOnce(&mut SecretsFile) -> T) -> Result<T> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("vault lock poisoned"))?;
        let _lock = self.lock_file()?;
        let mut file = self.read_locked(&mut state)?;
        let before = file.clone();
        let result = edit(&mut file);
        if file != before {
            self.write_locked(&mut state, file)?;
        }
        Ok(result)
    }

    fn read_locked(&self, state: &mut VaultState) -> Result<SecretsFile> {
        let path = self.secrets_path();
        if !path.try_exists()? {
            state.snapshot = None;
            return Ok(SecretsFile::new_empty());
        }

        let ciphertext = fs::read(&path)
            .with_context(|| format!("failed to read secrets file at {}", path.display()))?;
        if let Some((previous, file)) = &state.snapshot
            && previous == &ciphertext
        {
            return Ok(file.clone());
        }
        let passphrase = self.passphrase(state, false)?;
        let plaintext = Zeroizing::new(decrypt_with_passphrase(&ciphertext, &passphrase)?);
        let mut parsed: SecretsFile = serde_json::from_slice(&plaintext)
            .map_err(|_| anyhow::anyhow!("invalid decrypted credential vault contents"))?;
        if parsed.version == 0 {
            parsed.version = SECRETS_VERSION;
        }
        anyhow::ensure!(
            parsed.version <= SECRETS_VERSION,
            "secrets file version {} is newer than supported version {}",
            parsed.version,
            SECRETS_VERSION
        );
        state.snapshot = Some((ciphertext, parsed.clone()));
        Ok(parsed)
    }

    #[cfg(test)]
    fn save_file(&self, file: &SecretsFile) -> Result<()> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("vault lock poisoned"))?;
        let _lock = self.lock_file()?;
        self.write_locked(&mut state, file.clone())
    }

    fn write_locked(&self, state: &mut VaultState, mut file: SecretsFile) -> Result<()> {
        let sealed = self.secrets_path().try_exists()?;
        if !sealed {
            state.passphrase = None;
            state.volatile = None;
        }
        let passphrase = self.passphrase(state, !sealed)?;
        if sealed {
            let earlier = state.volatile.take();
            state.volatile = custody::recheck(self.key_custodian()?, &passphrase, earlier);
        }
        if let Some(volatile) = &state.volatile {
            anyhow::bail!("refusing to write the credential vault: {volatile}");
        }
        file.version = file.version.max(SECRETS_VERSION);
        let plaintext =
            Zeroizing::new(serde_json::to_vec(&file).context("failed to serialize secrets file")?);
        let ciphertext = encrypt_with_passphrase(&plaintext, &passphrase)?;
        let path = self.secrets_path();
        write_file_atomically(&path, &ciphertext)?;
        state.snapshot = Some((ciphertext, file));
        Ok(())
    }

    fn key_custodian(&self) -> Result<&VaultCustodian> {
        self.custodian
            .as_ref()
            .as_ref()
            .map_err(|error| anyhow::anyhow!("{error}"))
    }

    fn passphrase(&self, state: &mut VaultState, create: bool) -> Result<SecretString> {
        if let Some(key) = &state.passphrase {
            return Ok(key.clone());
        }
        let unlocked = custody::unlock(
            self.key_custodian()?,
            &self.secrets_path(),
            create,
            generate_passphrase,
            |ciphertext, passphrase| {
                decrypt_with_passphrase(ciphertext, passphrase)
                    .map(Zeroizing::new)
                    .is_ok()
            },
        )?;
        state.volatile = unlocked.volatile;
        state.passphrase = Some(unlocked.passphrase.clone());
        Ok(unlocked.passphrase)
    }
}

impl SecretsBackend for LocalSecretsBackend {
    fn set(&self, scope: &SecretScope, name: &SecretName, value: &str) -> Result<()> {
        LocalSecretsBackend::set(self, scope, name, value)
    }

    fn get(&self, scope: &SecretScope, name: &SecretName) -> Result<Option<String>> {
        LocalSecretsBackend::get(self, scope, name)
    }

    fn delete(&self, scope: &SecretScope, name: &SecretName) -> Result<bool> {
        LocalSecretsBackend::delete(self, scope, name)
    }

    fn list(&self, scope_filter: Option<&SecretScope>) -> Result<Vec<SecretListEntry>> {
        LocalSecretsBackend::list(self, scope_filter)
    }
}

fn write_file_atomically(path: &Path, contents: &[u8]) -> Result<()> {
    let dir = path.parent().with_context(|| {
        format!(
            "failed to compute parent directory for secrets file at {}",
            path.display()
        )
    })?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(contents)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)
        .context("failed to replace encrypted credential vault")?;
    fs::File::open(dir)?.sync_all()?;
    Ok(())
}

fn generate_passphrase() -> Result<SecretString> {
    let mut bytes = [0_u8; GENERATED_KEY_BYTES];
    let mut rng = SysRng;
    rng.try_fill_bytes(&mut bytes)
        .context("failed to generate random secrets key")?;
    // Base64 keeps the keyring payload ASCII-safe without reducing entropy.
    let encoded = BASE64_STANDARD.encode(bytes);
    wipe_bytes(&mut bytes);
    Ok(SecretString::from(encoded))
}

fn wipe_bytes(bytes: &mut [u8]) {
    for byte in bytes {
        // Volatile writes make it much harder for the compiler to elide the wipe.
        // SAFETY: `byte` is a valid mutable reference into `bytes`.
        unsafe { std::ptr::write_volatile(byte, 0) };
    }
    compiler_fence(Ordering::SeqCst);
}

/// An operator can provision any string as the key; those may be guessable and
/// keep the calibrated work factor.
fn is_generated_key(passphrase: &SecretString) -> bool {
    BASE64_STANDARD
        .decode(passphrase.expose_secret())
        .map(Zeroizing::new)
        .is_ok_and(|key| key.len() == GENERATED_KEY_BYTES)
}

fn encrypt_with_passphrase(plaintext: &[u8], passphrase: &SecretString) -> Result<Vec<u8>> {
    let mut recipient = ScryptRecipient::new(passphrase.clone());
    if is_generated_key(passphrase) {
        recipient.set_work_factor(GENERATED_KEY_LOG_N);
    }
    encrypt(&recipient, plaintext).context("failed to encrypt secrets file")
}

fn decrypt_with_passphrase(ciphertext: &[u8], passphrase: &SecretString) -> Result<Vec<u8>> {
    let identity = ScryptIdentity::new(passphrase.clone());
    decrypt(&identity, ciphertext).context("failed to decrypt secrets file")
}

fn parse_canonical_key(canonical_key: &str) -> Option<SecretListEntry> {
    let mut parts = canonical_key.split('/');
    let scope_kind = parts.next()?;
    match scope_kind {
        "global" => {
            let name = parts.next()?;
            if parts.next().is_some() {
                return None;
            }
            let name = SecretName::new(name).ok()?;
            Some(SecretListEntry {
                scope: SecretScope::Global,
                name,
            })
        }
        "env" => {
            let environment_id = parts.next()?;
            let name = parts.next()?;
            if parts.next().is_some() {
                return None;
            }
            let name = SecretName::new(name).ok()?;
            let scope = SecretScope::environment(environment_id.to_string()).ok()?;
            Some(SecretListEntry { scope, name })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests;
