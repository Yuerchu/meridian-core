//! v2 multi-slot AEAD secrets vault envelope.
//!
//! Replaces `age::scrypt` for the machine-generated OS keychain secret while
//! preserving scrypt protection for human-supplied passphrases (`meridiand`):
//!
//! - A single random 256-bit Data Encryption Key (DEK) protects the vault.
//! - Each [`KeySlot`] wraps that same DEK under an independent Key Encryption
//!   Key (KEK), authenticated with slot-specific AAD. Rewriting the payload on
//!   `set`/`delete` reuses the DEK and preserves every other slot untouched —
//!   the prerequisite for #57 (recovery key, biometric, and hardware-key slots).
//! - Every payload write generates a fresh 32-byte `payload_salt` and derives a
//!   single-use AES-256-GCM subkey via HKDF-SHA256, avoiding 96-bit nonce reuse
//!   across arbitrary write counts.
//! - All key material and decrypted plaintext buffers are wrapped in
//!   [`Zeroizing`] so they are wiped on drop.

use std::collections::HashMap;
use std::sync::Mutex;

use anyhow::{Context, Result, anyhow, bail, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use rand::TryRng;
use rand::rngs::SysRng;
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::hkdf::{HKDF_SHA256, KeyType, Salt};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::keyring::KeyMaterialKind;

pub const VAULT_VERSION: u8 = 2;
pub const VAULT_CIPHER_AES_256_GCM: &str = "aes-256-gcm";
pub const DEFAULT_KEYRING_SLOT_ID: &str = "os-keyring";
pub const DEFAULT_PASSPHRASE_SLOT_ID: &str = "supplied-passphrase";
pub const USER_PASSPHRASE_SLOT_ID: &str = "user-passphrase";
pub const PLATFORM_BIOMETRIC_SLOT_ID: &str = "platform-biometric";

/// Platform hardware / biometric provider backing a [`KeySlotKdf::PlatformBiometric`] slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlatformBiometricProvider {
    WindowsTpmHello,
    WindowsDpapiHello,
    AndroidBiometricKeystore,
    MacosTouchIdKeychain,
}

impl PlatformBiometricProvider {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WindowsTpmHello => "windows_tpm_hello",
            Self::WindowsDpapiHello => "windows_dpapi_hello",
            Self::AndroidBiometricKeystore => "android_biometric_keystore",
            Self::MacosTouchIdKeychain => "macos_touch_id_keychain",
        }
    }
}

/// Non-secret metadata for an enrolled [`KeySlotKdf::PlatformBiometric`] slot,
/// read from `local.vault` while locked so the platform module can prompt the
/// user and unwrap `wrapped_kek` inside hardware (TPM 2.0 / Android Keystore /
/// Secure Enclave) or DPAPI fallback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlatformBiometricSlotDescriptor {
    pub id: String,
    pub provider: PlatformBiometricProvider,
    pub key_id: String,
    pub wrapped_kek: String,
}

const KEY_LEN: usize = 32;
const SALT_LEN: usize = 32;
const NONCE_LEN: usize = 12;

/// Zeroized 256-bit key material.
pub type SecretKeyBytes = Zeroizing<[u8; KEY_LEN]>;

/// Result of unlocking a v2 vault: the unwrapped DEK (reused across rewrites
/// so other key slots stay valid) and the decrypted payload bytes.
pub struct OpenedVault {
    pub dek: SecretKeyBytes,
    pub plaintext: Zeroizing<Vec<u8>>,
}

/// OWASP-compliant scrypt parameters (32 MiB) for human-supplied passphrases.
pub const DEFAULT_SCRYPT_LOG_N: u8 = 15;
pub const DEFAULT_SCRYPT_R: u32 = 8;
pub const DEFAULT_SCRYPT_P: u32 = 1;

/// Hard bounds when parsing untrusted/corrupted vault files so a malformed
/// parameter set cannot trigger OOM or CPU DoS.
const MIN_SCRYPT_LOG_N: u8 = 10;
const MAX_SCRYPT_LOG_N: u8 = 20;
const MAX_SCRYPT_R: u32 = 32;
const MAX_SCRYPT_P: u32 = 16;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct VaultEnvelope {
    pub version: u8,
    pub cipher: String,
    pub slots: Vec<KeySlot>,
    pub payload_salt: String,
    pub nonce: String,
    pub ciphertext: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct KeySlot {
    pub id: String,
    pub kdf: KeySlotKdf,
    pub nonce: String,
    pub wrapped_dek: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum KeySlotKdf {
    KeyringHkdfSha256 {
        salt: String,
    },
    PassphraseScrypt {
        salt: String,
        log_n: u8,
        r: u32,
        p: u32,
    },
    PlatformBiometric {
        provider: PlatformBiometricProvider,
        salt: String,
        key_id: String,
        wrapped_kek: String,
    },
}

impl KeySlotKdf {
    fn kind_str(&self) -> &'static str {
        match self {
            Self::KeyringHkdfSha256 { .. } => "keyring_hkdf_sha256",
            Self::PassphraseScrypt { .. } => "passphrase_scrypt",
            Self::PlatformBiometric { .. } => "platform_biometric",
        }
    }

    fn matches_material_kind(&self, kind: KeyMaterialKind) -> bool {
        matches!(
            (self, kind),
            (Self::KeyringHkdfSha256 { .. }, KeyMaterialKind::HighEntropyKeyring)
                | (Self::PassphraseScrypt { .. }, KeyMaterialKind::UserPassphrase)
                | (Self::PlatformBiometric { .. }, KeyMaterialKind::PlatformBiometricSecret)
        )
    }

    fn canonical_aad_suffix(&self) -> String {
        match self {
            Self::KeyringHkdfSha256 { salt } => format!("keyring_hkdf_sha256|{salt}"),
            Self::PassphraseScrypt { salt, log_n, r, p } => {
                format!("passphrase_scrypt|{salt}|{log_n}|{r}|{p}")
            }
            Self::PlatformBiometric {
                provider,
                salt,
                key_id,
                wrapped_kek,
            } => format!("platform_biometric|{}|{key_id}|{salt}|{wrapped_kek}", provider.as_str()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ScryptCacheKey {
    salt: Vec<u8>,
    log_n: u8,
    r: u32,
    p: u32,
    passphrase_digest: [u8; 32],
}

/// Process-local cache for derived scrypt KEKs only (never stores plaintext secrets).
///
/// `SuppliedPassphraseStore` (`meridiand`) protects `local.vault` with scrypt;
/// caching only the derived 32-byte KEK avoids re-running scrypt on every lookup
/// while still decrypting and zeroizing secrets on demand.
#[derive(Debug, Default)]
pub struct KekCache {
    scrypt: Mutex<HashMap<ScryptCacheKey, Zeroizing<[u8; KEY_LEN]>>>,
}

impl KekCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Clear and zeroize every cached derived scrypt KEK from process memory.
    pub fn clear(&self) {
        if let Ok(mut guard) = self.scrypt.lock() {
            guard.clear();
        }
    }

    fn get_or_derive_scrypt(
        &self,
        passphrase: &[u8],
        salt: &[u8],
        log_n: u8,
        r: u32,
        p: u32,
    ) -> Result<Zeroizing<[u8; KEY_LEN]>> {
        validate_scrypt_params(log_n, r, p)?;
        let digest: [u8; 32] = Sha256::digest(passphrase).into();
        let cache_key = ScryptCacheKey {
            salt: salt.to_vec(),
            log_n,
            r,
            p,
            passphrase_digest: digest,
        };
        if let Ok(guard) = self.scrypt.lock()
            && let Some(cached) = guard.get(&cache_key)
        {
            return Ok(cached.clone());
        }

        let params = scrypt::Params::new(log_n, r, p).map_err(|e| anyhow!("invalid scrypt params: {e}"))?;
        let mut derived = Zeroizing::new([0_u8; KEY_LEN]);
        scrypt::scrypt(passphrase, salt, &params, &mut derived[..])
            .map_err(|e| anyhow!("scrypt key derivation failed: {e}"))?;

        if let Ok(mut guard) = self.scrypt.lock() {
            // Bounded to prevent unbounded memory growth if salts rotate across a long-lived process.
            if guard.len() >= 16 {
                guard.clear();
            }
            guard.insert(cache_key, derived.clone());
        }
        Ok(derived)
    }
}

struct KeyLen32;

impl KeyType for KeyLen32 {
    fn len(&self) -> usize {
        KEY_LEN
    }
}

/// Derive a 32-byte domain-separated subkey using HKDF-SHA256.
///
/// Used by #57 SQLCipher database encryption to derive domain-isolated keys
/// from the unwrapped vault Master DEK.
pub fn derive_domain_key(dek: &[u8; KEY_LEN], domain: &str) -> Result<Zeroizing<[u8; KEY_LEN]>> {
    ensure!(!domain.is_empty(), "HKDF domain label must not be empty");
    derive_hkdf_sha256(dek, b"", domain.as_bytes())
}

fn derive_hkdf_sha256(ikm: &[u8], salt: &[u8], info: &[u8]) -> Result<Zeroizing<[u8; KEY_LEN]>> {
    let prk = Salt::new(HKDF_SHA256, salt).extract(ikm);
    let info_slices = [info];
    let okm = prk
        .expand(&info_slices, KeyLen32)
        .map_err(|_| anyhow!("HKDF-SHA256 expand failed"))?;
    let mut out = Zeroizing::new([0_u8; KEY_LEN]);
    okm.fill(&mut out[..]).map_err(|_| anyhow!("HKDF-SHA256 fill failed"))?;
    Ok(out)
}

fn random_bytes<const N: usize>() -> Result<Zeroizing<[u8; N]>> {
    let mut bytes = Zeroizing::new([0_u8; N]);
    let mut rng = SysRng;
    rng.try_fill_bytes(&mut bytes[..])
        .context("failed to read OS cryptographic randomness")?;
    Ok(bytes)
}

fn validate_scrypt_params(log_n: u8, r: u32, p: u32) -> Result<()> {
    ensure!(
        (MIN_SCRYPT_LOG_N..=MAX_SCRYPT_LOG_N).contains(&log_n),
        "scrypt log_n {log_n} is outside supported range {MIN_SCRYPT_LOG_N}..={MAX_SCRYPT_LOG_N}"
    );
    ensure!(
        (1..=MAX_SCRYPT_R).contains(&r),
        "scrypt r {r} is outside supported range 1..={MAX_SCRYPT_R}"
    );
    ensure!(
        (1..=MAX_SCRYPT_P).contains(&p),
        "scrypt p {p} is outside supported range 1..={MAX_SCRYPT_P}"
    );
    Ok(())
}

fn decode_fixed_b64<const N: usize>(encoded: &str, label: &str) -> Result<[u8; N]> {
    let bytes = BASE64_STANDARD
        .decode(encoded)
        .with_context(|| format!("invalid base64 in vault field `{label}`"))?;
    let len = bytes.len();
    bytes
        .try_into()
        .map_err(|_| anyhow!("vault field `{label}` must be {N} bytes, got {len}"))
}

fn slot_aad(slot_id: &str, kdf: &KeySlotKdf) -> String {
    format!(
        "meridian-vault-v{VAULT_VERSION}|slot|{slot_id}|{}",
        kdf.canonical_aad_suffix()
    )
}

fn payload_aad(version: u8, cipher: &str, payload_salt: &str) -> String {
    format!("meridian-vault-v{version}|payload|{cipher}|{payload_salt}")
}

fn aead_seal(key: &[u8; KEY_LEN], nonce: &[u8; NONCE_LEN], aad: &[u8], plaintext: &[u8]) -> Result<Vec<u8>> {
    let unbound = UnboundKey::new(&AES_256_GCM, key).map_err(|_| anyhow!("failed to initialize AES-256-GCM key"))?;
    let sealing_key = LessSafeKey::new(unbound);
    let mut in_out = Zeroizing::new(plaintext.to_vec());
    sealing_key
        .seal_in_place_append_tag(Nonce::assume_unique_for_key(*nonce), Aad::from(aad), &mut *in_out)
        .map_err(|_| anyhow!("AES-256-GCM encryption failed"))?;
    Ok(std::mem::take(&mut *in_out))
}

fn aead_open(
    key: &[u8; KEY_LEN],
    nonce: &[u8; NONCE_LEN],
    aad: &[u8],
    ciphertext: &[u8],
) -> Result<Zeroizing<Vec<u8>>> {
    let unbound = UnboundKey::new(&AES_256_GCM, key).map_err(|_| anyhow!("failed to initialize AES-256-GCM key"))?;
    let opening_key = LessSafeKey::new(unbound);
    let mut in_out = Zeroizing::new(ciphertext.to_vec());
    let plain_len = {
        let opened = opening_key
            .open_in_place(Nonce::assume_unique_for_key(*nonce), Aad::from(aad), &mut in_out)
            .map_err(|_| anyhow!("AES-256-GCM authentication failed"))?;
        opened.len()
    };
    in_out.truncate(plain_len);
    Ok(in_out)
}

fn derive_slot_kek(
    slot_id: &str,
    kdf: &KeySlotKdf,
    secret: &[u8],
    kek_cache: &KekCache,
) -> Result<Zeroizing<[u8; KEY_LEN]>> {
    match kdf {
        KeySlotKdf::KeyringHkdfSha256 { salt } => {
            let salt_bytes = decode_fixed_b64::<SALT_LEN>(salt, "slot.kdf.salt")?;
            let info = format!("meridian-vault-v{VAULT_VERSION}|slot|{slot_id}|{}", kdf.kind_str());
            derive_hkdf_sha256(secret, &salt_bytes, info.as_bytes())
        }
        KeySlotKdf::PassphraseScrypt { salt, log_n, r, p } => {
            let salt_bytes = decode_fixed_b64::<SALT_LEN>(salt, "slot.kdf.salt")?;
            kek_cache.get_or_derive_scrypt(secret, &salt_bytes, *log_n, *r, *p)
        }
        KeySlotKdf::PlatformBiometric {
            provider, salt, key_id, ..
        } => {
            let salt_bytes = decode_fixed_b64::<SALT_LEN>(salt, "slot.kdf.salt")?;
            let info = format!(
                "meridian-vault-v{VAULT_VERSION}|slot|{slot_id}|platform_biometric|{}|{key_id}",
                provider.as_str()
            );
            derive_hkdf_sha256(secret, &salt_bytes, info.as_bytes())
        }
    }
}

pub fn build_key_slot(
    dek: &[u8; KEY_LEN],
    slot_id: &str,
    secret: &[u8],
    kind: KeyMaterialKind,
    kek_cache: &KekCache,
) -> Result<KeySlot> {
    ensure!(!slot_id.trim().is_empty(), "key slot id must not be empty");
    let salt = random_bytes::<SALT_LEN>()?;
    let salt_b64 = BASE64_STANDARD.encode(&salt[..]);
    let kdf = match kind {
        KeyMaterialKind::HighEntropyKeyring => KeySlotKdf::KeyringHkdfSha256 { salt: salt_b64 },
        KeyMaterialKind::UserPassphrase => KeySlotKdf::PassphraseScrypt {
            salt: salt_b64,
            log_n: DEFAULT_SCRYPT_LOG_N,
            r: DEFAULT_SCRYPT_R,
            p: DEFAULT_SCRYPT_P,
        },
        KeyMaterialKind::PlatformBiometricSecret => {
            bail!("use build_platform_biometric_slot to construct a PlatformBiometric slot")
        }
    };
    let kek = derive_slot_kek(slot_id, &kdf, secret, kek_cache)?;
    let nonce = random_bytes::<NONCE_LEN>()?;
    let aad = slot_aad(slot_id, &kdf);
    let wrapped = aead_seal(&kek, &nonce, aad.as_bytes(), dek)?;
    Ok(KeySlot {
        id: slot_id.to_owned(),
        kdf,
        nonce: BASE64_STANDARD.encode(&nonce[..]),
        wrapped_dek: BASE64_STANDARD.encode(wrapped),
    })
}

/// Build an authenticated `PlatformBiometric` key slot wrapping `dek` under a
/// hardware/platform-protected 256-bit slot KEK secret.
pub fn build_platform_biometric_slot(
    dek: &[u8; KEY_LEN],
    slot_id: &str,
    provider: PlatformBiometricProvider,
    key_id: String,
    wrapped_kek: String,
    unwrapped_kek_secret_b64: &[u8],
) -> Result<KeySlot> {
    ensure!(!slot_id.trim().is_empty(), "key slot id must not be empty");
    ensure!(!key_id.trim().is_empty(), "biometric key_id must not be empty");
    ensure!(
        !wrapped_kek.trim().is_empty(),
        "biometric wrapped_kek must not be empty"
    );
    let salt = random_bytes::<SALT_LEN>()?;
    let kdf = KeySlotKdf::PlatformBiometric {
        provider,
        salt: BASE64_STANDARD.encode(&salt[..]),
        key_id,
        wrapped_kek,
    };
    let cache = KekCache::new();
    let kek = derive_slot_kek(slot_id, &kdf, unwrapped_kek_secret_b64, &cache)?;
    let nonce = random_bytes::<NONCE_LEN>()?;
    let aad = slot_aad(slot_id, &kdf);
    let wrapped = aead_seal(&kek, &nonce, aad.as_bytes(), dek)?;
    Ok(KeySlot {
        id: slot_id.to_owned(),
        kdf,
        nonce: BASE64_STANDARD.encode(&nonce[..]),
        wrapped_dek: BASE64_STANDARD.encode(wrapped),
    })
}

/// Extract non-secret platform biometric metadata from an envelope, if enrolled.
pub fn find_platform_biometric_slot(envelope: &VaultEnvelope) -> Option<PlatformBiometricSlotDescriptor> {
    envelope.slots.iter().find_map(|slot| match &slot.kdf {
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
    })
}

/// Seal a fresh vault with a caller-provided 256-bit DEK and one initial slot.
pub fn seal_new_vault_with_dek(
    dek: &[u8; KEY_LEN],
    plaintext: &[u8],
    secret: &[u8],
    kind: KeyMaterialKind,
    kek_cache: &KekCache,
) -> Result<VaultEnvelope> {
    let slot_id = primary_slot_id_for_kind(kind);
    let slot = build_key_slot(dek, slot_id, secret, kind, kek_cache)?;
    reseal_payload(vec![slot], dek, plaintext)
}

/// Seal a fresh vault with a newly generated 256-bit DEK and one initial slot,
/// returning both the envelope and the generated DEK.
pub fn seal_new_vault_returning_dek(
    plaintext: &[u8],
    secret: &[u8],
    kind: KeyMaterialKind,
    kek_cache: &KekCache,
) -> Result<(VaultEnvelope, SecretKeyBytes)> {
    let dek = random_bytes::<KEY_LEN>()?;
    let envelope = seal_new_vault_with_dek(&dek, plaintext, secret, kind, kek_cache)?;
    Ok((envelope, dek))
}

/// Seal a fresh vault with a newly generated 256-bit DEK and one initial slot.
pub fn seal_new_vault(
    plaintext: &[u8],
    secret: &[u8],
    kind: KeyMaterialKind,
    kek_cache: &KekCache,
) -> Result<VaultEnvelope> {
    seal_new_vault_returning_dek(plaintext, secret, kind, kek_cache).map(|(env, _)| env)
}

pub fn primary_slot_id_for_kind(kind: KeyMaterialKind) -> &'static str {
    match kind {
        KeyMaterialKind::HighEntropyKeyring => DEFAULT_KEYRING_SLOT_ID,
        KeyMaterialKind::UserPassphrase => DEFAULT_PASSPHRASE_SLOT_ID,
        KeyMaterialKind::PlatformBiometricSecret => PLATFORM_BIOMETRIC_SLOT_ID,
    }
}

/// Decrypt the vault payload directly using an already-known Master DEK
/// (for example, decoded from the user's Recovery Key).
pub fn open_vault_with_dek(envelope: &VaultEnvelope, dek: &[u8; KEY_LEN]) -> Result<Zeroizing<Vec<u8>>> {
    ensure!(
        envelope.version == VAULT_VERSION,
        "unsupported secrets vault version {} (expected {VAULT_VERSION})",
        envelope.version
    );
    ensure!(
        envelope.cipher == VAULT_CIPHER_AES_256_GCM,
        "unsupported secrets vault cipher `{}`",
        envelope.cipher
    );
    let payload_salt = decode_fixed_b64::<SALT_LEN>(&envelope.payload_salt, "payload_salt")?;
    let nonce = decode_fixed_b64::<NONCE_LEN>(&envelope.nonce, "nonce")?;
    let ciphertext = BASE64_STANDARD
        .decode(&envelope.ciphertext)
        .context("invalid base64 in vault field `ciphertext`")?;
    let payload_key = derive_hkdf_sha256(
        &dek[..],
        &payload_salt,
        format!("meridian-vault-v{VAULT_VERSION}|payload|{}", envelope.cipher).as_bytes(),
    )?;
    let aad = payload_aad(envelope.version, &envelope.cipher, &envelope.payload_salt);
    aead_open(&payload_key, &nonce, aad.as_bytes(), &ciphertext)
        .context("failed to decrypt secrets vault payload with provided Master DEK")
}

/// Re-encrypt `plaintext` under a fresh per-write subkey derived from `dek`,
/// preserving all existing [`KeySlot`] entries untouched.
pub fn reseal_payload(slots: Vec<KeySlot>, dek: &[u8; KEY_LEN], plaintext: &[u8]) -> Result<VaultEnvelope> {
    ensure!(!slots.is_empty(), "vault envelope must contain at least one key slot");
    let payload_salt = random_bytes::<SALT_LEN>()?;
    let payload_salt_b64 = BASE64_STANDARD.encode(&payload_salt[..]);
    let payload_key = derive_hkdf_sha256(
        dek,
        &payload_salt[..],
        format!("meridian-vault-v{VAULT_VERSION}|payload|{VAULT_CIPHER_AES_256_GCM}").as_bytes(),
    )?;
    let nonce = random_bytes::<NONCE_LEN>()?;
    let aad = payload_aad(VAULT_VERSION, VAULT_CIPHER_AES_256_GCM, &payload_salt_b64);
    let ciphertext = aead_seal(&payload_key, &nonce, aad.as_bytes(), plaintext)?;
    Ok(VaultEnvelope {
        version: VAULT_VERSION,
        cipher: VAULT_CIPHER_AES_256_GCM.to_owned(),
        slots,
        payload_salt: payload_salt_b64,
        nonce: BASE64_STANDARD.encode(&nonce[..]),
        ciphertext: BASE64_STANDARD.encode(ciphertext),
    })
}

/// Unwrap the DEK using any matching slot and decrypt the vault payload.
pub fn open_vault(
    envelope: &VaultEnvelope,
    secret: &[u8],
    kind: KeyMaterialKind,
    kek_cache: &KekCache,
) -> Result<OpenedVault> {
    ensure!(
        envelope.version == VAULT_VERSION,
        "unsupported secrets vault version {} (expected {VAULT_VERSION})",
        envelope.version
    );
    ensure!(
        envelope.cipher == VAULT_CIPHER_AES_256_GCM,
        "unsupported secrets vault cipher `{}`",
        envelope.cipher
    );
    ensure!(!envelope.slots.is_empty(), "secrets vault contains no key slots");

    let mut dek: Option<Zeroizing<[u8; KEY_LEN]>> = None;
    let mut attempted_matching_slot = false;
    for slot in &envelope.slots {
        if !slot.kdf.matches_material_kind(kind) {
            continue;
        }
        attempted_matching_slot = true;
        let Ok(kek) = derive_slot_kek(&slot.id, &slot.kdf, secret, kek_cache) else {
            continue;
        };
        let Ok(nonce) = decode_fixed_b64::<NONCE_LEN>(&slot.nonce, "slot.nonce") else {
            continue;
        };
        let Ok(wrapped) = BASE64_STANDARD.decode(&slot.wrapped_dek) else {
            continue;
        };
        let aad = slot_aad(&slot.id, &slot.kdf);
        if let Ok(unwrapped) = aead_open(&kek, &nonce, aad.as_bytes(), &wrapped)
            && unwrapped.len() == KEY_LEN
        {
            let mut key = Zeroizing::new([0_u8; KEY_LEN]);
            key.copy_from_slice(&unwrapped);
            dek = Some(key);
            break;
        }
    }

    let Some(dek) = dek else {
        if !attempted_matching_slot {
            bail!("secrets vault has no key slot compatible with the configured credential store");
        }
        bail!("failed to unlock secrets vault: the credential does not match any key slot");
    };

    let payload_salt = decode_fixed_b64::<SALT_LEN>(&envelope.payload_salt, "payload_salt")?;
    let nonce = decode_fixed_b64::<NONCE_LEN>(&envelope.nonce, "nonce")?;
    let ciphertext = BASE64_STANDARD
        .decode(&envelope.ciphertext)
        .context("invalid base64 in vault field `ciphertext`")?;
    let payload_key = derive_hkdf_sha256(
        &dek[..],
        &payload_salt,
        format!("meridian-vault-v{VAULT_VERSION}|payload|{}", envelope.cipher).as_bytes(),
    )?;
    let aad = payload_aad(envelope.version, &envelope.cipher, &envelope.payload_salt);
    let plaintext = aead_open(&payload_key, &nonce, aad.as_bytes(), &ciphertext)
        .context("failed to decrypt secrets vault payload: authentication failed")?;
    Ok(OpenedVault { dek, plaintext })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyring_hkdf_slot_round_trips_and_derives_domain_keys() {
        let cache = KekCache::new();
        let secret = b"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
        let env = seal_new_vault(
            b"{\"version\":1,\"secrets\":{}}",
            secret,
            KeyMaterialKind::HighEntropyKeyring,
            &cache,
        )
        .unwrap();
        assert_eq!(env.version, VAULT_VERSION);
        assert_eq!(env.slots.len(), 1);
        assert!(matches!(env.slots[0].kdf, KeySlotKdf::KeyringHkdfSha256 { .. }));

        let opened = open_vault(&env, secret, KeyMaterialKind::HighEntropyKeyring, &cache).unwrap();
        assert_eq!(&opened.plaintext[..], b"{\"version\":1,\"secrets\":{}}");

        let db_key = derive_domain_key(&opened.dek, "meridian-sqlcipher-db-key-v1").unwrap();
        let other_key = derive_domain_key(&opened.dek, "meridian-other-key-v1").unwrap();
        assert_ne!(&db_key[..], &opened.dek[..]);
        assert_ne!(&db_key[..], &other_key[..]);
        assert_eq!(
            &db_key[..],
            &derive_domain_key(&opened.dek, "meridian-sqlcipher-db-key-v1").unwrap()[..]
        );
    }

    #[test]
    fn passphrase_scrypt_slot_round_trips_and_rejects_wrong_passphrase() {
        let cache = KekCache::new();
        let passphrase = b"correct horse battery staple";
        let env = seal_new_vault(b"top-secret", passphrase, KeyMaterialKind::UserPassphrase, &cache).unwrap();
        assert!(matches!(env.slots[0].kdf, KeySlotKdf::PassphraseScrypt { .. }));

        let opened = open_vault(&env, passphrase, KeyMaterialKind::UserPassphrase, &cache).unwrap();
        assert_eq!(&opened.plaintext[..], b"top-secret");

        assert!(
            open_vault(
                &env,
                b"wrong horse battery staple",
                KeyMaterialKind::UserPassphrase,
                &cache
            )
            .is_err()
        );
    }

    #[test]
    fn reseal_preserves_other_slots_and_rotates_payload_salt_and_nonce() {
        let cache = KekCache::new();
        let key_a = b"key-a-high-entropy-material-32-bytes!!";
        let key_b = b"key-b-recovery-slot-material-32-bytes!";

        let mut env = seal_new_vault(b"v1", key_a, KeyMaterialKind::HighEntropyKeyring, &cache).unwrap();
        let opened = open_vault(&env, key_a, KeyMaterialKind::HighEntropyKeyring, &cache).unwrap();
        let slot_b = build_key_slot(
            &opened.dek,
            "recovery",
            key_b,
            KeyMaterialKind::HighEntropyKeyring,
            &cache,
        )
        .unwrap();
        env.slots.push(slot_b);

        // Rewrite payload using ONLY key_a; slot_b must still unlock the rewritten payload.
        let opened_a = open_vault(&env, key_a, KeyMaterialKind::HighEntropyKeyring, &cache).unwrap();
        let env2 = reseal_payload(env.slots.clone(), &opened_a.dek, b"v2-updated").unwrap();
        assert_ne!(env2.payload_salt, env.payload_salt);
        assert_ne!(env2.nonce, env.nonce);
        assert_eq!(env2.slots.len(), 2);

        let opened_b = open_vault(&env2, key_b, KeyMaterialKind::HighEntropyKeyring, &cache).unwrap();
        assert_eq!(&opened_b.plaintext[..], b"v2-updated");
    }

    #[test]
    fn tampering_with_slot_id_aad_or_ciphertext_fails_authentication() {
        let cache = KekCache::new();
        let secret = b"high-entropy-test-secret-0123456789";
        let env = seal_new_vault(b"payload", secret, KeyMaterialKind::HighEntropyKeyring, &cache).unwrap();

        let mut bad_slot_id = env.clone();
        bad_slot_id.slots[0].id = "tampered".into();
        assert!(open_vault(&bad_slot_id, secret, KeyMaterialKind::HighEntropyKeyring, &cache).is_err());

        // For scrypt slots, slot.id is not in scrypt's KDF input, so AAD alone
        // enforces slot-id integrity.
        let scrypt_env = seal_new_vault(b"payload", secret, KeyMaterialKind::UserPassphrase, &cache).unwrap();
        let mut bad_scrypt_slot_id = scrypt_env.clone();
        bad_scrypt_slot_id.slots[0].id = "tampered".into();
        assert!(open_vault(&bad_scrypt_slot_id, secret, KeyMaterialKind::UserPassphrase, &cache).is_err());

        let mut bad_version = env.clone();
        bad_version.version = 3;
        assert!(open_vault(&bad_version, secret, KeyMaterialKind::HighEntropyKeyring, &cache).is_err());

        let mut bad_cipher = env.clone();
        bad_cipher.cipher = "chacha20-poly1305".into();
        assert!(open_vault(&bad_cipher, secret, KeyMaterialKind::HighEntropyKeyring, &cache).is_err());

        let mut bad_ct = env.clone();
        let mut raw_ct = BASE64_STANDARD.decode(&bad_ct.ciphertext).unwrap();
        raw_ct[0] ^= 0x01;
        bad_ct.ciphertext = BASE64_STANDARD.encode(raw_ct);
        assert!(open_vault(&bad_ct, secret, KeyMaterialKind::HighEntropyKeyring, &cache).is_err());

        let mut bad_salt = env.clone();
        let mut raw_salt = BASE64_STANDARD.decode(&bad_salt.payload_salt).unwrap();
        raw_salt[0] ^= 0x80;
        bad_salt.payload_salt = BASE64_STANDARD.encode(raw_salt);
        assert!(open_vault(&bad_salt, secret, KeyMaterialKind::HighEntropyKeyring, &cache).is_err());
    }

    #[test]
    fn unknown_json_fields_are_rejected_strictly() {
        let cache = KekCache::new();
        let env = seal_new_vault(b"ok", b"secret", KeyMaterialKind::HighEntropyKeyring, &cache).unwrap();
        let mut val = serde_json::to_value(&env).unwrap();
        val["unexpected"] = serde_json::json!(true);
        assert!(serde_json::from_value::<VaultEnvelope>(val).is_err());
    }
}
