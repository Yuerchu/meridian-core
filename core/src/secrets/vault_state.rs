//! Non-secret vault state metadata stored at `{data_dir}/vault-state.json`.
//!
//! Records whether `meridian.db` is encrypted, the SQLCipher key format, the
//! non-secret Master DEK fingerprint, and whether the user has confirmed
//! backing up their Recovery Key. Contains zero secret material.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use super::private_fs::write_private_atomically;

pub const VAULT_STATE_FILENAME: &str = "vault-state.json";
pub const VAULT_STATE_VERSION: u8 = 1;
pub const VAULT_DB_FORMAT_SQLCIPHER4_RAWKEY_V1: &str = "sqlcipher4-rawkey-v1";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct VaultStateMetadata {
    pub version: u8,
    pub db_encrypted: bool,
    pub format: String,
    pub dek_fingerprint: String,
    pub recovery_key_backed_up_at: Option<i64>,
}

impl VaultStateMetadata {
    pub fn new_encrypted(dek_fingerprint: String, recovery_key_backed_up_at: Option<i64>) -> Self {
        Self {
            version: VAULT_STATE_VERSION,
            db_encrypted: true,
            format: VAULT_DB_FORMAT_SQLCIPHER4_RAWKEY_V1.to_owned(),
            dek_fingerprint,
            recovery_key_backed_up_at,
        }
    }
}

pub fn vault_state_path(data_dir: &Path) -> PathBuf {
    data_dir.join(VAULT_STATE_FILENAME)
}

/// Read `{data_dir}/vault-state.json` if present. Decode errors and unsupported
/// versions fail loudly rather than returning a guessed default.
pub fn read_vault_state(data_dir: &Path) -> Result<Option<VaultStateMetadata>> {
    let path = vault_state_path(data_dir);
    if !path.exists() {
        return Ok(None);
    }
    let raw = fs::read(&path).with_context(|| format!("failed to read vault state at {}", path.display()))?;
    let state: VaultStateMetadata =
        serde_json::from_slice(&raw).with_context(|| format!("invalid vault state at {}", path.display()))?;
    ensure!(
        state.version == VAULT_STATE_VERSION,
        "unsupported vault state version {} (expected {VAULT_STATE_VERSION})",
        state.version
    );
    ensure!(
        state.format == VAULT_DB_FORMAT_SQLCIPHER4_RAWKEY_V1,
        "unsupported vault database format `{}`",
        state.format
    );
    ensure!(
        !state.dek_fingerprint.trim().is_empty(),
        "vault state dek_fingerprint is empty"
    );
    Ok(Some(state))
}

/// Atomically persist `{data_dir}/vault-state.json` with owner-only permissions.
pub fn write_vault_state(data_dir: &Path, state: &VaultStateMetadata) -> Result<()> {
    let encoded = serde_json::to_vec_pretty(state).context("failed to serialize vault state")?;
    write_private_atomically(&vault_state_path(data_dir), &encoded)
}

/// Record that the user has backed up their Recovery Key at `backed_up_at_ms`.
pub fn mark_recovery_key_backed_up(
    data_dir: &Path,
    dek_fingerprint: String,
    backed_up_at_ms: i64,
) -> Result<VaultStateMetadata> {
    let mut state =
        read_vault_state(data_dir)?.unwrap_or_else(|| VaultStateMetadata::new_encrypted(dek_fingerprint.clone(), None));
    state.dek_fingerprint = dek_fingerprint;
    state.recovery_key_backed_up_at = Some(backed_up_at_ms);
    write_vault_state(data_dir, &state)?;
    Ok(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vault_state_round_trips_and_rejects_unknown_fields() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read_vault_state(dir.path()).unwrap(), None);

        let initial = VaultStateMetadata::new_encrypted("AAAA-BBBB-CCCC-DDDD".into(), None);
        write_vault_state(dir.path(), &initial).unwrap();
        assert_eq!(read_vault_state(dir.path()).unwrap(), Some(initial));

        let updated = mark_recovery_key_backed_up(dir.path(), "AAAA-BBBB-CCCC-DDDD".into(), 123_456).unwrap();
        assert_eq!(updated.recovery_key_backed_up_at, Some(123_456));
        assert_eq!(read_vault_state(dir.path()).unwrap(), Some(updated));

        fs::write(
            vault_state_path(dir.path()),
            r#"{"version":1,"db_encrypted":true,"format":"sqlcipher4-rawkey-v1","dek_fingerprint":"AAAA","recovery_key_backed_up_at":null,"extra":1}"#,
        )
        .unwrap();
        assert!(read_vault_state(dir.path()).is_err());
    }
}
