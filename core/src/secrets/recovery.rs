//! Self-contained Recovery Key encoding and SQLCipher key derivation (#57).
//!
//! A Meridian Recovery Key deterministically encodes the 256-bit Master DEK
//! together with a 24-bit domain-separated SHA-256 checksum (35 bytes = 280
//! bits = exactly 56 Crockford Base32 characters, grouped as `MRK1-XXXX-...`).
//!
//! Because the Recovery Key carries the Master DEK directly:
//! - Even if the Meridian app is broken, the OS keystore/TPM is wiped, and
//!   `local.vault` itself is deleted, holding `meridian.db` + the Recovery Key
//!   is sufficient to derive the exact SQLCipher 4 raw key and recover 100% of
//!   the database using standard SQLCipher tooling or `meridian-recover`.
//! - If `local.vault` is intact, the same Master DEK also decrypts stored API
//!   keys and allows re-binding a new OS keyring / TPM slot without rekeying.

use anyhow::{Result, bail, ensure};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use super::envelope::{SecretKeyBytes, derive_domain_key};

pub const RECOVERY_KEY_PREFIX: &str = "MRK1";
pub const SQLCIPHER_DB_KEY_DOMAIN: &str = "meridian-sqlcipher-db-key-v1";

const DEK_LEN: usize = 32;
const CHECKSUM_LEN: usize = 3;
const PAYLOAD_LEN: usize = DEK_LEN + CHECKSUM_LEN; // 35 bytes = 280 bits
const ENCODED_CHARS: usize = 56; // 280 / 5 = 56 exact Crockford Base32 chars
const GROUP_LEN: usize = 4;

const RECOVERY_CHECKSUM_DOMAIN: &[u8] = b"meridian-recovery-key-v1";
const DEK_FINGERPRINT_DOMAIN: &[u8] = b"meridian-dek-fingerprint-v1";
const CROCKFORD_ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// Encode a 256-bit Master DEK as a human-transcribable, checksummed Recovery Key:
/// `MRK1-XXXX-XXXX-...` (14 four-character Crockford Base32 groups).
pub fn encode_recovery_key(dek: &[u8; DEK_LEN]) -> Zeroizing<String> {
    let checksum = recovery_checksum(dek);
    let mut payload = Zeroizing::new([0_u8; PAYLOAD_LEN]);
    payload[..DEK_LEN].copy_from_slice(dek);
    payload[DEK_LEN..].copy_from_slice(&checksum);

    let mut raw_chars = Zeroizing::new(Vec::with_capacity(ENCODED_CHARS));
    // Process 5 bytes (40 bits) -> 8 Base32 chars at a time; 35 bytes = 7 exact blocks.
    for chunk in payload.as_chunks::<5>().0 {
        let mut acc: u64 = 0;
        for &byte in chunk {
            acc = (acc << 8) | u64::from(byte);
        }
        for shift in (0..8).rev() {
            let idx = ((acc >> (shift * 5)) & 0x1f) as usize;
            raw_chars.push(CROCKFORD_ALPHABET[idx]);
        }
    }

    let mut formatted = Zeroizing::new(String::with_capacity(
        RECOVERY_KEY_PREFIX.len() + ENCODED_CHARS + (ENCODED_CHARS / GROUP_LEN),
    ));
    formatted.push_str(RECOVERY_KEY_PREFIX);
    for group in raw_chars.as_chunks::<GROUP_LEN>().0 {
        formatted.push('-');
        for &ch in group {
            formatted.push(ch as char);
        }
    }
    formatted
}

/// Parse and verify a Meridian Recovery Key back into its 256-bit Master DEK.
///
/// Accepts case-insensitive input, ignores ASCII whitespace and hyphens, and
/// applies standard Crockford Base32 confusable mappings (`O -> 0`, `I/L -> 1`).
/// Any unknown prefix, length mismatch, invalid symbol, or checksum mismatch is
/// rejected with an explicit error.
pub fn decode_recovery_key(input: &str) -> Result<SecretKeyBytes> {
    let mut cleaned = Zeroizing::new(String::with_capacity(input.len()));
    for ch in input.chars() {
        if ch.is_ascii_whitespace() || ch == '-' {
            continue;
        }
        ensure!(
            ch.is_ascii_alphanumeric(),
            "recovery key contains invalid character `{ch}`"
        );
        cleaned.push(ch.to_ascii_uppercase());
    }

    let Some(body) = cleaned.strip_prefix(RECOVERY_KEY_PREFIX) else {
        bail!("recovery key must start with `{RECOVERY_KEY_PREFIX}-`");
    };
    ensure!(
        body.len() == ENCODED_CHARS,
        "recovery key has {} characters after `{RECOVERY_KEY_PREFIX}` (expected {ENCODED_CHARS})",
        body.len()
    );

    let mut symbols = Zeroizing::new([0_u8; ENCODED_CHARS]);
    for (i, ch) in body.bytes().enumerate() {
        symbols[i] = decode_crockford_symbol(ch).ok_or_else(|| {
            anyhow::anyhow!(
                "recovery key contains invalid Crockford Base32 character `{}`",
                ch as char
            )
        })?;
    }

    let mut payload = Zeroizing::new([0_u8; PAYLOAD_LEN]);
    for (block_idx, chunk) in symbols.as_chunks::<8>().0.iter().enumerate() {
        let mut acc: u64 = 0;
        for &sym in chunk {
            acc = (acc << 5) | u64::from(sym);
        }
        let dst = &mut payload[block_idx * 5..(block_idx + 1) * 5];
        dst[0] = ((acc >> 32) & 0xff) as u8;
        dst[1] = ((acc >> 24) & 0xff) as u8;
        dst[2] = ((acc >> 16) & 0xff) as u8;
        dst[3] = ((acc >> 8) & 0xff) as u8;
        dst[4] = (acc & 0xff) as u8;
    }

    let mut dek = Zeroizing::new([0_u8; DEK_LEN]);
    dek.copy_from_slice(&payload[..DEK_LEN]);
    let expected = recovery_checksum(&dek);
    let actual = &payload[DEK_LEN..];
    let diff = expected
        .iter()
        .zip(actual.iter())
        .fold(0_u8, |acc, (a, b)| acc | (a ^ b));
    ensure!(
        diff == 0,
        "recovery key checksum mismatch — please check for a transcription typo"
    );

    Ok(dek)
}

/// Non-secret, stable fingerprint identifying a Master DEK (safe for UI/logs).
pub fn dek_fingerprint(dek: &[u8; DEK_LEN]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(DEK_FINGERPRINT_DOMAIN);
    hasher.update(dek);
    let digest = hasher.finalize();
    format!(
        "{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}",
        digest[0], digest[1], digest[2], digest[3], digest[4], digest[5], digest[6], digest[7]
    )
}

/// Derive the 256-bit SQLCipher raw database encryption key from the Master DEK
/// using domain-separated HKDF-SHA256 (`meridian-sqlcipher-db-key-v1`).
pub fn derive_sqlcipher_db_key(dek: &[u8; DEK_LEN]) -> Result<SecretKeyBytes> {
    derive_domain_key(dek, SQLCIPHER_DB_KEY_DOMAIN)
}

/// Format a 256-bit derived SQLCipher key as 64 lowercase hex characters.
pub fn format_sqlcipher_raw_key_hex(db_key: &[u8; DEK_LEN]) -> Zeroizing<String> {
    let mut hex = Zeroizing::new(String::with_capacity(DEK_LEN * 2));
    for byte in db_key {
        use std::fmt::Write;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// Format a 256-bit derived SQLCipher key as a SQLCipher raw-key pragma literal:
/// `"x'<64-lowercase-hex>'"`.
///
/// Double quotes are required: `sqlx`'s `SqliteConnectOptions::pragma("key", val)`
/// emits `PRAGMA key = {val};` verbatim, and SQLCipher rejects bare `x'...'`.
pub fn format_sqlcipher_pragma_key(db_key: &[u8; DEK_LEN]) -> Zeroizing<String> {
    let hex = format_sqlcipher_raw_key_hex(db_key);
    Zeroizing::new(format!("\"x'{}'\"", hex.as_str()))
}

fn recovery_checksum(dek: &[u8; DEK_LEN]) -> [u8; CHECKSUM_LEN] {
    let mut hasher = Sha256::new();
    hasher.update(RECOVERY_CHECKSUM_DOMAIN);
    hasher.update(dek);
    let digest = hasher.finalize();
    [digest[0], digest[1], digest[2]]
}

fn decode_crockford_symbol(byte: u8) -> Option<u8> {
    match byte {
        b'0' | b'O' => Some(0),
        b'1' | b'I' | b'L' => Some(1),
        b'2' => Some(2),
        b'3' => Some(3),
        b'4' => Some(4),
        b'5' => Some(5),
        b'6' => Some(6),
        b'7' => Some(7),
        b'8' => Some(8),
        b'9' => Some(9),
        b'A' => Some(10),
        b'B' => Some(11),
        b'C' => Some(12),
        b'D' => Some(13),
        b'E' => Some(14),
        b'F' => Some(15),
        b'G' => Some(16),
        b'H' => Some(17),
        b'J' => Some(18),
        b'K' => Some(19),
        b'M' => Some(20),
        b'N' => Some(21),
        b'P' => Some(22),
        b'Q' => Some(23),
        b'R' => Some(24),
        b'S' => Some(25),
        b'T' => Some(26),
        b'V' => Some(27),
        b'W' => Some(28),
        b'X' => Some(29),
        b'Y' => Some(30),
        b'Z' => Some(31),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_key_round_trips_and_formats_in_4_char_groups() {
        let dek = [0x42_u8; 32];
        let encoded = encode_recovery_key(&dek);
        let parts: Vec<&str> = encoded.split('-').collect();
        assert_eq!(parts[0], "MRK1");
        assert_eq!(parts.len(), 15, "prefix + 14 four-char groups: {}", encoded.as_str());
        assert!(parts[1..].iter().all(|g| g.len() == 4));

        let decoded = decode_recovery_key(&encoded).unwrap();
        assert_eq!(&decoded[..], &dek[..]);
    }

    #[test]
    fn recovery_key_decoder_accepts_lowercase_spaces_and_crockford_aliases() {
        let dek: [u8; 32] = std::array::from_fn(|i| (i as u8).wrapping_mul(17).wrapping_add(3));
        let encoded = encode_recovery_key(&dek);
        let body = encoded.strip_prefix("MRK1-").unwrap();
        let messy_body = body
            .to_lowercase()
            .replace('-', " ")
            .replace('0', "o")
            .replace('1', "l");
        let messy = format!("mrk1 {messy_body}");
        let decoded = decode_recovery_key(&messy).unwrap();
        assert_eq!(&decoded[..], &dek[..]);
    }

    #[test]
    fn recovery_key_rejects_single_char_typo_bad_prefix_and_invalid_chars() {
        let dek = [0xAB_u8; 32];
        let encoded = encode_recovery_key(&dek);

        let mut chars: Vec<char> = encoded.chars().collect();
        let last = chars.len() - 1;
        chars[last] = if chars[last] == '0' { '2' } else { '0' };
        let typo: String = chars.into_iter().collect();
        assert!(decode_recovery_key(&typo).unwrap_err().to_string().contains("checksum"));

        let bad_prefix = encoded.replacen("MRK1", "MRK2", 1);
        assert!(decode_recovery_key(&bad_prefix).is_err());

        let with_u = format!("{}U", &encoded[..encoded.len() - 1]);
        assert!(decode_recovery_key(&with_u).is_err());

        assert!(decode_recovery_key("MRK1-SHORT").is_err());
    }

    #[test]
    fn sqlcipher_key_derivation_and_pragma_format_are_deterministic() {
        let dek = [0x11_u8; 32];
        let k1 = derive_sqlcipher_db_key(&dek).unwrap();
        let k2 = derive_sqlcipher_db_key(&dek).unwrap();
        assert_eq!(&k1[..], &k2[..]);
        assert_ne!(&k1[..], &dek[..]);

        let pragma = format_sqlcipher_pragma_key(&k1);
        assert!(pragma.starts_with("\"x'"));
        assert!(pragma.ends_with("'\""));
        // "x'" (3) + 64 hex + "'\"" (2) = 69 chars
        assert_eq!(pragma.len(), 69);

        let fp = dek_fingerprint(&dek);
        assert_eq!(fp.len(), 19); // XXXX-XXXX-XXXX-XXXX
        assert_eq!(fp, dek_fingerprint(&dek));
    }
}
