//! Non-secret vault state metadata stored at `{data_dir}/vault-state.json`.
//!
//! Records whether `meridian.db` is encrypted, the SQLCipher key format, the
//! non-secret Master DEK fingerprint, Recovery Key backup confirmation, and
//! interactive lock/auto-lock policy. Contains zero secret material.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use super::private_fs::write_private_atomically;

pub const VAULT_STATE_FILENAME: &str = "vault-state.json";
pub const VAULT_STATE_VERSION_V1: u8 = 1;
pub const VAULT_STATE_VERSION_V2: u8 = 2;
pub const VAULT_STATE_VERSION: u8 = 3;
pub const VAULT_DB_FORMAT_SQLCIPHER4_RAWKEY_V1: &str = "sqlcipher4-rawkey-v1";

/// Non-secret interactive lock & auto-lock policy stored alongside vault state.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct VaultLockPolicy {
    /// Whether the user has enabled a local `PassphraseScrypt` lock slot.
    pub passphrase_enabled: bool,
    /// Whether the user has enabled a platform biometric/hardware lock slot
    /// (Windows TPM 2.0 + Hello, Windows DPAPI + Hello fallback, Android
    /// Keystore BiometricPrompt, or macOS Touch ID).
    pub biometric_enabled: bool,
    /// Require unlocking interactively on cold start.
    pub lock_on_startup: bool,
    /// Auto-lock after this many minutes of OS inactivity (`None` = disabled).
    pub idle_lock_minutes: Option<u32>,
    /// Auto-lock immediately when the OS sleeps or the screen locks.
    pub lock_on_suspend_or_screen_lock: bool,
    /// Defer idle auto-lock while an agent turn is actively streaming; manual
    /// lock and OS screen-lock/sleep always lock immediately.
    pub defer_idle_lock_during_active_turn: bool,
}

impl Default for VaultLockPolicy {
    fn default() -> Self {
        Self {
            passphrase_enabled: false,
            biometric_enabled: false,
            lock_on_startup: false,
            idle_lock_minutes: None,
            lock_on_suspend_or_screen_lock: false,
            defer_idle_lock_during_active_turn: true,
        }
    }
}

impl VaultLockPolicy {
    pub fn validate(&self) -> Result<()> {
        if let Some(minutes) = self.idle_lock_minutes {
            ensure!(
                (1..=1440).contains(&minutes),
                "idle_lock_minutes must be between 1 and 1440, got {minutes}"
            );
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct VaultStateMetadata {
    pub version: u8,
    pub db_encrypted: bool,
    pub format: String,
    pub dek_fingerprint: String,
    pub recovery_key_backed_up_at: Option<i64>,
    pub lock_policy: VaultLockPolicy,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct VaultStateMetadataV1 {
    version: u8,
    db_encrypted: bool,
    format: String,
    dek_fingerprint: String,
    recovery_key_backed_up_at: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct VaultLockPolicyV2 {
    passphrase_enabled: bool,
    lock_on_startup: bool,
    idle_lock_minutes: Option<u32>,
    lock_on_suspend_or_screen_lock: bool,
    defer_idle_lock_during_active_turn: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct VaultStateMetadataV2 {
    version: u8,
    db_encrypted: bool,
    format: String,
    dek_fingerprint: String,
    recovery_key_backed_up_at: Option<i64>,
    lock_policy: VaultLockPolicyV2,
}

impl VaultStateMetadata {
    pub fn new_encrypted(dek_fingerprint: String, recovery_key_backed_up_at: Option<i64>) -> Self {
        Self::new_encrypted_with_policy(dek_fingerprint, recovery_key_backed_up_at, VaultLockPolicy::default())
    }

    pub fn new_encrypted_with_policy(
        dek_fingerprint: String,
        recovery_key_backed_up_at: Option<i64>,
        lock_policy: VaultLockPolicy,
    ) -> Self {
        Self {
            version: VAULT_STATE_VERSION,
            db_encrypted: true,
            format: VAULT_DB_FORMAT_SQLCIPHER4_RAWKEY_V1.to_owned(),
            dek_fingerprint,
            recovery_key_backed_up_at,
            lock_policy,
        }
    }
}

pub fn vault_state_path(data_dir: &Path) -> PathBuf {
    data_dir.join(VAULT_STATE_FILENAME)
}

/// Read `{data_dir}/vault-state.json` if present (upgrading v1 records in memory
/// to v2 with default lock policy). Decode errors, unknown fields, and
/// unsupported versions fail loudly rather than returning a guessed default.
pub fn read_vault_state(data_dir: &Path) -> Result<Option<VaultStateMetadata>> {
    let path = vault_state_path(data_dir);
    if !path.exists() {
        return Ok(None);
    }
    let raw = fs::read(&path).with_context(|| format!("failed to read vault state at {}", path.display()))?;
    let probe: serde_json::Value =
        serde_json::from_slice(&raw).with_context(|| format!("invalid JSON in vault state at {}", path.display()))?;
    let version = probe
        .get("version")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| anyhow::anyhow!("vault state at {} is missing integer `version`", path.display()))?;

    let state = match version as u8 {
        VAULT_STATE_VERSION_V1 => {
            let v1: VaultStateMetadataV1 = serde_json::from_slice(&raw)
                .with_context(|| format!("invalid v1 vault state at {}", path.display()))?;
            ensure!(
                v1.version == VAULT_STATE_VERSION_V1,
                "mismatched v1 vault state version"
            );
            VaultStateMetadata {
                version: VAULT_STATE_VERSION,
                db_encrypted: v1.db_encrypted,
                format: v1.format,
                dek_fingerprint: v1.dek_fingerprint,
                recovery_key_backed_up_at: v1.recovery_key_backed_up_at,
                lock_policy: VaultLockPolicy::default(),
            }
        }
        VAULT_STATE_VERSION_V2 => {
            let v2: VaultStateMetadataV2 = serde_json::from_slice(&raw)
                .with_context(|| format!("invalid v2 vault state at {}", path.display()))?;
            ensure!(
                v2.version == VAULT_STATE_VERSION_V2,
                "mismatched v2 vault state version"
            );
            VaultStateMetadata {
                version: VAULT_STATE_VERSION,
                db_encrypted: v2.db_encrypted,
                format: v2.format,
                dek_fingerprint: v2.dek_fingerprint,
                recovery_key_backed_up_at: v2.recovery_key_backed_up_at,
                lock_policy: VaultLockPolicy {
                    passphrase_enabled: v2.lock_policy.passphrase_enabled,
                    biometric_enabled: false,
                    lock_on_startup: v2.lock_policy.lock_on_startup,
                    idle_lock_minutes: v2.lock_policy.idle_lock_minutes,
                    lock_on_suspend_or_screen_lock: v2.lock_policy.lock_on_suspend_or_screen_lock,
                    defer_idle_lock_during_active_turn: v2.lock_policy.defer_idle_lock_during_active_turn,
                },
            }
        }
        VAULT_STATE_VERSION => serde_json::from_slice::<VaultStateMetadata>(&raw)
            .with_context(|| format!("invalid v3 vault state at {}", path.display()))?,
        other => anyhow::bail!(
            "unsupported vault state version {other} (expected {VAULT_STATE_VERSION_V1}, {VAULT_STATE_VERSION_V2}, or {VAULT_STATE_VERSION})"
        ),
    };

    ensure!(
        state.format == VAULT_DB_FORMAT_SQLCIPHER4_RAWKEY_V1,
        "unsupported vault database format `{}`",
        state.format
    );
    ensure!(
        !state.dek_fingerprint.trim().is_empty(),
        "vault state dek_fingerprint is empty"
    );
    state.lock_policy.validate()?;
    Ok(Some(state))
}

/// Atomically persist `{data_dir}/vault-state.json` with owner-only permissions.
pub fn write_vault_state(data_dir: &Path, state: &VaultStateMetadata) -> Result<()> {
    state.lock_policy.validate()?;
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
    state.version = VAULT_STATE_VERSION;
    state.dek_fingerprint = dek_fingerprint;
    state.recovery_key_backed_up_at = Some(backed_up_at_ms);
    write_vault_state(data_dir, &state)?;
    Ok(state)
}

/// Persist an updated [`VaultLockPolicy`] while preserving DEK fingerprint and
/// recovery backup timestamp.
pub fn update_vault_lock_policy(
    data_dir: &Path,
    dek_fingerprint: String,
    policy: VaultLockPolicy,
) -> Result<VaultStateMetadata> {
    policy.validate()?;
    let mut state = read_vault_state(data_dir)?.unwrap_or_else(|| {
        VaultStateMetadata::new_encrypted_with_policy(dek_fingerprint.clone(), None, policy.clone())
    });
    state.version = VAULT_STATE_VERSION;
    if !dek_fingerprint.trim().is_empty() {
        state.dek_fingerprint = dek_fingerprint;
    }
    state.lock_policy = policy;
    write_vault_state(data_dir, &state)?;
    Ok(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vault_state_round_trips_upgrades_v1_and_rejects_unknown_fields() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read_vault_state(dir.path()).unwrap(), None);

        // v1 file upgrades cleanly to v2 with default lock policy.
        fs::write(
            vault_state_path(dir.path()),
            r#"{"version":1,"db_encrypted":true,"format":"sqlcipher4-rawkey-v1","dek_fingerprint":"AAAA-BBBB","recovery_key_backed_up_at":99}"#,
        )
        .unwrap();
        let upgraded = read_vault_state(dir.path()).unwrap().unwrap();
        assert_eq!(upgraded.version, VAULT_STATE_VERSION);
        assert_eq!(upgraded.dek_fingerprint, "AAAA-BBBB");
        assert_eq!(upgraded.recovery_key_backed_up_at, Some(99));
        assert_eq!(upgraded.lock_policy, VaultLockPolicy::default());

        // v2 file upgrades cleanly to v3 with biometric_enabled = false.
        fs::write(
            vault_state_path(dir.path()),
            r#"{"version":2,"db_encrypted":true,"format":"sqlcipher4-rawkey-v1","dek_fingerprint":"AAAA-BBBB","recovery_key_backed_up_at":99,"lock_policy":{"passphrase_enabled":true,"lock_on_startup":true,"idle_lock_minutes":10,"lock_on_suspend_or_screen_lock":true,"defer_idle_lock_during_active_turn":false}}"#,
        )
        .unwrap();
        let upgraded_v2 = read_vault_state(dir.path()).unwrap().unwrap();
        assert_eq!(upgraded_v2.version, VAULT_STATE_VERSION);
        assert!(upgraded_v2.lock_policy.passphrase_enabled);
        assert!(!upgraded_v2.lock_policy.biometric_enabled);
        assert_eq!(upgraded_v2.lock_policy.idle_lock_minutes, Some(10));

        // Policy updates persist cleanly.
        let policy = VaultLockPolicy {
            passphrase_enabled: true,
            biometric_enabled: true,
            lock_on_startup: true,
            idle_lock_minutes: Some(15),
            lock_on_suspend_or_screen_lock: true,
            defer_idle_lock_during_active_turn: true,
        };
        let saved = update_vault_lock_policy(dir.path(), "AAAA-BBBB".into(), policy.clone()).unwrap();
        assert_eq!(saved.lock_policy, policy);
        assert_eq!(saved.recovery_key_backed_up_at, Some(99));
        assert_eq!(read_vault_state(dir.path()).unwrap(), Some(saved));

        // Unknown fields on v1 or v2 are strictly rejected.
        fs::write(
            vault_state_path(dir.path()),
            r#"{"version":1,"db_encrypted":true,"format":"sqlcipher4-rawkey-v1","dek_fingerprint":"AAAA","recovery_key_backed_up_at":null,"extra":1}"#,
        )
        .unwrap();
        assert!(read_vault_state(dir.path()).is_err());

        // Out-of-range idle timeout rejected.
        assert!(
            update_vault_lock_policy(
                dir.path(),
                "AAAA".into(),
                VaultLockPolicy {
                    idle_lock_minutes: Some(0),
                    ..VaultLockPolicy::default()
                },
            )
            .is_err()
        );
    }
}
