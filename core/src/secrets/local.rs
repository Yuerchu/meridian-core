// Originally ported from codex-rs/secrets/local.rs (Apache-2.0, OpenAI),
// upgraded to a v2 multi-slot AEAD envelope (`local.vault`) with zeroized
// on-demand decryption and seamless one-time migration from legacy `local.age`.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use age::decrypt as age_decrypt;
use age::scrypt::Identity as AgeScryptIdentity;
use age::secrecy::SecretString as AgeSecretString;
use anyhow::{Context, Result, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use rand::TryRng;
use rand::rngs::SysRng;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};
use zeroize::{Zeroize, Zeroizing};

use super::envelope::{
    DEFAULT_KEYRING_SLOT_ID, KekCache, KeySlot, KeySlotKdf, PLATFORM_BIOMETRIC_SLOT_ID, PlatformBiometricProvider,
    PlatformBiometricSlotDescriptor, SecretKeyBytes, USER_PASSPHRASE_SLOT_ID, VaultEnvelope, build_key_slot,
    build_platform_biometric_slot, find_platform_biometric_slot, open_vault, open_vault_with_dek,
    primary_slot_id_for_kind, reseal_payload, seal_new_vault, seal_new_vault_returning_dek, seal_new_vault_with_dek,
};
use super::private_fs::{create_private_dir_all, write_private_atomically};
use super::{
    SecretListEntry, SecretName, SecretScope, SecretsBackend, SecretsManager, VaultDekOutcome, VaultSlotKdfKind,
    VaultSlotSummary, compute_keyring_account, keyring_service,
};
use crate::keyring::{
    DefaultKeyringStore, KeyMaterialKind, KeyringStore, SessionBiometricSecretStore, SuppliedPassphraseStore,
};

const SECRETS_SCHEMA_VERSION: u8 = 1;
const LOCAL_VAULT_FILENAME: &str = "local.vault";
const LEGACY_AGE_FILENAME: &str = "local.age";

#[derive(Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct SecretsFile {
    version: u8,
    secrets: BTreeMap<String, String>,
}

impl SecretsFile {
    fn new_empty() -> Self {
        Self {
            version: SECRETS_SCHEMA_VERSION,
            secrets: BTreeMap::new(),
        }
    }
}

impl Drop for SecretsFile {
    fn drop(&mut self) {
        for value in self.secrets.values_mut() {
            value.zeroize();
        }
    }
}

type VaultKeyState = (Vec<KeySlot>, SecretKeyBytes);

struct LoadedVault {
    state: Option<VaultKeyState>,
    file: SecretsFile,
}

#[derive(Debug, Clone)]
pub struct LocalSecretsBackend {
    data_dir: PathBuf,
    keyring_store: Arc<dyn KeyringStore>,
    /// Underlying OS keyring store used only when cleaning up a matching
    /// `os-keyring` slot or restoring silent keyring unlock. Injected rather
    /// than hardcoding `DefaultKeyringStore` so tests and isolated profiles
    /// never mutate the host OS credential manager.
    os_keyring: Arc<dyn KeyringStore>,
    /// Serializes read-modify-write operations and legacy `local.age` migration
    /// so concurrent writers cannot lose updates or double-migrate.
    io_lock: Arc<Mutex<()>>,
    /// Caches only derived scrypt KEKs (for `SuppliedPassphraseStore`), never
    /// decrypted secrets plaintext.
    kek_cache: Arc<KekCache>,
}

impl LocalSecretsBackend {
    pub fn new(data_dir: PathBuf, keyring_store: Arc<dyn KeyringStore>) -> Self {
        let os_keyring: Arc<dyn KeyringStore> =
            if keyring_store.key_material_kind() == KeyMaterialKind::HighEntropyKeyring {
                keyring_store.clone()
            } else {
                Arc::new(DefaultKeyringStore)
            };
        Self::new_with_os_keyring(data_dir, keyring_store, os_keyring)
    }

    pub fn new_with_os_keyring(
        data_dir: PathBuf,
        keyring_store: Arc<dyn KeyringStore>,
        os_keyring: Arc<dyn KeyringStore>,
    ) -> Self {
        Self {
            data_dir,
            keyring_store,
            os_keyring,
            io_lock: Arc::new(Mutex::new(())),
            kek_cache: Arc::new(KekCache::new()),
        }
    }

    fn build_manager(
        &self,
        keyring_store: Arc<dyn KeyringStore>,
        os_keyring: Arc<dyn KeyringStore>,
    ) -> Arc<SecretsManager> {
        Arc::new(SecretsManager::with_backend(Arc::new(Self::new_with_os_keyring(
            self.data_dir.clone(),
            keyring_store,
            os_keyring,
        ))))
    }

    fn secrets_dir(&self) -> PathBuf {
        self.data_dir.join("secrets")
    }

    fn vault_path(&self) -> PathBuf {
        self.secrets_dir().join(LOCAL_VAULT_FILENAME)
    }

    fn legacy_age_path(&self) -> PathBuf {
        self.secrets_dir().join(LEGACY_AGE_FILENAME)
    }

    fn load_existing_passphrase(&self) -> Result<Zeroizing<String>> {
        let account = compute_keyring_account(&self.data_dir);
        let loaded = self
            .keyring_store
            .load(keyring_service(), &account)
            .map_err(|err| anyhow::anyhow!(err.message()))
            .with_context(|| format!("failed to load secrets key from keyring for {account}"))?;
        match loaded {
            Some(existing) => Ok(Zeroizing::new(existing)),
            None => bail!(
                "secrets vault exists on disk, but the keyring entry `{account}` is missing. \
                 The encrypted file is preserved unchanged — restore the keyring entry to recover."
            ),
        }
    }

    fn load_or_create_passphrase(&self) -> Result<Zeroizing<String>> {
        let account = compute_keyring_account(&self.data_dir);
        let loaded = self
            .keyring_store
            .load(keyring_service(), &account)
            .map_err(|err| anyhow::anyhow!(err.message()))
            .with_context(|| format!("failed to load secrets key from keyring for {account}"))?;
        match loaded {
            Some(existing) => Ok(Zeroizing::new(existing)),
            None => {
                let generated = generate_passphrase()?;
                self.keyring_store
                    .save(keyring_service(), &account, &generated)
                    .map_err(|err| anyhow::anyhow!(err.message()))
                    .context("failed to persist secrets key in keyring")?;
                Ok(generated)
            }
        }
    }

    /// Decrypt legacy `local.age`, write `local.vault` atomically (`0o600`),
    /// and remove `local.age` only after `local.vault` is durably on disk.
    ///
    /// Caller must hold `self.io_lock`.
    fn migrate_legacy_age_locked(&self) -> Result<()> {
        let vault_path = self.vault_path();
        if vault_path.exists() {
            return Ok(());
        }
        let legacy_path = self.legacy_age_path();
        if !legacy_path.exists() {
            return Ok(());
        }

        let ciphertext = fs::read(&legacy_path)
            .with_context(|| format!("failed to read legacy secrets file at {}", legacy_path.display()))?;
        let passphrase = self.load_existing_passphrase()?;
        let age_passphrase = AgeSecretString::from((*passphrase).clone());
        let plaintext = Zeroizing::new(decrypt_legacy_age(&ciphertext, &age_passphrase).with_context(|| {
            format!(
                "failed to decrypt legacy secrets file at {}: the keyring passphrase does not match. \
                     The encrypted file is preserved unchanged — restore the keyring entry to recover.",
                legacy_path.display()
            )
        })?);
        let parsed = parse_secrets_file(&plaintext, &legacy_path)?;
        let normalized = Zeroizing::new(serde_json::to_vec(&parsed).context("failed to serialize migrated secrets")?);
        let envelope = seal_new_vault(
            &normalized,
            passphrase.as_bytes(),
            self.keyring_store.key_material_kind(),
            &self.kek_cache,
        )?;
        let encoded = serde_json::to_vec(&envelope).context("failed to serialize v2 secrets vault")?;

        create_private_dir_all(&self.secrets_dir())?;
        write_private_atomically(&vault_path, &encoded)?;

        if let Err(err) = fs::remove_file(&legacy_path) {
            warn!(
                path = %legacy_path.display(),
                error = %err,
                "migrated secrets to local.vault but could not delete legacy local.age"
            );
        }
        info!("migrated legacy local.age secrets file to v2 local.vault envelope");
        Ok(())
    }

    /// Open `local.vault` (migrating legacy `local.age` if needed) without
    /// caching plaintext secrets in process memory.
    ///
    /// Caller must hold `self.io_lock`.
    fn load_vault_locked(&self) -> Result<LoadedVault> {
        let vault_path = self.vault_path();
        if !vault_path.exists() {
            if self.legacy_age_path().exists() {
                self.migrate_legacy_age_locked()?;
            } else {
                return Ok(LoadedVault {
                    state: None,
                    file: SecretsFile::new_empty(),
                });
            }
        }

        let raw = fs::read(&vault_path)
            .with_context(|| format!("failed to read secrets vault at {}", vault_path.display()))?;
        let envelope: VaultEnvelope = serde_json::from_slice(&raw)
            .with_context(|| format!("failed to parse secrets vault at {}", vault_path.display()))?;
        let passphrase = self.load_existing_passphrase()?;
        let opened = open_vault(
            &envelope,
            passphrase.as_bytes(),
            self.keyring_store.key_material_kind(),
            &self.kek_cache,
        )
        .with_context(|| {
            format!(
                "failed to decrypt secrets vault at {}: the keyring credential does not match. \
                 The encrypted file is preserved unchanged — restore the keyring entry to recover.",
                vault_path.display()
            )
        })?;
        let parsed = parse_secrets_file(&opened.plaintext, &vault_path)?;
        Ok(LoadedVault {
            state: Some((envelope.slots, opened.dek)),
            file: parsed,
        })
    }

    /// Save `file` to `local.vault`, preserving all existing key slots when
    /// `existing_state` is present.
    ///
    /// Caller must hold `self.io_lock`.
    fn save_vault_locked(&self, existing_state: Option<VaultKeyState>, file: &SecretsFile) -> Result<()> {
        let dir = self.secrets_dir();
        create_private_dir_all(&dir)?;

        let plaintext = Zeroizing::new(serde_json::to_vec(file).context("failed to serialize secrets file")?);
        let envelope = match existing_state {
            Some((slots, dek)) => reseal_payload(slots, &dek, &plaintext)?,
            None => {
                let passphrase = self.load_or_create_passphrase()?;
                seal_new_vault(
                    &plaintext,
                    passphrase.as_bytes(),
                    self.keyring_store.key_material_kind(),
                    &self.kek_cache,
                )?
            }
        };
        let encoded = serde_json::to_vec(&envelope).context("failed to serialize secrets vault")?;
        write_private_atomically(&self.vault_path(), &encoded)
    }

    fn set_sync(&self, scope: &SecretScope, name: &SecretName, value: &str) -> Result<()> {
        anyhow::ensure!(!value.is_empty(), "secret value must not be empty");
        let _guard = self.io_lock.lock().unwrap_or_else(|e| e.into_inner());
        let canonical_key = scope.canonical_key(name);
        let mut loaded = self.load_vault_locked()?;
        loaded.file.secrets.insert(canonical_key, value.to_string());
        self.save_vault_locked(loaded.state, &loaded.file)
    }

    fn get_sync(&self, scope: &SecretScope, name: &SecretName) -> Result<Option<String>> {
        let _guard = self.io_lock.lock().unwrap_or_else(|e| e.into_inner());
        let canonical_key = scope.canonical_key(name);
        let loaded = self.load_vault_locked()?;
        Ok(loaded.file.secrets.get(&canonical_key).cloned())
    }

    fn delete_sync(&self, scope: &SecretScope, name: &SecretName) -> Result<bool> {
        let _guard = self.io_lock.lock().unwrap_or_else(|e| e.into_inner());
        let canonical_key = scope.canonical_key(name);
        let mut loaded = self.load_vault_locked()?;
        let removed = loaded.file.secrets.remove(&canonical_key).is_some();
        if removed {
            self.save_vault_locked(loaded.state, &loaded.file)?;
        }
        Ok(removed)
    }

    fn list_sync(&self, scope_filter: Option<&SecretScope>) -> Result<Vec<SecretListEntry>> {
        let _guard = self.io_lock.lock().unwrap_or_else(|e| e.into_inner());
        let loaded = self.load_vault_locked()?;
        let mut entries = Vec::new();
        for canonical_key in loaded.file.secrets.keys() {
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

    fn ensure_vault_dek_sync(&self) -> Result<VaultDekOutcome> {
        let _guard = self.io_lock.lock().unwrap_or_else(|e| e.into_inner());
        let loaded = self.load_vault_locked()?;
        if let Some((_, dek)) = loaded.state {
            return Ok(VaultDekOutcome { dek, created: false });
        }

        let dir = self.secrets_dir();
        create_private_dir_all(&dir)?;
        let empty = SecretsFile::new_empty();
        let plaintext = Zeroizing::new(serde_json::to_vec(&empty).context("failed to serialize empty secrets file")?);
        let passphrase = self.load_or_create_passphrase()?;
        let (envelope, dek) = seal_new_vault_returning_dek(
            &plaintext,
            passphrase.as_bytes(),
            self.keyring_store.key_material_kind(),
            &self.kek_cache,
        )?;
        let encoded = serde_json::to_vec(&envelope).context("failed to serialize v2 secrets vault")?;
        write_private_atomically(&self.vault_path(), &encoded)?;
        Ok(VaultDekOutcome { dek, created: true })
    }

    fn read_vault_dek_sync(&self) -> Result<Option<SecretKeyBytes>> {
        let _guard = self.io_lock.lock().unwrap_or_else(|e| e.into_inner());
        let loaded = self.load_vault_locked()?;
        Ok(loaded.state.map(|(_, dek)| dek))
    }

    fn rebind_primary_slot_with_dek_sync(&self, dek: &SecretKeyBytes) -> Result<()> {
        let _guard = self.io_lock.lock().unwrap_or_else(|e| e.into_inner());
        let vault_path = self.vault_path();
        let kind = self.keyring_store.key_material_kind();
        let primary_slot_id = primary_slot_id_for_kind(kind);

        let credential = match kind {
            KeyMaterialKind::HighEntropyKeyring => {
                // Mint a fresh OS keyring secret and save it under the standard account.
                let account = compute_keyring_account(&self.data_dir);
                let generated = generate_passphrase()?;
                self.keyring_store
                    .save(keyring_service(), &account, &generated)
                    .map_err(|err| anyhow::anyhow!(err.message()))
                    .context("failed to persist new secrets key in OS keyring during recovery rebind")?;
                generated
            }
            KeyMaterialKind::UserPassphrase => self.load_existing_passphrase()?,
            KeyMaterialKind::PlatformBiometricSecret => {
                bail!("rebind_primary_slot_with_dek cannot rebind a hardware biometric slot directly")
            }
        };

        let new_primary_slot = build_key_slot(dek, primary_slot_id, credential.as_bytes(), kind, &self.kek_cache)?;

        let envelope = if vault_path.exists() {
            let raw = fs::read(&vault_path)
                .with_context(|| format!("failed to read secrets vault at {}", vault_path.display()))?;
            let existing: VaultEnvelope = serde_json::from_slice(&raw)
                .with_context(|| format!("failed to parse secrets vault at {}", vault_path.display()))?;
            // Verify that the provided Master DEK actually decrypts the existing vault payload
            // before mutating any slots on disk.
            let plaintext = open_vault_with_dek(&existing, dek)?;
            let mut slots: Vec<KeySlot> = existing
                .slots
                .into_iter()
                .filter(|slot| slot.id != primary_slot_id)
                .collect();
            slots.insert(0, new_primary_slot);
            reseal_payload(slots, dek, &plaintext)?
        } else {
            create_private_dir_all(&self.secrets_dir())?;
            let empty = SecretsFile::new_empty();
            let plaintext =
                Zeroizing::new(serde_json::to_vec(&empty).context("failed to serialize empty secrets file")?);
            seal_new_vault_with_dek(dek, &plaintext, credential.as_bytes(), kind, &self.kek_cache)?
        };

        let encoded = serde_json::to_vec(&envelope).context("failed to serialize rebound secrets vault")?;
        write_private_atomically(&vault_path, &encoded)?;
        info!(
            slot_id = primary_slot_id,
            "rebound primary vault key slot from Master DEK"
        );
        Ok(())
    }

    fn list_vault_slots_sync(&self) -> Result<Vec<VaultSlotSummary>> {
        let _guard = self.io_lock.lock().unwrap_or_else(|e| e.into_inner());
        inspect_vault_slots_on_disk(&self.data_dir)
    }

    fn clear_in_memory_secrets_sync(&self) {
        self.kek_cache.clear();
        self.keyring_store.clear_cached_secret();
    }

    /// Replace any silent `os-keyring` slot with a `user-passphrase`
    /// (`PassphraseScrypt`) slot wrapping the same Master DEK, delete the old OS
    /// keyring secret, and return a new [`SecretsManager`] bound to the
    /// passphrase.
    fn enable_passphrase_lock_sync(
        &self,
        new_passphrase: &str,
        os_keyring: Arc<dyn KeyringStore>,
    ) -> Result<Arc<SecretsManager>> {
        let store = SuppliedPassphraseStore::for_vault_unlock(new_passphrase).map_err(anyhow::Error::msg)?;
        let normalized = store
            .load(keyring_service(), "user-passphrase")
            .map_err(|e| anyhow::anyhow!(e.message()))?
            .ok_or_else(|| anyhow::anyhow!("passphrase store returned empty secret"))?;
        let normalized = Zeroizing::new(normalized);

        let _guard = self.io_lock.lock().unwrap_or_else(|e| e.into_inner());
        let prior_envelope = read_existing_envelope(&self.vault_path())?;
        let loaded = self.load_vault_locked()?;
        let (existing_slots, dek) = loaded
            .state
            .ok_or_else(|| anyhow::anyhow!("encrypted vault has not been initialized yet"))?;

        let new_cache = KekCache::new();
        let passphrase_slot = build_key_slot(
            &dek,
            USER_PASSPHRASE_SLOT_ID,
            normalized.as_bytes(),
            KeyMaterialKind::UserPassphrase,
            &new_cache,
        )?;
        let mut slots: Vec<KeySlot> = existing_slots
            .into_iter()
            .filter(|s| s.id != DEFAULT_KEYRING_SLOT_ID && s.id != USER_PASSPHRASE_SLOT_ID)
            .collect();
        slots.insert(0, passphrase_slot);

        let plaintext = Zeroizing::new(serde_json::to_vec(&loaded.file).context("failed to serialize secrets file")?);
        let envelope = reseal_payload(slots, &dek, &plaintext)?;
        let encoded = serde_json::to_vec(&envelope).context("failed to serialize secrets vault")?;
        write_private_atomically(&self.vault_path(), &encoded)?;

        // Only delete the OS keyring entry if this exact vault actually had an
        // `os-keyring` slot AND the currently stored keyring secret unlocks it.
        // This guarantees a secondary data_dir or test profile can never delete
        // another Meridian installation's shared OS keyring entry.
        if let Some(ref prior) = prior_envelope {
            delete_matching_os_keyring_entry(prior, os_keyring.as_ref(), &self.data_dir);
        }
        info!("enabled interactive PassphraseScrypt vault lock slot");
        Ok(self.build_manager(Arc::new(store), os_keyring))
    }

    /// Verify `current_passphrase`, replace the `user-passphrase` slot with
    /// `new_passphrase`, and return a new [`SecretsManager`] bound to the new
    /// passphrase.
    fn change_passphrase_sync(&self, current_passphrase: &str, new_passphrase: &str) -> Result<Arc<SecretsManager>> {
        let new_store = SuppliedPassphraseStore::for_vault_unlock(new_passphrase).map_err(anyhow::Error::msg)?;
        let new_secret = Zeroizing::new(
            new_store
                .load(keyring_service(), "user-passphrase")
                .map_err(|e| anyhow::anyhow!(e.message()))?
                .ok_or_else(|| anyhow::anyhow!("passphrase store returned empty secret"))?,
        );

        let _guard = self.io_lock.lock().unwrap_or_else(|e| e.into_inner());
        let vault_path = self.vault_path();
        let raw = fs::read(&vault_path)
            .with_context(|| format!("failed to read secrets vault at {}", vault_path.display()))?;
        let existing: VaultEnvelope = serde_json::from_slice(&raw)
            .with_context(|| format!("failed to parse secrets vault at {}", vault_path.display()))?;

        // Verify current passphrase directly against `local.vault`.
        let verify_cache = KekCache::new();
        let opened = open_vault(
            &existing,
            current_passphrase.trim().as_bytes(),
            KeyMaterialKind::UserPassphrase,
            &verify_cache,
        )
        .context("current passphrase is incorrect")?;

        let new_slot = build_key_slot(
            &opened.dek,
            USER_PASSPHRASE_SLOT_ID,
            new_secret.as_bytes(),
            KeyMaterialKind::UserPassphrase,
            &verify_cache,
        )?;
        let mut slots: Vec<KeySlot> = existing
            .slots
            .into_iter()
            .filter(|s| s.id != USER_PASSPHRASE_SLOT_ID && s.id != DEFAULT_KEYRING_SLOT_ID)
            .collect();
        slots.insert(0, new_slot);

        let envelope = reseal_payload(slots, &opened.dek, &opened.plaintext)?;
        let encoded = serde_json::to_vec(&envelope).context("failed to serialize secrets vault")?;
        write_private_atomically(&vault_path, &encoded)?;
        info!("rotated interactive PassphraseScrypt vault lock slot");

        Ok(self.build_manager(Arc::new(new_store), self.os_keyring.clone()))
    }

    /// Verify `current_passphrase`, re-bind a fresh high-entropy `os-keyring`
    /// slot, remove `user-passphrase`, and return a [`SecretsManager`] backed
    /// by `os_keyring`.
    fn disable_passphrase_lock_sync(
        &self,
        current_passphrase: &str,
        os_keyring: Arc<dyn KeyringStore>,
    ) -> Result<Arc<SecretsManager>> {
        let _guard = self.io_lock.lock().unwrap_or_else(|e| e.into_inner());
        let vault_path = self.vault_path();
        let raw = fs::read(&vault_path)
            .with_context(|| format!("failed to read secrets vault at {}", vault_path.display()))?;
        let existing: VaultEnvelope = serde_json::from_slice(&raw)
            .with_context(|| format!("failed to parse secrets vault at {}", vault_path.display()))?;

        let verify_cache = KekCache::new();
        let opened = open_vault(
            &existing,
            current_passphrase.trim().as_bytes(),
            KeyMaterialKind::UserPassphrase,
            &verify_cache,
        )
        .context("current passphrase is incorrect")?;

        let has_biometric_slot = existing
            .slots
            .iter()
            .any(|s| matches!(s.kdf, KeySlotKdf::PlatformBiometric { .. }));

        let mut remaining_slots: Vec<KeySlot> = existing
            .slots
            .into_iter()
            .filter(|s| s.id != USER_PASSPHRASE_SLOT_ID && s.id != DEFAULT_KEYRING_SLOT_ID)
            .collect();

        if has_biometric_slot {
            if self.keyring_store.key_material_kind() != KeyMaterialKind::PlatformBiometricSecret {
                bail!(
                    "Cannot remove the fallback passphrase while unlocked by passphrase and biometric lock is still enabled. \
                     Unlock with biometrics first, or disable biometric lock first."
                );
            }
            let envelope = reseal_payload(remaining_slots, &opened.dek, &opened.plaintext)?;
            let encoded = serde_json::to_vec(&envelope).context("failed to serialize secrets vault")?;
            write_private_atomically(&vault_path, &encoded)?;
            info!("disabled fallback passphrase lock while keeping platform biometric vault slot active");
            return Ok(self.build_manager(self.keyring_store.clone(), os_keyring));
        }

        let account = compute_keyring_account(&self.data_dir);
        let generated = generate_passphrase()?;
        os_keyring
            .save(keyring_service(), &account, &generated)
            .map_err(|err| anyhow::anyhow!(err.message()))
            .context("failed to persist OS keyring credential while disabling passphrase lock")?;

        let keyring_slot = build_key_slot(
            &opened.dek,
            DEFAULT_KEYRING_SLOT_ID,
            generated.as_bytes(),
            KeyMaterialKind::HighEntropyKeyring,
            &verify_cache,
        )?;
        remaining_slots.insert(0, keyring_slot);

        let envelope = reseal_payload(remaining_slots, &opened.dek, &opened.plaintext)?;
        let encoded = serde_json::to_vec(&envelope).context("failed to serialize secrets vault")?;
        write_private_atomically(&vault_path, &encoded)?;
        info!("disabled passphrase lock and restored OS keyring vault slot");

        Ok(self.build_manager(os_keyring.clone(), os_keyring))
    }

    /// Enroll a platform biometric / hardware-backed key slot wrapping the
    /// active Master DEK, remove any silent `os-keyring` slot (and delete the
    /// OS keyring entry), preserve any `user-passphrase` slot, and return a
    /// [`SecretsManager`] backed by [`SessionBiometricSecretStore`].
    fn enable_biometric_lock_sync(
        &self,
        provider: PlatformBiometricProvider,
        key_id: String,
        wrapped_kek: String,
        unwrapped_kek_secret: Zeroizing<[u8; 32]>,
        os_keyring: Arc<dyn KeyringStore>,
    ) -> Result<Arc<SecretsManager>> {
        let store = SessionBiometricSecretStore::new(unwrapped_kek_secret, provider.as_str());
        let secret_b64 = Zeroizing::new(
            store
                .load(keyring_service(), PLATFORM_BIOMETRIC_SLOT_ID)
                .map_err(|e| anyhow::anyhow!(e.message()))?
                .ok_or_else(|| anyhow::anyhow!("biometric session store returned empty secret"))?,
        );

        let _guard = self.io_lock.lock().unwrap_or_else(|e| e.into_inner());
        let prior_envelope = read_existing_envelope(&self.vault_path())?;
        let loaded = self.load_vault_locked()?;
        let (existing_slots, dek) = loaded
            .state
            .ok_or_else(|| anyhow::anyhow!("encrypted vault has not been initialized yet"))?;

        let biometric_slot = build_platform_biometric_slot(
            &dek,
            PLATFORM_BIOMETRIC_SLOT_ID,
            provider,
            key_id,
            wrapped_kek,
            secret_b64.as_bytes(),
        )?;
        let mut slots: Vec<KeySlot> = existing_slots
            .into_iter()
            .filter(|s| s.id != DEFAULT_KEYRING_SLOT_ID && s.id != PLATFORM_BIOMETRIC_SLOT_ID)
            .collect();
        slots.insert(0, biometric_slot);

        let plaintext = Zeroizing::new(serde_json::to_vec(&loaded.file).context("failed to serialize secrets file")?);
        let envelope = reseal_payload(slots, &dek, &plaintext)?;
        let encoded = serde_json::to_vec(&envelope).context("failed to serialize secrets vault")?;
        write_private_atomically(&self.vault_path(), &encoded)?;

        if let Some(ref prior) = prior_envelope {
            delete_matching_os_keyring_entry(prior, os_keyring.as_ref(), &self.data_dir);
        }
        info!(
            provider = provider.as_str(),
            "enabled platform biometric vault lock slot"
        );
        Ok(self.build_manager(Arc::new(store), os_keyring))
    }

    /// Remove the `platform-biometric` slot and return its prior descriptor
    /// (for OS hardware key cleanup) plus a rebound [`SecretsManager`].
    ///
    /// If a `user-passphrase` slot remains, `current_passphrase` is verified
    /// and the session rebinds to `SuppliedPassphraseStore` without restoring
    /// silent `os-keyring`. Otherwise a fresh `os-keyring` slot is restored.
    fn disable_biometric_lock_sync(
        &self,
        current_passphrase: Option<&str>,
        os_keyring: Arc<dyn KeyringStore>,
    ) -> Result<(Option<PlatformBiometricSlotDescriptor>, Arc<SecretsManager>)> {
        let _guard = self.io_lock.lock().unwrap_or_else(|e| e.into_inner());
        let loaded = self.load_vault_locked()?;
        let (existing_slots, dek) = loaded
            .state
            .ok_or_else(|| anyhow::anyhow!("encrypted vault has not been initialized yet"))?;

        let removed_descriptor = existing_slots.iter().find_map(|slot| match &slot.kdf {
            KeySlotKdf::PlatformBiometric {
                provider,
                key_id,
                wrapped_kek,
                ..
            } => Some(PlatformBiometricSlotDescriptor {
                id: slot.id.clone(),
                provider: *provider,
                key_id: key_id.clone(),
                wrapped_kek: wrapped_kek.clone(),
            }),
            _ => None,
        });

        let has_passphrase_slot = existing_slots
            .iter()
            .any(|s| matches!(s.kdf, KeySlotKdf::PassphraseScrypt { .. }));
        let mut remaining_slots: Vec<KeySlot> = existing_slots
            .into_iter()
            .filter(|s| !matches!(s.kdf, KeySlotKdf::PlatformBiometric { .. }))
            .collect();

        let plaintext = Zeroizing::new(serde_json::to_vec(&loaded.file).context("failed to serialize secrets file")?);
        if has_passphrase_slot {
            let next_mgr = if self.keyring_store.key_material_kind() == KeyMaterialKind::UserPassphrase {
                self.build_manager(self.keyring_store.clone(), os_keyring)
            } else {
                let passphrase = current_passphrase
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "Enter your current local passphrase to disable biometric unlock while keeping passphrase lock enabled."
                        )
                    })?;
                let store = SuppliedPassphraseStore::for_vault_unlock(passphrase).map_err(anyhow::Error::msg)?;
                let raw = fs::read(self.vault_path())?;
                let existing_env: VaultEnvelope = serde_json::from_slice(&raw)?;
                let verify_cache = KekCache::new();
                open_vault(
                    &existing_env,
                    passphrase.as_bytes(),
                    KeyMaterialKind::UserPassphrase,
                    &verify_cache,
                )
                .context("current passphrase is incorrect")?;
                self.build_manager(Arc::new(store), os_keyring)
            };

            let envelope = reseal_payload(remaining_slots, &dek, &plaintext)?;
            let encoded = serde_json::to_vec(&envelope).context("failed to serialize secrets vault")?;
            write_private_atomically(&self.vault_path(), &encoded)?;
            info!("disabled platform biometric lock while keeping PassphraseScrypt vault slot");
            return Ok((removed_descriptor, next_mgr));
        }

        let account = compute_keyring_account(&self.data_dir);
        let generated = generate_passphrase()?;
        os_keyring
            .save(keyring_service(), &account, &generated)
            .map_err(|err| anyhow::anyhow!(err.message()))
            .context("failed to persist OS keyring credential while disabling biometric lock")?;
        let verify_cache = KekCache::new();
        let keyring_slot = build_key_slot(
            &dek,
            DEFAULT_KEYRING_SLOT_ID,
            generated.as_bytes(),
            KeyMaterialKind::HighEntropyKeyring,
            &verify_cache,
        )?;
        remaining_slots.retain(|s| s.id != DEFAULT_KEYRING_SLOT_ID);
        remaining_slots.insert(0, keyring_slot);

        let envelope = reseal_payload(remaining_slots, &dek, &plaintext)?;
        let encoded = serde_json::to_vec(&envelope).context("failed to serialize secrets vault")?;
        write_private_atomically(&self.vault_path(), &encoded)?;
        info!("disabled platform biometric lock and restored OS keyring vault slot");

        Ok((removed_descriptor, self.build_manager(os_keyring.clone(), os_keyring)))
    }
}

/// Read non-secret key slot metadata directly from `{data_dir}/secrets/local.vault`
/// without unlocking the vault or touching the OS keyring.
pub fn inspect_vault_slots_on_disk(data_dir: &std::path::Path) -> Result<Vec<VaultSlotSummary>> {
    let vault_path = data_dir.join("secrets").join(LOCAL_VAULT_FILENAME);
    if !vault_path.exists() {
        return Ok(Vec::new());
    }
    let raw =
        fs::read(&vault_path).with_context(|| format!("failed to read secrets vault at {}", vault_path.display()))?;
    let envelope: VaultEnvelope = serde_json::from_slice(&raw)
        .with_context(|| format!("failed to parse secrets vault at {}", vault_path.display()))?;
    Ok(envelope
        .slots
        .into_iter()
        .map(|slot| VaultSlotSummary {
            id: slot.id,
            kdf_kind: match slot.kdf {
                KeySlotKdf::KeyringHkdfSha256 { .. } => VaultSlotKdfKind::KeyringHkdfSha256,
                KeySlotKdf::PassphraseScrypt { .. } => VaultSlotKdfKind::PassphraseScrypt,
                KeySlotKdf::PlatformBiometric { provider, .. } => match provider {
                    PlatformBiometricProvider::WindowsTpmHello => VaultSlotKdfKind::WindowsTpmHello,
                    PlatformBiometricProvider::WindowsDpapiHello => VaultSlotKdfKind::WindowsDpapiHello,
                    PlatformBiometricProvider::AndroidBiometricKeystore => VaultSlotKdfKind::AndroidBiometricKeystore,
                    PlatformBiometricProvider::MacosTouchIdKeychain => VaultSlotKdfKind::MacosTouchIdKeychain,
                },
            },
        })
        .collect())
}

/// Read non-secret platform biometric slot descriptor from
/// `{data_dir}/secrets/local.vault` without unlocking the vault.
pub fn inspect_biometric_slot_on_disk(data_dir: &std::path::Path) -> Result<Option<PlatformBiometricSlotDescriptor>> {
    let vault_path = data_dir.join("secrets").join(LOCAL_VAULT_FILENAME);
    if !vault_path.exists() {
        return Ok(None);
    }
    let raw =
        fs::read(&vault_path).with_context(|| format!("failed to read secrets vault at {}", vault_path.display()))?;
    let envelope: VaultEnvelope = serde_json::from_slice(&raw)
        .with_context(|| format!("failed to parse secrets vault at {}", vault_path.display()))?;
    Ok(find_platform_biometric_slot(&envelope))
}

/// Verify a hardware/biometric-unwrapped 256-bit slot KEK secret against
/// `{data_dir}/secrets/local.vault` on disk and return an unlocked
/// [`SecretsManager`] backed by [`SessionBiometricSecretStore`].
pub fn unlock_vault_with_biometric_secret_sync(
    data_dir: PathBuf,
    provider: PlatformBiometricProvider,
    unwrapped_kek_secret: Zeroizing<[u8; 32]>,
) -> Result<Arc<SecretsManager>> {
    let store = SessionBiometricSecretStore::new(unwrapped_kek_secret, provider.as_str());
    let secret_b64 = Zeroizing::new(
        store
            .load(keyring_service(), PLATFORM_BIOMETRIC_SLOT_ID)
            .map_err(|e| anyhow::anyhow!(e.message()))?
            .ok_or_else(|| anyhow::anyhow!("biometric session store returned empty secret"))?,
    );
    let vault_path = data_dir.join("secrets").join(LOCAL_VAULT_FILENAME);
    if !vault_path.exists() {
        bail!("secrets vault does not exist at {}", vault_path.display());
    }
    let raw =
        fs::read(&vault_path).with_context(|| format!("failed to read secrets vault at {}", vault_path.display()))?;
    let envelope: VaultEnvelope = serde_json::from_slice(&raw)
        .with_context(|| format!("failed to parse secrets vault at {}", vault_path.display()))?;
    let cache = KekCache::new();
    let _opened = open_vault(
        &envelope,
        secret_b64.as_bytes(),
        KeyMaterialKind::PlatformBiometricSecret,
        &cache,
    )
    .context("hardware biometric key did not match the encrypted vault")?;
    Ok(Arc::new(SecretsManager::new_with_keyring_store(
        data_dir,
        Arc::new(store),
    )))
}

/// Verify a user passphrase against `{data_dir}/secrets/local.vault` on disk
/// and return an unlocked [`SecretsManager`] backed by that passphrase.
pub fn unlock_vault_with_passphrase_sync(data_dir: PathBuf, passphrase: &str) -> Result<Arc<SecretsManager>> {
    let store = SuppliedPassphraseStore::for_vault_unlock(passphrase).map_err(anyhow::Error::msg)?;
    let secret = Zeroizing::new(
        store
            .load(keyring_service(), "user-passphrase")
            .map_err(|e| anyhow::anyhow!(e.message()))?
            .ok_or_else(|| anyhow::anyhow!("passphrase store returned empty secret"))?,
    );
    let vault_path = data_dir.join("secrets").join(LOCAL_VAULT_FILENAME);
    if !vault_path.exists() {
        bail!("secrets vault does not exist at {}", vault_path.display());
    }
    let raw =
        fs::read(&vault_path).with_context(|| format!("failed to read secrets vault at {}", vault_path.display()))?;
    let envelope: VaultEnvelope = serde_json::from_slice(&raw)
        .with_context(|| format!("failed to parse secrets vault at {}", vault_path.display()))?;
    let cache = KekCache::new();
    let _opened = open_vault(&envelope, secret.as_bytes(), KeyMaterialKind::UserPassphrase, &cache)
        .context("incorrect vault passphrase")?;
    Ok(Arc::new(SecretsManager::new_with_keyring_store(
        data_dir,
        Arc::new(store),
    )))
}

/// Re-seal `{data_dir}/secrets/local.vault` (or create a fresh empty one if the
/// file was deleted) from a verified Master DEK, binding either a new user
/// passphrase slot or a fresh OS keyring slot.
pub fn recover_vault_with_dek_sync(
    data_dir: PathBuf,
    dek: &SecretKeyBytes,
    new_passphrase: Option<&str>,
    os_keyring: Arc<dyn KeyringStore>,
) -> Result<Arc<SecretsManager>> {
    let secrets_dir = data_dir.join("secrets");
    let vault_path = secrets_dir.join(LOCAL_VAULT_FILENAME);
    let cache = KekCache::new();

    let (target_slot, manager, drop_slot_id): (KeySlot, Arc<SecretsManager>, &str) =
        if let Some(passphrase) = new_passphrase {
            let store = SuppliedPassphraseStore::for_vault_unlock(passphrase).map_err(anyhow::Error::msg)?;
            let secret = Zeroizing::new(
                store
                    .load(keyring_service(), "user-passphrase")
                    .map_err(|e| anyhow::anyhow!(e.message()))?
                    .ok_or_else(|| anyhow::anyhow!("passphrase store returned empty secret"))?,
            );
            let slot = build_key_slot(
                dek,
                USER_PASSPHRASE_SLOT_ID,
                secret.as_bytes(),
                KeyMaterialKind::UserPassphrase,
                &cache,
            )?;
            let mgr = Arc::new(SecretsManager::new_with_keyring_store(
                data_dir.clone(),
                Arc::new(store),
            ));
            (slot, mgr, DEFAULT_KEYRING_SLOT_ID)
        } else {
            let account = compute_keyring_account(&data_dir);
            let generated = generate_passphrase()?;
            os_keyring
                .save(keyring_service(), &account, &generated)
                .map_err(|err| anyhow::anyhow!(err.message()))
                .context(
                    "failed to persist recovered key in the OS keyring; \
                     provide a new local passphrase to recover without an OS keyring",
                )?;
            let slot = build_key_slot(
                dek,
                DEFAULT_KEYRING_SLOT_ID,
                generated.as_bytes(),
                KeyMaterialKind::HighEntropyKeyring,
                &cache,
            )?;
            let mgr = Arc::new(SecretsManager::new_with_keyring_store(data_dir.clone(), os_keyring));
            (slot, mgr, USER_PASSPHRASE_SLOT_ID)
        };

    let envelope = if vault_path.exists() {
        let raw = fs::read(&vault_path)
            .with_context(|| format!("failed to read secrets vault at {}", vault_path.display()))?;
        let existing: VaultEnvelope = serde_json::from_slice(&raw)
            .with_context(|| format!("failed to parse secrets vault at {}", vault_path.display()))?;
        let plaintext = open_vault_with_dek(&existing, dek)?;
        let mut slots: Vec<KeySlot> = existing
            .slots
            .into_iter()
            .filter(|s| {
                s.id != target_slot.id && s.id != drop_slot_id && !matches!(s.kdf, KeySlotKdf::PlatformBiometric { .. })
            })
            .collect();
        slots.insert(0, target_slot);
        reseal_payload(slots, dek, &plaintext)?
    } else {
        create_private_dir_all(&secrets_dir)?;
        let empty = SecretsFile::new_empty();
        let plaintext = Zeroizing::new(serde_json::to_vec(&empty).context("failed to serialize empty secrets file")?);
        reseal_payload(vec![target_slot], dek, &plaintext)?
    };

    let encoded = serde_json::to_vec(&envelope).context("failed to serialize recovered secrets vault")?;
    write_private_atomically(&vault_path, &encoded)?;
    Ok(manager)
}

#[async_trait::async_trait]
impl SecretsBackend for LocalSecretsBackend {
    async fn set(&self, scope: &SecretScope, name: &SecretName, value: &str) -> Result<()> {
        let this = self.clone();
        let scope = scope.clone();
        let name = name.clone();
        let value = Zeroizing::new(value.to_string());
        tokio::task::spawn_blocking(move || this.set_sync(&scope, &name, &value))
            .await
            .context("local secrets set task failed")?
    }

    async fn get(&self, scope: &SecretScope, name: &SecretName) -> Result<Option<String>> {
        let this = self.clone();
        let scope = scope.clone();
        let name = name.clone();
        tokio::task::spawn_blocking(move || this.get_sync(&scope, &name))
            .await
            .context("local secrets get task failed")?
    }

    async fn delete(&self, scope: &SecretScope, name: &SecretName) -> Result<bool> {
        let this = self.clone();
        let scope = scope.clone();
        let name = name.clone();
        tokio::task::spawn_blocking(move || this.delete_sync(&scope, &name))
            .await
            .context("local secrets delete task failed")?
    }

    async fn list(&self, scope_filter: Option<&SecretScope>) -> Result<Vec<SecretListEntry>> {
        let this = self.clone();
        let scope_filter = scope_filter.cloned();
        tokio::task::spawn_blocking(move || this.list_sync(scope_filter.as_ref()))
            .await
            .context("local secrets list task failed")?
    }

    async fn ensure_vault_dek(&self) -> Result<VaultDekOutcome> {
        let this = self.clone();
        tokio::task::spawn_blocking(move || this.ensure_vault_dek_sync())
            .await
            .context("local secrets ensure_vault_dek task failed")?
    }

    async fn read_vault_dek(&self) -> Result<Option<SecretKeyBytes>> {
        let this = self.clone();
        tokio::task::spawn_blocking(move || this.read_vault_dek_sync())
            .await
            .context("local secrets read_vault_dek task failed")?
    }

    async fn rebind_primary_slot_with_dek(&self, dek: &SecretKeyBytes) -> Result<()> {
        let this = self.clone();
        let dek = dek.clone();
        tokio::task::spawn_blocking(move || this.rebind_primary_slot_with_dek_sync(&dek))
            .await
            .context("local secrets rebind_primary_slot_with_dek task failed")?
    }

    async fn list_vault_slots(&self) -> Result<Vec<VaultSlotSummary>> {
        let this = self.clone();
        tokio::task::spawn_blocking(move || this.list_vault_slots_sync())
            .await
            .context("local secrets list_vault_slots task failed")?
    }

    fn clear_in_memory_secrets(&self) {
        self.clear_in_memory_secrets_sync();
    }

    async fn enable_passphrase_lock(&self, new_passphrase: &str) -> Result<Arc<SecretsManager>> {
        let this = self.clone();
        let new_passphrase = Zeroizing::new(new_passphrase.to_owned());
        let os_keyring = self.os_keyring.clone();
        tokio::task::spawn_blocking(move || this.enable_passphrase_lock_sync(&new_passphrase, os_keyring))
            .await
            .context("local secrets enable_passphrase_lock task failed")?
    }

    async fn change_passphrase(&self, current_passphrase: &str, new_passphrase: &str) -> Result<Arc<SecretsManager>> {
        let this = self.clone();
        let current_passphrase = Zeroizing::new(current_passphrase.to_owned());
        let new_passphrase = Zeroizing::new(new_passphrase.to_owned());
        tokio::task::spawn_blocking(move || this.change_passphrase_sync(&current_passphrase, &new_passphrase))
            .await
            .context("local secrets change_passphrase task failed")?
    }

    async fn disable_passphrase_lock(&self, current_passphrase: &str) -> Result<Arc<SecretsManager>> {
        let this = self.clone();
        let current_passphrase = Zeroizing::new(current_passphrase.to_owned());
        let os_keyring = self.os_keyring.clone();
        tokio::task::spawn_blocking(move || this.disable_passphrase_lock_sync(&current_passphrase, os_keyring))
            .await
            .context("local secrets disable_passphrase_lock task failed")?
    }

    async fn enable_biometric_lock(
        &self,
        provider: PlatformBiometricProvider,
        key_id: String,
        wrapped_kek: String,
        unwrapped_kek_secret: Zeroizing<[u8; 32]>,
    ) -> Result<Arc<SecretsManager>> {
        let this = self.clone();
        let os_keyring = self.os_keyring.clone();
        tokio::task::spawn_blocking(move || {
            this.enable_biometric_lock_sync(provider, key_id, wrapped_kek, unwrapped_kek_secret, os_keyring)
        })
        .await
        .context("local secrets enable_biometric_lock task failed")?
    }

    async fn disable_biometric_lock(
        &self,
        current_passphrase: Option<&str>,
    ) -> Result<(Option<PlatformBiometricSlotDescriptor>, Arc<SecretsManager>)> {
        let this = self.clone();
        let current_passphrase = current_passphrase.map(|s| Zeroizing::new(s.to_owned()));
        let os_keyring = self.os_keyring.clone();
        tokio::task::spawn_blocking(move || {
            this.disable_biometric_lock_sync(current_passphrase.as_deref().map(String::as_str), os_keyring)
        })
        .await
        .context("local secrets disable_biometric_lock task failed")?
    }
}

fn read_existing_envelope(vault_path: &std::path::Path) -> Result<Option<VaultEnvelope>> {
    if !vault_path.exists() {
        return Ok(None);
    }
    let raw =
        fs::read(vault_path).with_context(|| format!("failed to read secrets vault at {}", vault_path.display()))?;
    let env: VaultEnvelope = serde_json::from_slice(&raw)
        .with_context(|| format!("failed to parse secrets vault at {}", vault_path.display()))?;
    Ok(Some(env))
}

/// Delete the shared OS keyring entry (`secrets|meridian`) ONLY if `prior`
/// actually contained an `os-keyring` slot AND the currently stored OS keyring
/// secret unlocks `prior`.
fn delete_matching_os_keyring_entry(prior: &VaultEnvelope, os_keyring: &dyn KeyringStore, data_dir: &std::path::Path) {
    let had_keyring_slot = prior
        .slots
        .iter()
        .any(|s| matches!(s.kdf, KeySlotKdf::KeyringHkdfSha256 { .. }));
    if !had_keyring_slot {
        return;
    }
    let account = compute_keyring_account(data_dir);
    let candidate = match os_keyring.load(keyring_service(), &account) {
        Ok(Some(secret)) => Zeroizing::new(secret),
        Ok(None) => return,
        Err(err) => {
            warn!(error = %err, "could not verify prior OS keyring entry before cleanup; leaving keyring untouched");
            return;
        }
    };
    let verify_cache = KekCache::new();
    if open_vault(
        prior,
        candidate.as_bytes(),
        KeyMaterialKind::HighEntropyKeyring,
        &verify_cache,
    )
    .is_err()
    {
        warn!(
            "OS keyring entry does not match this vault's removed os-keyring slot; leaving OS keyring untouched to protect other profiles"
        );
        return;
    }
    if let Err(err) = os_keyring.delete(keyring_service(), &account) {
        warn!(error = %err, "enabled interactive vault lock, but could not delete matching OS keyring entry");
    }
}

fn parse_secrets_file(plaintext: &[u8], path: &std::path::Path) -> Result<SecretsFile> {
    let mut parsed: SecretsFile = serde_json::from_slice(plaintext)
        .with_context(|| format!("failed to deserialize decrypted secrets file at {}", path.display()))?;
    if parsed.version == 0 {
        parsed.version = SECRETS_SCHEMA_VERSION;
    }
    anyhow::ensure!(
        parsed.version <= SECRETS_SCHEMA_VERSION,
        "secrets file version {} is newer than supported version {}",
        parsed.version,
        SECRETS_SCHEMA_VERSION
    );
    Ok(parsed)
}

fn generate_passphrase() -> Result<Zeroizing<String>> {
    let mut bytes = Zeroizing::new([0_u8; 32]);
    let mut rng = SysRng;
    rng.try_fill_bytes(&mut bytes[..])
        .context("failed to generate random secrets key")?;
    Ok(Zeroizing::new(BASE64_STANDARD.encode(&bytes[..])))
}

fn decrypt_legacy_age(ciphertext: &[u8], passphrase: &AgeSecretString) -> Result<Vec<u8>> {
    let identity = AgeScryptIdentity::new(passphrase.clone());
    age_decrypt(&identity, ciphertext).context("failed to decrypt legacy age secrets file")
}

/// Read side of `SecretScope::canonical_key`, used by `list`.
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
mod tests {
    use super::*;
    use crate::keyring::SuppliedPassphraseStore;
    use crate::keyring::test_support::MockKeyringStore;
    use crate::secrets::envelope::{KeySlotKdf, build_key_slot, open_vault};
    use std::sync::Arc;

    fn make_backend(dir: &std::path::Path) -> LocalSecretsBackend {
        let keyring = Arc::new(MockKeyringStore::new());
        LocalSecretsBackend::new(dir.to_path_buf(), keyring)
    }

    fn write_legacy_age_file(dir: &std::path::Path, passphrase: &str, payload: &SecretsFile) {
        let secrets_dir = dir.join("secrets");
        fs::create_dir_all(&secrets_dir).unwrap();
        let recipient = age::scrypt::Recipient::new(AgeSecretString::from(passphrase.to_owned()));
        let plaintext = serde_json::to_vec(payload).unwrap();
        let ciphertext = age::encrypt(&recipient, &plaintext).unwrap();
        fs::write(secrets_dir.join(LEGACY_AGE_FILENAME), ciphertext).unwrap();
    }

    #[tokio::test]
    async fn empty_store_never_touches_keyring() {
        let dir = tempfile::tempdir().unwrap();
        let keyring = Arc::new(MockKeyringStore::new());
        let backend = LocalSecretsBackend::new(dir.path().to_path_buf(), keyring.clone());
        let scope = SecretScope::Global;
        let name = SecretName::new("API_KEY").unwrap();

        assert_eq!(backend.get(&scope, &name).await.unwrap(), None);
        assert!(backend.list(None).await.unwrap().is_empty());
        assert!(!backend.delete(&scope, &name).await.unwrap());
        assert_eq!(keyring.load_count(), 0);
    }

    /// Reads go straight to disk and zeroize on drop — an edit made by another
    /// handle is visible immediately without any stale plaintext cache.
    #[tokio::test]
    async fn external_write_is_immediately_visible_without_plaintext_cache() {
        let dir = tempfile::tempdir().unwrap();
        let keyring = Arc::new(MockKeyringStore::new());
        let backend = LocalSecretsBackend::new(dir.path().to_path_buf(), keyring.clone());
        let other = LocalSecretsBackend::new(dir.path().to_path_buf(), keyring);
        let scope = SecretScope::Global;
        let name = SecretName::new("API_KEY").unwrap();

        backend.set(&scope, &name, "first").await.unwrap();
        assert_eq!(backend.get(&scope, &name).await.unwrap(), Some("first".into()));

        other.set(&scope, &name, "second").await.unwrap();
        assert_eq!(backend.get(&scope, &name).await.unwrap(), Some("second".into()));
    }

    #[tokio::test]
    async fn test_set_get_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let backend = make_backend(dir.path());
        let scope = SecretScope::Global;
        let name = SecretName::new("API_KEY").unwrap();

        backend.set(&scope, &name, "secret_value_123").await.unwrap();
        assert!(dir.path().join("secrets").join(LOCAL_VAULT_FILENAME).exists());
        assert!(!dir.path().join("secrets").join(LEGACY_AGE_FILENAME).exists());
        let got = backend.get(&scope, &name).await.unwrap();
        assert_eq!(got, Some("secret_value_123".to_string()));
    }

    #[tokio::test]
    async fn supplied_passphrase_uses_scrypt_slot_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(SuppliedPassphraseStore::new("correct horse battery staple", "$TEST").unwrap());
        let backend = LocalSecretsBackend::new(dir.path().to_path_buf(), store);
        let scope = SecretScope::Global;
        let name = SecretName::new("PROVIDER_KEY").unwrap();

        backend.set(&scope, &name, "sk-daemon").await.unwrap();
        assert_eq!(backend.get(&scope, &name).await.unwrap(), Some("sk-daemon".into()));

        let raw = fs::read(dir.path().join("secrets").join(LOCAL_VAULT_FILENAME)).unwrap();
        let envelope: VaultEnvelope = serde_json::from_slice(&raw).unwrap();
        assert!(matches!(envelope.slots[0].kdf, KeySlotKdf::PassphraseScrypt { .. }));
    }

    #[tokio::test]
    async fn legacy_age_file_migrates_automatically_and_deletes_old_file() {
        let dir = tempfile::tempdir().unwrap();
        let keyring = Arc::new(MockKeyringStore::new());
        let passphrase = "legacy-random-passphrase-for-migration-test";
        let account = compute_keyring_account(dir.path());
        keyring.save(keyring_service(), &account, passphrase).unwrap();

        let mut legacy = SecretsFile::new_empty();
        legacy
            .secrets
            .insert("global/PROVIDER_DEMO_KEY".into(), "sk-legacy-migrated".into());
        write_legacy_age_file(dir.path(), passphrase, &legacy);

        let backend = LocalSecretsBackend::new(dir.path().to_path_buf(), keyring);
        let val = backend
            .get(&SecretScope::Global, &SecretName::new("PROVIDER_DEMO_KEY").unwrap())
            .await
            .unwrap();
        assert_eq!(val.as_deref(), Some("sk-legacy-migrated"));
        assert!(dir.path().join("secrets").join(LOCAL_VAULT_FILENAME).exists());
        assert!(
            !dir.path().join("secrets").join(LEGACY_AGE_FILENAME).exists(),
            "legacy local.age should be deleted after local.vault is written"
        );
    }

    #[tokio::test]
    async fn missing_or_wrong_keyring_entry_preserves_legacy_age_file_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let mut legacy = SecretsFile::new_empty();
        legacy.secrets.insert("global/API_KEY".into(), "sk-precious".into());
        write_legacy_age_file(dir.path(), "real-passphrase-that-is-lost", &legacy);

        // Missing keyring entry must fail AND must not generate/save a bogus replacement key.
        let empty_keyring = Arc::new(MockKeyringStore::new());
        let backend = LocalSecretsBackend::new(dir.path().to_path_buf(), empty_keyring.clone());
        assert!(
            backend
                .get(&SecretScope::Global, &SecretName::new("API_KEY").unwrap())
                .await
                .is_err()
        );
        assert!(dir.path().join("secrets").join(LEGACY_AGE_FILENAME).exists());
        assert!(!dir.path().join("secrets").join(LOCAL_VAULT_FILENAME).exists());
        assert_eq!(
            empty_keyring
                .load(keyring_service(), &compute_keyring_account(dir.path()))
                .unwrap(),
            None
        );

        // Wrong keyring entry must also fail and preserve legacy file.
        let wrong_keyring = Arc::new(MockKeyringStore::new());
        wrong_keyring
            .save(keyring_service(), &compute_keyring_account(dir.path()), "wrong-key")
            .unwrap();
        let backend_wrong = LocalSecretsBackend::new(dir.path().to_path_buf(), wrong_keyring);
        assert!(
            backend_wrong
                .get(&SecretScope::Global, &SecretName::new("API_KEY").unwrap())
                .await
                .is_err()
        );
        assert!(dir.path().join("secrets").join(LEGACY_AGE_FILENAME).exists());
        assert!(!dir.path().join("secrets").join(LOCAL_VAULT_FILENAME).exists());
    }

    #[tokio::test]
    async fn set_and_delete_preserve_additional_key_slots() {
        let dir = tempfile::tempdir().unwrap();
        let keyring = Arc::new(MockKeyringStore::new());
        let backend = LocalSecretsBackend::new(dir.path().to_path_buf(), keyring.clone());
        let scope = SecretScope::Global;

        backend
            .set(&scope, &SecretName::new("KEY_ONE").unwrap(), "v1")
            .await
            .unwrap();

        // Simulate #57 adding a second recovery slot to the vault file.
        let vault_path = dir.path().join("secrets").join(LOCAL_VAULT_FILENAME);
        let mut envelope: VaultEnvelope = serde_json::from_slice(&fs::read(&vault_path).unwrap()).unwrap();
        let primary = keyring
            .load(keyring_service(), &compute_keyring_account(dir.path()))
            .unwrap()
            .unwrap();
        let cache = KekCache::new();
        let opened = open_vault(
            &envelope,
            primary.as_bytes(),
            crate::keyring::KeyMaterialKind::HighEntropyKeyring,
            &cache,
        )
        .unwrap();
        let recovery_secret = b"recovery-slot-key-material-32bytes!!";
        let recovery_slot = build_key_slot(
            &opened.dek,
            "recovery",
            recovery_secret,
            crate::keyring::KeyMaterialKind::HighEntropyKeyring,
            &cache,
        )
        .unwrap();
        envelope.slots.push(recovery_slot);
        fs::write(&vault_path, serde_json::to_vec(&envelope).unwrap()).unwrap();

        // Mutate vault through primary keyring slot; recovery slot must stay valid.
        backend
            .set(&scope, &SecretName::new("KEY_TWO").unwrap(), "v2")
            .await
            .unwrap();
        let updated: VaultEnvelope = serde_json::from_slice(&fs::read(&vault_path).unwrap()).unwrap();
        assert_eq!(updated.slots.len(), 2);
        let reopened = open_vault(
            &updated,
            recovery_secret,
            crate::keyring::KeyMaterialKind::HighEntropyKeyring,
            &cache,
        )
        .unwrap();
        let parsed: SecretsFile = serde_json::from_slice(&reopened.plaintext).unwrap();
        assert_eq!(parsed.secrets.get("global/KEY_ONE").map(String::as_str), Some("v1"));
        assert_eq!(parsed.secrets.get("global/KEY_TWO").map(String::as_str), Some("v2"));
    }

    #[tokio::test]
    async fn concurrent_sets_do_not_drop_entries() {
        let dir = tempfile::tempdir().unwrap();
        let backend = make_backend(dir.path());
        let mut handles = Vec::new();
        for i in 0..12 {
            let b = backend.clone();
            handles.push(tokio::spawn(async move {
                let name = SecretName::new(&format!("KEY_{i}")).unwrap();
                b.set(&SecretScope::Global, &name, &format!("val-{i}")).await.unwrap();
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
        for i in 0..12 {
            let name = SecretName::new(&format!("KEY_{i}")).unwrap();
            assert_eq!(
                backend.get(&SecretScope::Global, &name).await.unwrap().as_deref(),
                Some(format!("val-{i}").as_str())
            );
        }
    }

    #[tokio::test]
    async fn test_delete_secret() {
        let dir = tempfile::tempdir().unwrap();
        let backend = make_backend(dir.path());
        let scope = SecretScope::Global;
        let name = SecretName::new("TO_DELETE").unwrap();

        backend.set(&scope, &name, "temp").await.unwrap();
        assert!(backend.delete(&scope, &name).await.unwrap());
        assert_eq!(backend.get(&scope, &name).await.unwrap(), None);
        assert!(!backend.delete(&scope, &name).await.unwrap());
    }

    #[tokio::test]
    async fn test_no_temp_files_left() {
        let dir = tempfile::tempdir().unwrap();
        let backend = make_backend(dir.path());
        let scope = SecretScope::Global;
        let name = SecretName::new("KEY_A").unwrap();

        backend.set(&scope, &name, "val1").await.unwrap();
        backend.set(&scope, &name, "val2").await.unwrap();

        let secrets_dir = dir.path().join("secrets");
        let entries: Vec<_> = fs::read_dir(&secrets_dir).unwrap().filter_map(|e| e.ok()).collect();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].file_name().to_str().unwrap(), LOCAL_VAULT_FILENAME);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_vault_file_and_dir_have_owner_only_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let backend = make_backend(dir.path());
        backend
            .set(&SecretScope::Global, &SecretName::new("KEY_A").unwrap(), "v")
            .await
            .unwrap();

        let dir_mode = fs::metadata(dir.path().join("secrets")).unwrap().permissions().mode() & 0o777;
        let file_mode = fs::metadata(dir.path().join("secrets").join(LOCAL_VAULT_FILENAME))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(file_mode, 0o600);
    }

    #[tokio::test]
    async fn test_set_empty_value_fails() {
        let dir = tempfile::tempdir().unwrap();
        let backend = make_backend(dir.path());
        let scope = SecretScope::Global;
        let name = SecretName::new("EMPTY").unwrap();
        assert!(backend.set(&scope, &name, "").await.is_err());
    }

    #[tokio::test]
    async fn test_list_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let backend = make_backend(dir.path());
        let global = SecretScope::Global;
        let env = SecretScope::Environment("test-env".into());

        backend
            .set(&global, &SecretName::new("KEY_A").unwrap(), "a")
            .await
            .unwrap();
        backend
            .set(&env, &SecretName::new("KEY_B").unwrap(), "b")
            .await
            .unwrap();

        let all = backend.list(None).await.unwrap();
        assert_eq!(all.len(), 2);

        let global_only = backend.list(Some(&global)).await.unwrap();
        assert_eq!(global_only.len(), 1);
        assert_eq!(global_only[0].name.as_str(), "KEY_A");
    }

    #[test]
    fn test_parse_canonical_key_valid() {
        let entry = parse_canonical_key("global/API_KEY").unwrap();
        assert_eq!(entry.scope, SecretScope::Global);
        assert_eq!(entry.name.as_str(), "API_KEY");

        let entry = parse_canonical_key("env/my-env/SECRET").unwrap();
        assert_eq!(entry.scope, SecretScope::Environment("my-env".into()));
        assert_eq!(entry.name.as_str(), "SECRET");
    }

    #[test]
    fn test_parse_canonical_key_invalid() {
        assert!(parse_canonical_key("invalid").is_none());
        assert!(parse_canonical_key("global/too/many").is_none());
        assert!(parse_canonical_key("unknown/KEY").is_none());
    }

    #[tokio::test]
    async fn passphrase_lock_lifecycle_zeroize_and_recovery_from_dek() {
        let dir = tempfile::tempdir().unwrap();
        let os_keyring = Arc::new(MockKeyringStore::new());
        let backend = LocalSecretsBackend::new(dir.path().to_path_buf(), os_keyring.clone());
        let scope = SecretScope::Global;
        let name = SecretName::new("API_KEY").unwrap();

        backend.set(&scope, &name, "sk-phase3-secret").await.unwrap();
        let original_dek = backend.read_vault_dek().await.unwrap().unwrap();
        assert_eq!(inspect_vault_slots_on_disk(dir.path()).unwrap().len(), 1);

        // Enable interactive passphrase lock: replaces os-keyring slot & deletes OS keyring entry.
        let pp_mgr = backend
            .enable_passphrase_lock_sync("my-strong-passphrase", os_keyring.clone())
            .unwrap();
        let slots = inspect_vault_slots_on_disk(dir.path()).unwrap();
        assert_eq!(slots.len(), 1);
        assert_eq!(slots[0].id, USER_PASSPHRASE_SLOT_ID);
        assert_eq!(slots[0].kdf_kind, VaultSlotKdfKind::PassphraseScrypt);
        assert_eq!(
            pp_mgr.get(&scope, &name).await.unwrap().as_deref(),
            Some("sk-phase3-secret")
        );
        assert_eq!(pp_mgr.read_vault_dek().await.unwrap().unwrap(), original_dek);

        // Old OS keyring entry was wiped, so silent backend can no longer open the vault.
        assert!(backend.get(&scope, &name).await.is_err());

        // Clearing in-memory secrets wipes cached passphrase immediately.
        pp_mgr.clear_in_memory_secrets();
        assert!(pp_mgr.get(&scope, &name).await.is_err());

        // Wrong passphrase fails; correct passphrase unlocks cleanly.
        assert!(unlock_vault_with_passphrase_sync(dir.path().to_path_buf(), "wrong-passphrase").is_err());
        let unlocked = unlock_vault_with_passphrase_sync(dir.path().to_path_buf(), "my-strong-passphrase").unwrap();
        assert_eq!(
            unlocked.get(&scope, &name).await.unwrap().as_deref(),
            Some("sk-phase3-secret")
        );

        // Rotate passphrase.
        let rotated = unlocked
            .change_passphrase("my-strong-passphrase", "rotated-passphrase-2026")
            .await
            .unwrap();
        assert!(unlock_vault_with_passphrase_sync(dir.path().to_path_buf(), "my-strong-passphrase").is_err());
        assert_eq!(
            rotated.get(&scope, &name).await.unwrap().as_deref(),
            Some("sk-phase3-secret")
        );

        // Disable passphrase lock: restores os-keyring slot while keeping DEK and secrets intact.
        let restored_backend = LocalSecretsBackend::new(
            dir.path().to_path_buf(),
            Arc::new(SuppliedPassphraseStore::for_vault_unlock("rotated-passphrase-2026").unwrap()),
        );
        let keyring_mgr = restored_backend
            .disable_passphrase_lock_sync("rotated-passphrase-2026", os_keyring.clone())
            .unwrap();
        let slots_after = inspect_vault_slots_on_disk(dir.path()).unwrap();
        assert_eq!(slots_after.len(), 1);
        assert_eq!(slots_after[0].id, DEFAULT_KEYRING_SLOT_ID);
        assert_eq!(slots_after[0].kdf_kind, VaultSlotKdfKind::KeyringHkdfSha256);
        assert_eq!(
            keyring_mgr.get(&scope, &name).await.unwrap().as_deref(),
            Some("sk-phase3-secret")
        );
        assert_eq!(keyring_mgr.read_vault_dek().await.unwrap().unwrap(), original_dek);

        // Disaster recovery: delete local.vault completely and rebuild from Master DEK with a new passphrase.
        fs::remove_file(dir.path().join("secrets").join(LOCAL_VAULT_FILENAME)).unwrap();
        let recovered = recover_vault_with_dek_sync(
            dir.path().to_path_buf(),
            &original_dek,
            Some("recovered-passphrase"),
            os_keyring,
        )
        .unwrap();
        assert_eq!(recovered.read_vault_dek().await.unwrap().unwrap(), original_dek);
        assert_eq!(
            inspect_vault_slots_on_disk(dir.path()).unwrap()[0].id,
            USER_PASSPHRASE_SLOT_ID
        );
    }

    #[tokio::test]
    async fn biometric_slot_lifecycle_with_passphrase_coexistence_and_zeroize() {
        let dir = tempfile::tempdir().unwrap();
        let os_keyring = Arc::new(MockKeyringStore::new());
        let backend = LocalSecretsBackend::new(dir.path().to_path_buf(), os_keyring.clone());
        let scope = SecretScope::Global;
        let name = SecretName::new("BIO_KEY").unwrap();

        backend.set(&scope, &name, "sk-phase4-tpm").await.unwrap();
        let original_dek = backend.read_vault_dek().await.unwrap().unwrap();

        // Enroll TPM biometric slot; silent os-keyring slot must be removed.
        let bio_secret = Zeroizing::new([0x5A_u8; 32]);
        let bio_mgr = backend
            .enable_biometric_lock_sync(
                PlatformBiometricProvider::WindowsTpmHello,
                "MeridianVaultTpm_test".into(),
                "d3JhcHBlZC10cG0ta2Vr".into(),
                bio_secret.clone(),
                os_keyring.clone(),
            )
            .unwrap();
        let desc = inspect_biometric_slot_on_disk(dir.path()).unwrap().unwrap();
        assert_eq!(desc.provider, PlatformBiometricProvider::WindowsTpmHello);
        assert_eq!(desc.key_id, "MeridianVaultTpm_test");
        assert_eq!(
            bio_mgr.get(&scope, &name).await.unwrap().as_deref(),
            Some("sk-phase4-tpm")
        );
        assert_eq!(bio_mgr.read_vault_dek().await.unwrap().unwrap(), original_dek);

        // Clearing in-memory secrets zeroizes the biometric session secret immediately.
        bio_mgr.clear_in_memory_secrets();
        assert!(bio_mgr.get(&scope, &name).await.is_err());

        // Wrong biometric secret fails; right secret unlocks cleanly.
        assert!(
            unlock_vault_with_biometric_secret_sync(
                dir.path().to_path_buf(),
                PlatformBiometricProvider::WindowsTpmHello,
                Zeroizing::new([0x11_u8; 32]),
            )
            .is_err()
        );
        let unlocked = unlock_vault_with_biometric_secret_sync(
            dir.path().to_path_buf(),
            PlatformBiometricProvider::WindowsTpmHello,
            bio_secret.clone(),
        )
        .unwrap();
        assert_eq!(
            unlocked.get(&scope, &name).await.unwrap().as_deref(),
            Some("sk-phase4-tpm")
        );

        // Layer a fallback passphrase alongside the biometric slot.
        let both_mgr = unlocked.enable_passphrase_lock("layered-pass-2026").await.unwrap();
        let slots = inspect_vault_slots_on_disk(dir.path()).unwrap();
        assert_eq!(slots.len(), 2);
        assert!(slots.iter().any(|s| s.kdf_kind == VaultSlotKdfKind::WindowsTpmHello));
        assert!(slots.iter().any(|s| s.kdf_kind == VaultSlotKdfKind::PassphraseScrypt));
        assert_eq!(
            both_mgr.get(&scope, &name).await.unwrap().as_deref(),
            Some("sk-phase4-tpm")
        );

        // Disabling biometric while passphrase exists keeps passphrase slot (no os-keyring restored).
        let (removed, pp_only_mgr) = both_mgr.disable_biometric_lock(None).await.unwrap();
        assert_eq!(removed.unwrap().key_id, "MeridianVaultTpm_test");
        let slots_after = inspect_vault_slots_on_disk(dir.path()).unwrap();
        assert_eq!(slots_after.len(), 1);
        assert_eq!(slots_after[0].kdf_kind, VaultSlotKdfKind::PassphraseScrypt);
        assert_eq!(
            pp_only_mgr.get(&scope, &name).await.unwrap().as_deref(),
            Some("sk-phase4-tpm")
        );
    }

    #[tokio::test]
    async fn default_keyring_is_blocked_in_tests_and_mismatched_keyring_entry_is_never_deleted() {
        // 1. DefaultKeyringStore must refuse all operations in unit tests so tests
        //    can never mutate the developer's host OS credential manager.
        let default_store = DefaultKeyringStore;
        assert!(default_store.load("meridian", "secrets|meridian").is_err());
        assert!(default_store.save("meridian", "secrets|meridian", "x").is_err());
        assert!(default_store.delete("meridian", "secrets|meridian").is_err());

        // 2. If another profile's credential occupies the shared OS keyring slot,
        //    enabling passphrase or biometric lock on a different vault must NOT delete it.
        let shared_os_keyring = Arc::new(MockKeyringStore::new());
        let dir_a = tempfile::tempdir().unwrap();
        let backend_a = LocalSecretsBackend::new(dir_a.path().to_path_buf(), shared_os_keyring.clone());
        let scope = SecretScope::Global;
        let name = SecretName::new("PROFILE_KEY").unwrap();
        backend_a.set(&scope, &name, "profile-a-secret").await.unwrap();

        // Profile B has its own local.vault originally bound to a different keyring secret,
        // while `shared_os_keyring` holds Profile A's credential.
        let dir_b = tempfile::tempdir().unwrap();
        let keyring_b = Arc::new(MockKeyringStore::new());
        let backend_b = LocalSecretsBackend::new_with_os_keyring(
            dir_b.path().to_path_buf(),
            keyring_b.clone(),
            shared_os_keyring.clone(),
        );
        backend_b.set(&scope, &name, "profile-b-secret").await.unwrap();

        // Enable passphrase lock on Profile B -> must NOT delete Profile A's entry in shared_os_keyring!
        let _pp_b = backend_b.enable_passphrase_lock("profile-b-pass").await.unwrap();
        assert_eq!(
            backend_a.get(&scope, &name).await.unwrap().as_deref(),
            Some("profile-a-secret")
        );
    }
}
