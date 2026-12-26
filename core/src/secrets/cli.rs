//! Out-of-band disaster recovery operations shared by `meridian --vault`
//! (pre-Tauri CLI) and the standalone `meridian-recover` binary (#57).
//!
//! Every operation accepts the user's self-contained Recovery Key (`MRK1-...`)
//! and works even if the GUI app cannot start, the OS keystore/TPM was wiped,
//! or `local.vault` itself was deleted.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use zeroize::Zeroizing;

use crate::db::sea::cipher::{
    DbExportReport, DbFileState, DbKey, DbVerifyReport, export_encrypted_to_plaintext, inspect_db_file,
    verify_encrypted_db,
};
use crate::keyring::KeyringStore;
use crate::secrets::SecretsManager;
use crate::secrets::envelope::{VaultEnvelope, open_vault_with_dek};
use crate::secrets::recovery::{decode_recovery_key, dek_fingerprint};
use crate::secrets::vault_state::{VaultStateMetadata, read_vault_state, write_vault_state};

pub const DEFAULT_DESKTOP_DIR_NAME: &str = "cn.yuxiaoqiu.meridian";

/// Resolve the desktop app's default data directory (`<platform data dir>/cn.yuxiaoqiu.meridian`).
pub fn default_desktop_data_dir() -> Option<PathBuf> {
    dirs::data_dir().map(|base| base.join(DEFAULT_DESKTOP_DIR_NAME))
}

pub struct DerivedKeyReport {
    pub dek_fingerprint: String,
    pub pragma_key_literal: Zeroizing<String>,
    pub raw_hex: Zeroizing<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VaultVerifySummary {
    pub dek_fingerprint: String,
    pub db_state: DbFileState,
    pub db_verify: Option<DbVerifyReport>,
    pub local_vault_present: bool,
    pub local_vault_decrypted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VaultRepairSummary {
    pub dek_fingerprint: String,
    pub db_verified: bool,
    pub local_vault_rebound: bool,
}

/// Derive the SQLCipher 4 raw key directly from a Recovery Key (`MRK1-...`),
/// without touching any files on disk.
pub fn derive_key_from_recovery_key(recovery_key: &str) -> Result<DerivedKeyReport, String> {
    let dek = decode_recovery_key(recovery_key).map_err(|e| e.to_string())?;
    let db_key = DbKey::from_master_dek(&dek)?;
    Ok(DerivedKeyReport {
        dek_fingerprint: dek_fingerprint(&dek),
        pragma_key_literal: db_key.pragma_key_value(),
        raw_hex: db_key.raw_hex(),
    })
}

/// Verify that `recovery_key` decrypts `{data_dir}/meridian.db` (and
/// `{data_dir}/secrets/local.vault` if present) and passes `PRAGMA integrity_check`.
pub async fn verify_data_dir(data_dir: &Path, recovery_key: &str) -> Result<VaultVerifySummary, String> {
    let dek = decode_recovery_key(recovery_key).map_err(|e| e.to_string())?;
    let fingerprint = dek_fingerprint(&dek);
    let db_key = DbKey::from_master_dek(&dek)?;

    let db_path = data_dir.join("meridian.db");
    let db_state = inspect_db_file(&db_path).map_err(|e| format!("failed to inspect {}: {e}", db_path.display()))?;
    let db_verify = match db_state {
        DbFileState::Encrypted => Some(verify_encrypted_db(&db_path, &db_key).await?),
        DbFileState::Plaintext | DbFileState::Missing => None,
    };

    let vault_path = data_dir.join("secrets").join("local.vault");
    let local_vault_present = vault_path.exists();
    let local_vault_decrypted = if local_vault_present {
        let raw = std::fs::read(&vault_path).map_err(|e| format!("failed to read {}: {e}", vault_path.display()))?;
        let env: VaultEnvelope =
            serde_json::from_slice(&raw).map_err(|e| format!("failed to parse {}: {e}", vault_path.display()))?;
        open_vault_with_dek(&env, &dek).is_ok()
    } else {
        false
    };

    Ok(VaultVerifySummary {
        dek_fingerprint: fingerprint,
        db_state,
        db_verify,
        local_vault_present,
        local_vault_decrypted,
    })
}

/// Export `{data_dir}/meridian.db` to a plaintext SQLite file at `out_path`
/// using only the Recovery Key. Works even if `local.vault` is missing.
pub async fn export_data_dir(data_dir: &Path, recovery_key: &str, out_path: &Path) -> Result<DbExportReport, String> {
    let dek = decode_recovery_key(recovery_key).map_err(|e| e.to_string())?;
    let db_key = DbKey::from_master_dek(&dek)?;
    let db_path = data_dir.join("meridian.db");
    match inspect_db_file(&db_path).map_err(|e| format!("failed to inspect {}: {e}", db_path.display()))? {
        DbFileState::Encrypted => export_encrypted_to_plaintext(&db_path, &db_key, out_path).await,
        DbFileState::Plaintext => Err(format!(
            "{} is already a plaintext SQLite database (no decryption required)",
            db_path.display()
        )),
        DbFileState::Missing => Err(format!("database file not found at {}", db_path.display())),
    }
}

/// Verify `recovery_key` against `{data_dir}/meridian.db` (if encrypted), then
/// re-bind the primary OS keyring slot in `local.vault` so Meridian can boot
/// normally again on this machine.
pub async fn repair_primary_slot(data_dir: &Path, recovery_key: &str) -> Result<VaultRepairSummary, String> {
    let secrets = SecretsManager::new(data_dir.to_path_buf());
    repair_primary_slot_with_manager(data_dir, recovery_key, &secrets).await
}

pub async fn repair_primary_slot_with_keyring(
    data_dir: &Path,
    recovery_key: &str,
    keyring_store: Arc<dyn KeyringStore>,
) -> Result<VaultRepairSummary, String> {
    let secrets = SecretsManager::new_with_keyring_store(data_dir.to_path_buf(), keyring_store);
    repair_primary_slot_with_manager(data_dir, recovery_key, &secrets).await
}

async fn repair_primary_slot_with_manager(
    data_dir: &Path,
    recovery_key: &str,
    secrets: &SecretsManager,
) -> Result<VaultRepairSummary, String> {
    let dek = decode_recovery_key(recovery_key).map_err(|e| e.to_string())?;
    let fingerprint = dek_fingerprint(&dek);
    let db_key = DbKey::from_master_dek(&dek)?;

    let db_path = data_dir.join("meridian.db");
    let db_state = inspect_db_file(&db_path).map_err(|e| format!("failed to inspect {}: {e}", db_path.display()))?;
    let db_verified = match db_state {
        DbFileState::Encrypted => {
            verify_encrypted_db(&db_path, &db_key).await?;
            true
        }
        DbFileState::Plaintext | DbFileState::Missing => false,
    };

    secrets
        .rebind_primary_slot_with_dek(&dek)
        .await
        .map_err(|e| format!("failed to rebind primary vault slot: {e}"))?;

    if db_verified {
        let prev = read_vault_state(data_dir).ok().flatten();
        let backed_up_at = prev
            .filter(|s| s.dek_fingerprint == fingerprint)
            .and_then(|s| s.recovery_key_backed_up_at);
        let state = VaultStateMetadata::new_encrypted(fingerprint.clone(), backed_up_at);
        let _ = write_vault_state(data_dir, &state);
    }

    Ok(VaultRepairSummary {
        dek_fingerprint: fingerprint,
        db_verified,
        local_vault_rebound: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keyring::test_support::MockKeyringStore;
    use crate::secrets::recovery::encode_recovery_key;

    #[tokio::test]
    async fn disaster_recovery_works_even_when_local_vault_and_keyring_are_wiped() {
        let dir = tempfile::tempdir().unwrap();
        let keyring1 = Arc::new(MockKeyringStore::new());
        let secrets1 = Arc::new(SecretsManager::new_with_keyring_store(
            dir.path().to_path_buf(),
            keyring1,
        ));

        // Simulate an encrypted install
        let outcome = secrets1.ensure_vault_dek().await.unwrap();
        let recovery_key = encode_recovery_key(&outcome.dek);
        let db_key = DbKey::from_master_dek(&outcome.dek).unwrap();
        let db_path = dir.path().join("meridian.db");
        crate::db::sea::bridge::migrate_file_with_key(&db_path, Some(&db_key))
            .await
            .unwrap();
        let db = crate::db::sea::open_encrypted(&db_path, &db_key).await.unwrap();
        db.write(async |tx| crate::db::sea::ops::preference::set(tx, "disaster.test", "still-here", 99).await)
            .await
            .unwrap();
        db.checkpoint_and_close().await.unwrap();

        // Wipe `local.vault` AND start with a brand-new empty OS keyring!
        std::fs::remove_dir_all(dir.path().join("secrets")).unwrap();
        assert!(!dir.path().join("secrets").join("local.vault").exists());

        // 1. `derive_key_from_recovery_key` works offline
        let derived = derive_key_from_recovery_key(&recovery_key).unwrap();
        assert_eq!(derived.pragma_key_literal.as_str(), db_key.pragma_key_value().as_str());

        // 2. `verify_data_dir` confirms DB decrypts even without `local.vault`
        let summary = verify_data_dir(dir.path(), &recovery_key).await.unwrap();
        assert_eq!(summary.db_state, DbFileState::Encrypted);
        assert!(summary.db_verify.unwrap().integrity_ok);
        assert!(!summary.local_vault_present);

        // 3. `export_data_dir` rescues plaintext DB without `local.vault`
        let rescued_path = dir.path().join("rescued.db");
        export_data_dir(dir.path(), &recovery_key, &rescued_path).await.unwrap();
        let rescued_db = crate::db::sea::open(&rescued_path).await.unwrap();
        assert_eq!(
            crate::db::sea::ops::preference::get(&rescued_db, "disaster.test")
                .await
                .unwrap()
                .as_deref(),
            Some("still-here")
        );
        rescued_db.checkpoint_and_close().await.unwrap();

        // 4. `repair_primary_slot_with_keyring` re-creates `local.vault` on a fresh OS keyring
        let fresh_keyring = Arc::new(MockKeyringStore::new());
        let repair = repair_primary_slot_with_keyring(dir.path(), &recovery_key, fresh_keyring.clone())
            .await
            .unwrap();
        assert!(repair.db_verified);
        assert!(repair.local_vault_rebound);

        // Now normal `SecretsManager` on `fresh_keyring` reads the exact same Master DEK and opens the DB!
        let recovered_secrets = SecretsManager::new_with_keyring_store(dir.path().to_path_buf(), fresh_keyring);
        let recovered_dek = recovered_secrets.read_vault_dek().await.unwrap().unwrap();
        assert_eq!(&recovered_dek[..], &outcome.dek[..]);
        let reopened = crate::db::sea::open_encrypted(&db_path, &DbKey::from_master_dek(&recovered_dek).unwrap())
            .await
            .unwrap();
        assert_eq!(
            crate::db::sea::ops::preference::get(&reopened, "disaster.test")
                .await
                .unwrap()
                .as_deref(),
            Some("still-here")
        );
        reopened.checkpoint_and_close().await.unwrap();
    }
}
