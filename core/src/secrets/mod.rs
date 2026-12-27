// Ported from codex-rs/secrets (Apache-2.0, OpenAI)
// NOTICE: This file contains code derived from the OpenAI Codex project.
// Changes: removed codex-git-utils dependency, renamed service constant.

use std::fmt;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use sha2::Digest;
use sha2::Sha256;

pub mod cli;
pub(crate) mod envelope;
mod local;
pub(crate) mod private_fs;
pub mod recovery;
/// Also the last line of defence for the log file, which is why it is reachable
/// outside this module (`logging::redact`).
pub(crate) mod sanitizer;
pub mod vault_state;

pub use envelope::{PlatformBiometricProvider, PlatformBiometricSlotDescriptor, SecretKeyBytes};
pub use local::{LocalSecretsBackend, inspect_biometric_slot_on_disk, inspect_vault_slots_on_disk};

use crate::keyring::{DefaultKeyringStore, KeyringStore};

const KEYRING_SERVICE: &str = "meridian";

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SecretName(String);

impl SecretName {
    pub fn new(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        anyhow::ensure!(!trimmed.is_empty(), "secret name must not be empty");
        anyhow::ensure!(
            trimmed
                .chars()
                .all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit() || ch == '_'),
            "secret name must contain only A-Z, 0-9, or _"
        );
        Ok(Self(trimmed.to_string()))
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl fmt::Display for SecretName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SecretScope {
    Global,
    /// Per-project secrets, ported from Codex; everything stored today is
    /// `Global`.
    #[allow(dead_code)]
    Environment(String),
}

impl SecretScope {
    #[allow(dead_code)]
    pub fn environment(environment_id: impl Into<String>) -> Result<Self> {
        let env_id = environment_id.into();
        let trimmed = env_id.trim();
        anyhow::ensure!(!trimmed.is_empty(), "environment id must not be empty");
        Ok(Self::Environment(trimmed.to_string()))
    }

    pub fn canonical_key(&self, name: &SecretName) -> String {
        match self {
            Self::Global => format!("global/{}", name.as_str()),
            Self::Environment(environment_id) => {
                format!("env/{environment_id}/{}", name.as_str())
            }
        }
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretListEntry {
    pub scope: SecretScope,
    pub name: SecretName,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VaultSlotKdfKind {
    KeyringHkdfSha256,
    PassphraseScrypt,
    WindowsTpmHello,
    WindowsDpapiHello,
    AndroidBiometricKeystore,
    MacosTouchIdKeychain,
}

impl VaultSlotKdfKind {
    pub const fn is_biometric(self) -> bool {
        matches!(
            self,
            Self::WindowsTpmHello
                | Self::WindowsDpapiHello
                | Self::AndroidBiometricKeystore
                | Self::MacosTouchIdKeychain
        )
    }

    pub const fn biometric_provider(self) -> Option<PlatformBiometricProvider> {
        match self {
            Self::WindowsTpmHello => Some(PlatformBiometricProvider::WindowsTpmHello),
            Self::WindowsDpapiHello => Some(PlatformBiometricProvider::WindowsDpapiHello),
            Self::AndroidBiometricKeystore => Some(PlatformBiometricProvider::AndroidBiometricKeystore),
            Self::MacosTouchIdKeychain => Some(PlatformBiometricProvider::MacosTouchIdKeychain),
            Self::KeyringHkdfSha256 | Self::PassphraseScrypt => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VaultSlotSummary {
    pub id: String,
    pub kdf_kind: VaultSlotKdfKind,
}

pub struct VaultDekOutcome {
    pub dek: SecretKeyBytes,
    pub created: bool,
}

#[async_trait::async_trait]
pub trait SecretsBackend: Send + Sync {
    async fn set(&self, scope: &SecretScope, name: &SecretName, value: &str) -> Result<()>;
    async fn get(&self, scope: &SecretScope, name: &SecretName) -> Result<Option<String>>;
    async fn delete(&self, scope: &SecretScope, name: &SecretName) -> Result<bool>;
    /// No secrets-listing UI yet; ported store contract.
    #[allow(dead_code)]
    async fn list(&self, scope_filter: Option<&SecretScope>) -> Result<Vec<SecretListEntry>>;

    async fn ensure_vault_dek(&self) -> Result<VaultDekOutcome> {
        anyhow::bail!("this secrets backend does not manage a local encrypted vault DEK")
    }

    async fn read_vault_dek(&self) -> Result<Option<SecretKeyBytes>> {
        anyhow::bail!("this secrets backend does not manage a local encrypted vault DEK")
    }

    async fn rebind_primary_slot_with_dek(&self, _dek: &SecretKeyBytes) -> Result<()> {
        anyhow::bail!("this secrets backend does not support vault slot rebinding")
    }

    async fn list_vault_slots(&self) -> Result<Vec<VaultSlotSummary>> {
        Ok(Vec::new())
    }

    fn clear_in_memory_secrets(&self) {}

    async fn enable_passphrase_lock(&self, _new_passphrase: &str) -> Result<Arc<SecretsManager>> {
        anyhow::bail!("this secrets backend does not support interactive passphrase lock")
    }

    async fn change_passphrase(&self, _current_passphrase: &str, _new_passphrase: &str) -> Result<Arc<SecretsManager>> {
        anyhow::bail!("this secrets backend does not support interactive passphrase lock")
    }

    async fn disable_passphrase_lock(&self, _current_passphrase: &str) -> Result<Arc<SecretsManager>> {
        anyhow::bail!("this secrets backend does not support interactive passphrase lock")
    }

    async fn enable_biometric_lock(
        &self,
        _provider: PlatformBiometricProvider,
        _key_id: String,
        _wrapped_kek: String,
        _unwrapped_kek_secret: zeroize::Zeroizing<[u8; 32]>,
    ) -> Result<Arc<SecretsManager>> {
        anyhow::bail!("this secrets backend does not support platform biometric lock")
    }

    async fn disable_biometric_lock(
        &self,
        _current_passphrase: Option<&str>,
    ) -> Result<(Option<PlatformBiometricSlotDescriptor>, Arc<SecretsManager>)> {
        anyhow::bail!("this secrets backend does not support platform biometric lock")
    }
}

#[derive(Clone)]
pub struct SecretsManager {
    backend: Arc<dyn SecretsBackend>,
}

impl SecretsManager {
    pub fn new(data_dir: PathBuf) -> Self {
        let keyring_store: Arc<dyn KeyringStore> = Arc::new(DefaultKeyringStore);
        let backend: Arc<dyn SecretsBackend> = Arc::new(LocalSecretsBackend::new(data_dir, keyring_store));
        Self { backend }
    }

    #[allow(dead_code)]
    pub fn new_with_keyring_store(data_dir: PathBuf, keyring_store: Arc<dyn KeyringStore>) -> Self {
        let backend: Arc<dyn SecretsBackend> = Arc::new(LocalSecretsBackend::new(data_dir, keyring_store));
        Self { backend }
    }

    /// Construct a [`SecretsManager`] backed by a caller-supplied async backend
    /// (for example, a database-backed encrypted store in a multi-tenant server).
    pub fn with_backend(backend: Arc<dyn SecretsBackend>) -> Self {
        Self { backend }
    }

    pub async fn set(&self, scope: &SecretScope, name: &SecretName, value: &str) -> Result<()> {
        self.backend.set(scope, name, value).await
    }

    pub async fn get(&self, scope: &SecretScope, name: &SecretName) -> Result<Option<String>> {
        self.backend.get(scope, name).await
    }

    pub async fn delete(&self, scope: &SecretScope, name: &SecretName) -> Result<bool> {
        self.backend.delete(scope, name).await
    }

    #[allow(dead_code)]
    pub async fn list(&self, scope_filter: Option<&SecretScope>) -> Result<Vec<SecretListEntry>> {
        self.backend.list(scope_filter).await
    }

    /// Ensure `local.vault` exists and return its 256-bit Master DEK.
    pub async fn ensure_vault_dek(&self) -> Result<VaultDekOutcome> {
        self.backend.ensure_vault_dek().await
    }

    /// Return the 256-bit Master DEK if `local.vault` (or legacy `local.age`)
    /// exists on disk, or `None` if no vault has been initialized yet.
    pub async fn read_vault_dek(&self) -> Result<Option<SecretKeyBytes>> {
        self.backend.read_vault_dek().await
    }

    /// Re-bind the primary OS keyring / passphrase slot in `local.vault` using a
    /// verified Master DEK (e.g., decoded from the user's Recovery Key).
    pub async fn rebind_primary_slot_with_dek(&self, dek: &SecretKeyBytes) -> Result<()> {
        self.backend.rebind_primary_slot_with_dek(dek).await
    }

    /// Read non-secret key slot metadata from `local.vault`.
    pub async fn list_vault_slots(&self) -> Result<Vec<VaultSlotSummary>> {
        self.backend.list_vault_slots().await
    }

    /// Zeroize any cached passphrase or scrypt KEK held in process memory.
    pub fn clear_in_memory_secrets(&self) {
        self.backend.clear_in_memory_secrets();
    }

    /// Enable interactive passphrase lock by wrapping the active Master DEK
    /// into a `PassphraseScrypt` slot and removing the silent `os-keyring` slot.
    pub async fn enable_passphrase_lock(&self, new_passphrase: &str) -> Result<Arc<SecretsManager>> {
        self.backend.enable_passphrase_lock(new_passphrase).await
    }

    /// Rotate the interactive `PassphraseScrypt` slot after verifying the current passphrase.
    pub async fn change_passphrase(
        &self,
        current_passphrase: &str,
        new_passphrase: &str,
    ) -> Result<Arc<SecretsManager>> {
        self.backend.change_passphrase(current_passphrase, new_passphrase).await
    }

    /// Disable interactive passphrase lock after verifying the current passphrase,
    /// restoring a fresh silent `os-keyring` slot (or keeping an active biometric
    /// slot if one is enrolled).
    pub async fn disable_passphrase_lock(&self, current_passphrase: &str) -> Result<Arc<SecretsManager>> {
        self.backend.disable_passphrase_lock(current_passphrase).await
    }

    /// Enroll a hardware/platform biometric slot wrapping the active Master DEK
    /// and remove any silent `os-keyring` slot.
    pub async fn enable_biometric_lock(
        &self,
        provider: PlatformBiometricProvider,
        key_id: String,
        wrapped_kek: String,
        unwrapped_kek_secret: zeroize::Zeroizing<[u8; 32]>,
    ) -> Result<Arc<SecretsManager>> {
        self.backend
            .enable_biometric_lock(provider, key_id, wrapped_kek, unwrapped_kek_secret)
            .await
    }

    /// Remove the platform biometric slot, returning its prior descriptor so the
    /// OS hardware key can be deleted, plus a rebound [`SecretsManager`].
    pub async fn disable_biometric_lock(
        &self,
        current_passphrase: Option<&str>,
    ) -> Result<(Option<PlatformBiometricSlotDescriptor>, Arc<SecretsManager>)> {
        self.backend.disable_biometric_lock(current_passphrase).await
    }
}

/// Unlock an encrypted vault on disk with a user-supplied passphrase and return
/// a [`SecretsManager`] ready for `bootstrap_with_secrets`.
pub async fn unlock_vault_with_passphrase(data_dir: PathBuf, passphrase: String) -> Result<Arc<SecretsManager>> {
    let passphrase = zeroize::Zeroizing::new(passphrase);
    tokio::task::spawn_blocking(move || local::unlock_vault_with_passphrase_sync(data_dir, &passphrase))
        .await
        .map_err(|e| anyhow::anyhow!("vault unlock task failed: {e}"))?
}

/// Unlock an encrypted vault on disk using a hardware/biometric-unwrapped
/// 256-bit slot KEK secret and return a [`SecretsManager`] ready for
/// `bootstrap_with_secrets`.
pub async fn unlock_vault_with_biometric_secret(
    data_dir: PathBuf,
    provider: PlatformBiometricProvider,
    unwrapped_kek_secret: zeroize::Zeroizing<[u8; 32]>,
) -> Result<Arc<SecretsManager>> {
    tokio::task::spawn_blocking(move || {
        local::unlock_vault_with_biometric_secret_sync(data_dir, provider, unwrapped_kek_secret)
    })
    .await
    .map_err(|e| anyhow::anyhow!("vault biometric unlock task failed: {e}"))?
}

/// Recover an encrypted vault using a Recovery Key: verifies the key against
/// `meridian.db`, re-binds `local.vault` to either `new_passphrase` or a fresh
/// OS keyring entry, updates `vault-state.json`, and returns a ready
/// [`SecretsManager`].
pub async fn recover_vault_with_recovery_key(
    data_dir: PathBuf,
    recovery_key: String,
    new_passphrase: Option<String>,
) -> Result<Arc<SecretsManager>> {
    let recovery_key = zeroize::Zeroizing::new(recovery_key);
    let dek = recovery::decode_recovery_key(&recovery_key).map_err(anyhow::Error::msg)?;
    let db_path = data_dir.join("meridian.db");
    let db_key = crate::db::sea::cipher::DbKey::from_master_dek(&dek).map_err(anyhow::Error::msg)?;
    if db_path.exists()
        && crate::db::sea::cipher::inspect_db_file(&db_path)? == crate::db::sea::cipher::DbFileState::Encrypted
    {
        crate::db::sea::cipher::verify_encrypted_db(&db_path, &db_key)
            .await
            .map_err(|e| anyhow::anyhow!("Recovery Key did not match the encrypted database: {e}"))?;
    }
    let fingerprint = recovery::dek_fingerprint(&dek);
    let has_passphrase = new_passphrase.is_some();
    let new_passphrase = new_passphrase.map(zeroize::Zeroizing::new);
    let data_dir_clone = data_dir.clone();
    let mgr = tokio::task::spawn_blocking(move || {
        let os_keyring: Arc<dyn KeyringStore> = Arc::new(DefaultKeyringStore);
        local::recover_vault_with_dek_sync(
            data_dir_clone,
            &dek,
            new_passphrase.as_deref().map(String::as_str),
            os_keyring,
        )
    })
    .await
    .map_err(|e| anyhow::anyhow!("vault recovery task failed: {e}"))??;

    // Preserve prior lock settings while updating passphrase_enabled / biometric_enabled / lock_on_startup cleanly.
    let prior = vault_state::read_vault_state(&data_dir).ok().flatten();
    let mut policy = prior.as_ref().map(|s| s.lock_policy.clone()).unwrap_or_default();
    policy.passphrase_enabled = has_passphrase;
    policy.biometric_enabled = false;
    policy.lock_on_startup = has_passphrase;
    let backed_up_at = prior
        .filter(|s| s.dek_fingerprint == fingerprint)
        .and_then(|s| s.recovery_key_backed_up_at)
        .or_else(|| Some(crate::util::now_ms()));
    let next_state = vault_state::VaultStateMetadata::new_encrypted_with_policy(fingerprint, backed_up_at, policy);
    vault_state::write_vault_state(&data_dir, &next_state)?;
    Ok(mgr)
}

/// Pairs with `SecretScope::Environment`, which nothing constructs yet.
#[allow(dead_code)]
pub fn environment_id_from_path(path: &Path) -> String {
    let canonical = path
        .canonicalize()
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned();
    let mut hasher = Sha256::new();
    hasher.update(canonical.as_bytes());
    let digest = hasher.finalize();
    let hex = digest.iter().fold(String::with_capacity(64), |mut acc, byte| {
        use std::fmt::Write;
        let _ = write!(acc, "{byte:02x}");
        acc
    });
    let short = hex.get(..12).unwrap_or(hex.as_str());
    format!("env-{short}")
}

/// Derive a total, collision-free [`SecretName`] for an arbitrary entity ID.
///
/// Uses the first 16 bytes (128 bits, 32 uppercase hex chars) of `SHA-256(id)`
/// so any valid UTF-8 SQLite primary key (UUID, slug, mixed-case, punctuation)
/// maps deterministically onto `[A-Z0-9_]` without collision or panics.
pub fn derived_id_secret_name(prefix: &str, id: &str, suffix: &str) -> SecretName {
    let digest = Sha256::digest(id.as_bytes());
    let mut hex = String::with_capacity(32);
    for byte in &digest[..16] {
        use std::fmt::Write;
        let _ = write!(hex, "{byte:02X}");
    }
    SecretName::new(&format!("{prefix}_{hex}_{suffix}")).expect("derived secret name uses only A-Z, 0-9, and _")
}

pub(crate) fn compute_keyring_account(_data_dir: &Path) -> String {
    // Use a fixed account name so that release and dev builds share the same
    // passphrase when they share the same app_data_dir. Previously this was
    // based on the canonicalized data_dir path hash, which broke when the
    // binary location differed between builds.
    "secrets|meridian".to_string()
}

pub(crate) fn keyring_service() -> &'static str {
    KEYRING_SERVICE
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_secret_name_valid() {
        let name = SecretName::new("API_KEY").unwrap();
        assert_eq!(name.as_str(), "API_KEY");
    }

    #[test]
    fn test_secret_name_rejects_empty() {
        assert!(SecretName::new("").is_err());
        assert!(SecretName::new("   ").is_err());
    }

    #[test]
    fn test_secret_name_rejects_lowercase() {
        assert!(SecretName::new("api_key").is_err());
    }

    #[test]
    fn test_secret_name_trims_whitespace() {
        let name = SecretName::new("  API_KEY  ").unwrap();
        assert_eq!(name.as_str(), "API_KEY");
    }

    #[test]
    fn test_scope_canonical_key_global() {
        let name = SecretName::new("API_KEY").unwrap();
        assert_eq!(SecretScope::Global.canonical_key(&name), "global/API_KEY");
    }

    #[test]
    fn test_scope_canonical_key_env() {
        let name = SecretName::new("API_KEY").unwrap();
        let scope = SecretScope::Environment("env-abc".into());
        assert_eq!(scope.canonical_key(&name), "env/env-abc/API_KEY");
    }

    #[test]
    fn test_keyring_service_is_meridian() {
        assert_eq!(keyring_service(), "meridian");
    }

    #[tokio::test]
    async fn custom_async_backend_works_through_secrets_manager() {
        use std::collections::HashMap;
        use tokio::sync::Mutex;

        #[derive(Default)]
        struct InMemoryAsyncBackend {
            entries: Mutex<HashMap<(SecretScope, SecretName), String>>,
        }

        #[async_trait::async_trait]
        impl SecretsBackend for InMemoryAsyncBackend {
            async fn set(&self, scope: &SecretScope, name: &SecretName, value: &str) -> Result<()> {
                self.entries
                    .lock()
                    .await
                    .insert((scope.clone(), name.clone()), value.to_string());
                Ok(())
            }

            async fn get(&self, scope: &SecretScope, name: &SecretName) -> Result<Option<String>> {
                Ok(self.entries.lock().await.get(&(scope.clone(), name.clone())).cloned())
            }

            async fn delete(&self, scope: &SecretScope, name: &SecretName) -> Result<bool> {
                Ok(self
                    .entries
                    .lock()
                    .await
                    .remove(&(scope.clone(), name.clone()))
                    .is_some())
            }

            async fn list(&self, scope_filter: Option<&SecretScope>) -> Result<Vec<SecretListEntry>> {
                Ok(self
                    .entries
                    .lock()
                    .await
                    .keys()
                    .filter(|(scope, _)| scope_filter.is_none_or(|wanted| wanted == scope))
                    .map(|(scope, name)| SecretListEntry {
                        scope: scope.clone(),
                        name: name.clone(),
                    })
                    .collect())
            }
        }

        let manager = SecretsManager::with_backend(Arc::new(InMemoryAsyncBackend::default()));
        let key = SecretName::new("PROVIDER_OPENAI_KEY").unwrap();
        manager.set(&SecretScope::Global, &key, "sk-async").await.unwrap();
        assert_eq!(
            manager.get(&SecretScope::Global, &key).await.unwrap().as_deref(),
            Some("sk-async")
        );
        assert_eq!(manager.list(Some(&SecretScope::Global)).await.unwrap().len(), 1);
        assert!(manager.delete(&SecretScope::Global, &key).await.unwrap());
        assert_eq!(manager.get(&SecretScope::Global, &key).await.unwrap(), None);
    }
}
