//! SQLCipher 4 database encryption, safe non-in-place migration, crash
//! recovery, verification, rekeying, and explicit plaintext export (#57).
//!
//! Uses raw 256-bit keys (`PRAGMA key = "x'<64-hex>'"`) derived from the
//! `local.vault` Master DEK via HKDF-SHA256 (`meridian-sqlcipher-db-key-v1`).
//! Because key stretching already happens in Rust when unwrapping the vault
//! slot, every pooled SQLite connection avoids repeating 256,000 PBKDF2
//! iterations on connect.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode};
use sqlx::{AssertSqlSafe, ConnectOptions, Connection, Row};
use zeroize::Zeroizing;

use crate::secrets::SecretKeyBytes;
use crate::secrets::recovery::{
    decode_recovery_key, derive_sqlcipher_db_key, format_sqlcipher_pragma_key, format_sqlcipher_raw_key_hex,
};

pub const SQLITE_PLAINTEXT_HEADER: &[u8; 16] = b"SQLite format 3\0";

/// Minimum safety margin of free disk space required before migrating a
/// plaintext database (2.2x source size, at least 4 MiB).
const MIN_FREE_SPACE_FLOOR_BYTES: u64 = 4 * 1024 * 1024;

/// A derived 256-bit SQLCipher raw database key, zeroized on drop and never
/// formatted in `Debug` output.
#[derive(Clone)]
pub struct DbKey(SecretKeyBytes);

impl fmt::Debug for DbKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DbKey([REDACTED])")
    }
}

impl DbKey {
    /// Derive the SQLCipher database key from a 256-bit Master DEK.
    pub fn from_master_dek(dek: &[u8; 32]) -> Result<Self, String> {
        derive_sqlcipher_db_key(dek)
            .map(Self)
            .map_err(|e| format!("failed to derive SQLCipher database key: {e}"))
    }

    /// Decode a Recovery Key (`MRK1-...`) and derive the SQLCipher database key.
    pub fn from_recovery_key(recovery_key: &str) -> Result<Self, String> {
        let dek = decode_recovery_key(recovery_key).map_err(|e| e.to_string())?;
        Self::from_master_dek(&dek)
    }

    /// Lowercase 64-char hex representation of the raw 256-bit key.
    pub fn raw_hex(&self) -> Zeroizing<String> {
        format_sqlcipher_raw_key_hex(&self.0)
    }

    /// SQLCipher pragma literal `"x'<64-hex>'"` ready for `PRAGMA key`,
    /// `PRAGMA rekey`, or `ATTACH DATABASE ... KEY`.
    pub fn pragma_key_value(&self) -> Zeroizing<String> {
        format_sqlcipher_pragma_key(&self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DbFileState {
    Missing,
    Plaintext,
    Encrypted,
}

/// Inspect the 16-byte SQLite file header on disk to classify whether `path`
/// is missing/empty, a plaintext SQLite 3 database, or an encrypted SQLCipher
/// database.
pub fn inspect_db_file(path: &Path) -> std::io::Result<DbFileState> {
    let meta = match fs::metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(DbFileState::Missing),
        Err(err) => return Err(err),
    };
    if meta.len() == 0 {
        return Ok(DbFileState::Missing);
    }
    let mut file = fs::File::open(path)?;
    let mut header = [0_u8; 16];
    let read = file.read(&mut header)?;
    if read == 16 && &header == SQLITE_PLAINTEXT_HEADER {
        Ok(DbFileState::Plaintext)
    } else {
        Ok(DbFileState::Encrypted)
    }
}

pub fn migration_tmp_path(db_path: &Path) -> PathBuf {
    append_suffix(db_path, ".enc.tmp")
}

pub fn migration_backup_path(db_path: &Path) -> PathBuf {
    append_suffix(db_path, ".pre-encrypt.bak")
}

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn remove_wal_sidecars(path: &Path) {
    let _ = fs::remove_file(append_suffix(path, "-wal"));
    let _ = fs::remove_file(append_suffix(path, "-shm"));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MigrationRecoveryAction {
    None,
    /// Interrupted swap left `.pre-encrypt.bak` without a live `meridian.db`;
    /// restored the original plaintext database automatically.
    RestoredBackup,
    /// Interrupted export left `.enc.tmp` while the original database stayed
    /// intact; cleaned up the partial temp file.
    CleanedTemp,
    /// Swap completed (`meridian.db` is encrypted), but crash occurred before
    /// deleting `.pre-encrypt.bak`. Caller should verify live DB then remove bak.
    KeptEncryptedWithStaleBackup,
}

/// Recover cleanly from any crash that occurred mid-migration.
///
/// Safe to call unconditionally before opening `db_path`.
pub fn recover_interrupted_migration(db_path: &Path) -> Result<MigrationRecoveryAction, String> {
    let tmp = migration_tmp_path(db_path);
    let bak = migration_backup_path(db_path);
    let state = inspect_db_file(db_path).map_err(|e| format!("failed to inspect {}: {e}", db_path.display()))?;

    if bak.exists() {
        match state {
            DbFileState::Missing => {
                // Crash landed between `rename(db -> bak)` and `rename(tmp -> db)`.
                let _ = fs::remove_file(&tmp);
                remove_wal_sidecars(&tmp);
                remove_wal_sidecars(db_path);
                fs::rename(&bak, db_path).map_err(|e| {
                    format!(
                        "failed to restore plaintext backup {} to {}: {e}",
                        bak.display(),
                        db_path.display()
                    )
                })?;
                tracing::warn!(
                    db_path = %db_path.display(),
                    "restored plaintext database backup after an interrupted encryption swap"
                );
                return Ok(MigrationRecoveryAction::RestoredBackup);
            }
            DbFileState::Encrypted => {
                // Swap succeeded, crash happened before deleting `.bak`.
                if tmp.exists() {
                    let _ = fs::remove_file(&tmp);
                    remove_wal_sidecars(&tmp);
                }
                return Ok(MigrationRecoveryAction::KeptEncryptedWithStaleBackup);
            }
            DbFileState::Plaintext => {
                // Original DB is still plaintext; clean stale artifacts.
                if tmp.exists() {
                    let _ = fs::remove_file(&tmp);
                    remove_wal_sidecars(&tmp);
                }
                let _ = fs::remove_file(&bak);
                return Ok(MigrationRecoveryAction::CleanedTemp);
            }
        }
    }

    if tmp.exists() {
        let _ = fs::remove_file(&tmp);
        remove_wal_sidecars(&tmp);
        tracing::warn!(
            tmp_path = %tmp.display(),
            "removed incomplete temporary encrypted database from an interrupted migration"
        );
        return Ok(MigrationRecoveryAction::CleanedTemp);
    }

    Ok(MigrationRecoveryAction::None)
}

/// After verifying that an encrypted `db_path` opens cleanly with `key`,
/// remove any leftover `.pre-encrypt.bak` left behind by a post-swap crash.
pub async fn cleanup_stale_backup_if_verified(db_path: &Path, key: &DbKey) -> Result<bool, String> {
    let bak = migration_backup_path(db_path);
    if !bak.exists() {
        return Ok(false);
    }
    verify_encrypted_db(db_path, key).await?;
    fs::remove_file(&bak).map_err(|e| format!("failed to remove stale backup {}: {e}", bak.display()))?;
    Ok(true)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncryptionMigrationReport {
    pub tables_verified: usize,
    pub total_rows_verified: u64,
    pub source_bytes: u64,
    pub encrypted_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EncryptionMigrationOutcome {
    AlreadyEncrypted,
    Migrated(EncryptionMigrationReport),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbExportReport {
    pub tables_verified: usize,
    pub total_rows_verified: u64,
    pub exported_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbVerifyReport {
    pub cipher_version: String,
    pub integrity_ok: bool,
    pub table_count: usize,
}

/// Safely migrate an existing plaintext SQLite database at `db_path` to an
/// encrypted SQLCipher 4 database without ever mutating the original file in
/// place.
///
/// Caller must ensure no open connection pool currently holds `db_path`.
pub async fn migrate_plaintext_to_encrypted(db_path: &Path, key: &DbKey) -> Result<EncryptionMigrationOutcome, String> {
    recover_interrupted_migration(db_path)?;

    match inspect_db_file(db_path).map_err(|e| format!("failed to inspect {}: {e}", db_path.display()))? {
        DbFileState::Encrypted => return Ok(EncryptionMigrationOutcome::AlreadyEncrypted),
        DbFileState::Missing => {
            return Err(format!(
                "cannot migrate {}: database file does not exist or is empty",
                db_path.display()
            ));
        }
        DbFileState::Plaintext => {}
    }

    // 1. Checkpoint WAL and capture exact schema/table row counts + user_version.
    let (user_version, expected_counts) = {
        let mut conn = SqliteConnectOptions::new()
            .filename(db_path)
            .create_if_missing(false)
            .disable_statement_logging()
            .connect()
            .await
            .map_err(|e| format!("failed to open plaintext database for pre-migration check: {e}"))?;
        sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
            .execute(&mut conn)
            .await
            .map_err(|e| format!("failed to checkpoint WAL before encryption: {e}"))?;
        let user_version: i64 = sqlx::query_scalar("PRAGMA user_version")
            .fetch_one(&mut conn)
            .await
            .map_err(|e| format!("failed to read PRAGMA user_version: {e}"))?;
        let counts = collect_table_row_counts(&mut conn).await?;
        conn.close()
            .await
            .map_err(|e| format!("failed to close plaintext database after pre-migration check: {e}"))?;
        (user_version, counts)
    };

    // 2. Check available disk space (>= 2.2x source size, min 4 MiB).
    let source_bytes = fs::metadata(db_path)
        .map_err(|e| format!("failed to stat {}: {e}", db_path.display()))?
        .len();
    let required_bytes = source_bytes
        .saturating_mul(22)
        .div_ceil(10)
        .max(MIN_FREE_SPACE_FLOOR_BYTES);
    ensure_sufficient_disk_space(db_path, required_bytes)?;

    // 3. Export plaintext -> temporary encrypted database via `sqlcipher_export`.
    let tmp_path = migration_tmp_path(db_path);
    let _ = fs::remove_file(&tmp_path);
    remove_wal_sidecars(&tmp_path);

    let export_result: Result<(), String> = async {
        let mut src = SqliteConnectOptions::new()
            .filename(db_path)
            .create_if_missing(true)
            .disable_statement_logging()
            .connect()
            .await
            .map_err(|e| format!("failed to open plaintext database for sqlcipher_export: {e}"))?;

        let escaped_tmp = escape_sql_single_quoted(&tmp_path.to_string_lossy());
        let key_literal = key.pragma_key_value();
        let attach_sql = Zeroizing::new(format!(
            "ATTACH DATABASE '{escaped_tmp}' AS encrypted KEY {}",
            key_literal.as_str()
        ));
        sqlx::raw_sql(AssertSqlSafe(attach_sql.as_str().to_owned()))
            .execute(&mut src)
            .await
            .map_err(|e| format!("failed to attach temporary encrypted database: {e}"))?;

        sqlx::query("SELECT sqlcipher_export('encrypted')")
            .fetch_one(&mut src)
            .await
            .map_err(|e| format!("sqlcipher_export('encrypted') failed: {e}"))?;

        if user_version != 0 {
            let ver_sql = format!("PRAGMA encrypted.user_version = {user_version}");
            sqlx::raw_sql(AssertSqlSafe(ver_sql))
                .execute(&mut src)
                .await
                .map_err(|e| format!("failed to copy user_version to encrypted database: {e}"))?;
        }

        sqlx::query("DETACH DATABASE encrypted")
            .execute(&mut src)
            .await
            .map_err(|e| format!("failed to detach temporary encrypted database: {e}"))?;
        src.close()
            .await
            .map_err(|e| format!("failed to close source database after sqlcipher_export: {e}"))?;
        Ok(())
    }
    .await;

    if let Err(err) = export_result {
        let _ = fs::remove_file(&tmp_path);
        remove_wal_sidecars(&tmp_path);
        return Err(err);
    }

    // 4. Verify the encrypted temporary database thoroughly before swapping.
    let verify_result: Result<u64, String> = async {
        if inspect_db_file(&tmp_path).map_err(|e| format!("failed to inspect temp encrypted DB: {e}"))?
            != DbFileState::Encrypted
        {
            return Err("temporary encrypted database still has a plaintext SQLite header".into());
        }
        let mut dst = SqliteConnectOptions::new()
            .filename(&tmp_path)
            .create_if_missing(false)
            .pragma("key", key.pragma_key_value().as_str().to_owned())
            .disable_statement_logging()
            .connect()
            .await
            .map_err(|e| format!("failed to open temporary encrypted DB for verification: {e}"))?;

        let integrity: String = sqlx::query_scalar("PRAGMA integrity_check")
            .fetch_one(&mut dst)
            .await
            .map_err(|e| format!("integrity_check failed on temporary encrypted DB: {e}"))?;
        if integrity != "ok" {
            return Err(format!("temporary encrypted DB failed integrity_check: {integrity}"));
        }

        let actual_counts = collect_table_row_counts(&mut dst).await?;
        if actual_counts != expected_counts {
            return Err(format!(
                "row count mismatch after encryption (expected {} tables, found {})",
                expected_counts.len(),
                actual_counts.len()
            ));
        }

        sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
            .execute(&mut dst)
            .await
            .map_err(|e| format!("failed to checkpoint temp encrypted DB: {e}"))?;
        dst.close()
            .await
            .map_err(|e| format!("failed to close temp encrypted DB after verification: {e}"))?;

        Ok(actual_counts.values().copied().sum())
    }
    .await;

    let total_rows_verified = match verify_result {
        Ok(total) => total,
        Err(err) => {
            let _ = fs::remove_file(&tmp_path);
            remove_wal_sidecars(&tmp_path);
            return Err(err);
        }
    };

    // 5. Atomic swap with rollback protection.
    let bak_path = migration_backup_path(db_path);
    let _ = fs::remove_file(&bak_path);
    remove_wal_sidecars(db_path);
    remove_wal_sidecars(&tmp_path);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600));
    }

    fs::rename(db_path, &bak_path).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        format!("failed to move plaintext DB to backup {}: {e}", bak_path.display())
    })?;

    if let Err(swap_err) = fs::rename(&tmp_path, db_path) {
        let rollback = fs::rename(&bak_path, db_path);
        let _ = fs::remove_file(&tmp_path);
        return Err(match rollback {
            Ok(()) => {
                format!("failed to promote encrypted DB into place ({swap_err}); rolled back to original plaintext DB")
            }
            Err(rb_err) => format!(
                "failed to promote encrypted DB ({swap_err}) AND failed to roll back backup {} ({rb_err})",
                bak_path.display()
            ),
        });
    }

    // 6. Verify live path opens cleanly with key, then delete `.pre-encrypt.bak`.
    if let Err(live_err) = verify_encrypted_db(db_path, key).await {
        // Attempt rollback so the user is never left with an unreadable DB.
        let _ = fs::remove_file(db_path);
        let _ = fs::rename(&bak_path, db_path);
        return Err(format!(
            "post-swap verification failed ({live_err}); rolled back to original plaintext DB"
        ));
    }

    let encrypted_bytes = fs::metadata(db_path).map(|m| m.len()).unwrap_or(0);
    if let Err(err) = fs::remove_file(&bak_path) {
        tracing::warn!(
            backup_path = %bak_path.display(),
            error = %err,
            "encrypted DB is active and verified, but could not remove plaintext backup"
        );
    }

    Ok(EncryptionMigrationOutcome::Migrated(EncryptionMigrationReport {
        tables_verified: expected_counts.len(),
        total_rows_verified,
        source_bytes,
        encrypted_bytes,
    }))
}

/// Explicitly export an encrypted database at `db_path` to a standalone
/// plaintext SQLite database at `out_path`.
///
/// Refuses to overwrite an existing `out_path` or export onto `db_path` itself;
/// writes to a sibling temporary file, verifies integrity and row counts, and
/// renames into place atomically.
pub async fn export_encrypted_to_plaintext(
    db_path: &Path,
    key: &DbKey,
    out_path: &Path,
) -> Result<DbExportReport, String> {
    if out_path == db_path {
        return Err("export destination must not be the live database file".into());
    }
    if out_path.exists() {
        return Err(format!(
            "export destination {} already exists; choose a new file path",
            out_path.display()
        ));
    }
    if let Some(parent) = out_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create export directory {}: {e}", parent.display()))?;
    }

    let tmp_out = append_suffix(out_path, ".export.tmp");
    let _ = fs::remove_file(&tmp_out);
    remove_wal_sidecars(&tmp_out);

    let export_result: Result<(i64, BTreeMap<String, u64>), String> = async {
        let mut src = SqliteConnectOptions::new()
            .filename(db_path)
            .create_if_missing(true)
            .pragma("key", key.pragma_key_value().as_str().to_owned())
            .disable_statement_logging()
            .connect()
            .await
            .map_err(|e| format!("failed to open encrypted database for export: {e}"))?;

        let user_version: i64 = sqlx::query_scalar("PRAGMA user_version")
            .fetch_one(&mut src)
            .await
            .map_err(|e| format!("failed to verify key / read PRAGMA user_version: {e}"))?;
        let counts = collect_table_row_counts(&mut src).await?;

        let escaped_out = escape_sql_single_quoted(&tmp_out.to_string_lossy());
        let attach_sql = format!("ATTACH DATABASE '{escaped_out}' AS plaintext KEY ''");
        sqlx::raw_sql(AssertSqlSafe(attach_sql))
            .execute(&mut src)
            .await
            .map_err(|e| format!("failed to attach export destination: {e}"))?;

        sqlx::query("SELECT sqlcipher_export('plaintext')")
            .fetch_one(&mut src)
            .await
            .map_err(|e| format!("sqlcipher_export('plaintext') failed: {e}"))?;

        if user_version != 0 {
            let ver_sql = format!("PRAGMA plaintext.user_version = {user_version}");
            sqlx::raw_sql(AssertSqlSafe(ver_sql))
                .execute(&mut src)
                .await
                .map_err(|e| format!("failed to copy user_version to exported database: {e}"))?;
        }

        sqlx::query("DETACH DATABASE plaintext")
            .execute(&mut src)
            .await
            .map_err(|e| format!("failed to detach exported database: {e}"))?;
        src.close()
            .await
            .map_err(|e| format!("failed to close encrypted database after export: {e}"))?;
        Ok((user_version, counts))
    }
    .await;

    let (_user_version, expected_counts) = match export_result {
        Ok(v) => v,
        Err(err) => {
            let _ = fs::remove_file(&tmp_out);
            remove_wal_sidecars(&tmp_out);
            return Err(err);
        }
    };

    let verify_result: Result<u64, String> = async {
        if inspect_db_file(&tmp_out).map_err(|e| format!("failed to inspect exported DB: {e}"))?
            != DbFileState::Plaintext
        {
            return Err("exported database does not have a valid plaintext SQLite header".into());
        }
        let mut dst = SqliteConnectOptions::new()
            .filename(&tmp_out)
            .create_if_missing(false)
            .disable_statement_logging()
            .connect()
            .await
            .map_err(|e| format!("failed to open exported DB for verification: {e}"))?;
        let integrity: String = sqlx::query_scalar("PRAGMA integrity_check")
            .fetch_one(&mut dst)
            .await
            .map_err(|e| format!("integrity_check failed on exported DB: {e}"))?;
        if integrity != "ok" {
            return Err(format!("exported DB failed integrity_check: {integrity}"));
        }
        let actual_counts = collect_table_row_counts(&mut dst).await?;
        if actual_counts != expected_counts {
            return Err("row count mismatch on exported plaintext database".into());
        }
        dst.close()
            .await
            .map_err(|e| format!("failed to close exported DB after verification: {e}"))?;
        Ok(actual_counts.values().copied().sum())
    }
    .await;

    let total_rows_verified = match verify_result {
        Ok(total) => total,
        Err(err) => {
            let _ = fs::remove_file(&tmp_out);
            remove_wal_sidecars(&tmp_out);
            return Err(err);
        }
    };

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp_out, fs::Permissions::from_mode(0o600));
    }

    fs::rename(&tmp_out, out_path).map_err(|e| {
        let _ = fs::remove_file(&tmp_out);
        format!("failed to finalize exported database at {}: {e}", out_path.display())
    })?;
    let exported_bytes = fs::metadata(out_path).map(|m| m.len()).unwrap_or(0);

    Ok(DbExportReport {
        tables_verified: expected_counts.len(),
        total_rows_verified,
        exported_bytes,
    })
}

/// Open `db_path` with `key` and run `PRAGMA cipher_version` + `PRAGMA integrity_check`.
pub async fn verify_encrypted_db(db_path: &Path, key: &DbKey) -> Result<DbVerifyReport, String> {
    let mut conn = SqliteConnectOptions::new()
        .filename(db_path)
        .create_if_missing(false)
        .pragma("key", key.pragma_key_value().as_str().to_owned())
        .disable_statement_logging()
        .connect()
        .await
        .map_err(|e| format!("failed to open encrypted database: {e}"))?;

    let cipher_version: String = sqlx::query_scalar("PRAGMA cipher_version")
        .fetch_one(&mut conn)
        .await
        .map_err(|e| format!("failed to query PRAGMA cipher_version: {e}"))?;
    let integrity: String = sqlx::query_scalar("PRAGMA integrity_check")
        .fetch_one(&mut conn)
        .await
        .map_err(|e| format!("failed to decrypt or verify database (wrong key or corrupt file): {e}"))?;
    let table_count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'")
            .fetch_one(&mut conn)
            .await
            .map_err(|e| format!("failed to count tables: {e}"))?;
    conn.close()
        .await
        .map_err(|e| format!("failed to close database after verification: {e}"))?;

    if integrity != "ok" {
        return Err(format!("database integrity_check failed: {integrity}"));
    }

    Ok(DbVerifyReport {
        cipher_version,
        integrity_ok: true,
        table_count: table_count.max(0) as usize,
    })
}

/// Re-encrypt an encrypted database in place under a new derived key
/// (`PRAGMA rekey`, used when rotating the Recovery Key / Master DEK).
///
/// Caller must ensure no open connection pool currently holds `db_path`.
pub async fn rekey_encrypted_db(db_path: &Path, old_key: &DbKey, new_key: &DbKey) -> Result<(), String> {
    let mut conn = SqliteConnectOptions::new()
        .filename(db_path)
        .create_if_missing(false)
        .pragma("key", old_key.pragma_key_value().as_str().to_owned())
        .journal_mode(SqliteJournalMode::Wal)
        .disable_statement_logging()
        .connect()
        .await
        .map_err(|e| format!("failed to open database for rekey: {e}"))?;

    sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
        .execute(&mut conn)
        .await
        .map_err(|e| format!("failed to checkpoint WAL before rekey: {e}"))?;
    let new_literal = new_key.pragma_key_value();
    let rekey_sql = Zeroizing::new(format!("PRAGMA rekey = {}", new_literal.as_str()));
    sqlx::raw_sql(AssertSqlSafe(rekey_sql.as_str().to_owned()))
        .execute(&mut conn)
        .await
        .map_err(|e| format!("PRAGMA rekey failed: {e}"))?;
    sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
        .execute(&mut conn)
        .await
        .map_err(|e| format!("failed to checkpoint WAL after rekey: {e}"))?;
    conn.close()
        .await
        .map_err(|e| format!("failed to close database after rekey: {e}"))?;

    verify_encrypted_db(db_path, new_key).await?;
    Ok(())
}

/// Query SQLCipher's compiled version string on an in-memory connection.
pub async fn sqlcipher_version() -> Result<String, String> {
    let mut conn = SqliteConnectOptions::new()
        .in_memory(true)
        .disable_statement_logging()
        .connect()
        .await
        .map_err(|e| format!("failed to open in-memory SQLCipher connection: {e}"))?;
    let ver: String = sqlx::query_scalar("PRAGMA cipher_version")
        .fetch_one(&mut conn)
        .await
        .map_err(|e| format!("PRAGMA cipher_version failed: {e}"))?;
    let _ = conn.close().await;
    Ok(ver)
}

async fn collect_table_row_counts(
    conn: &mut <SqliteConnectOptions as ConnectOptions>::Connection,
) -> Result<BTreeMap<String, u64>, String> {
    let rows =
        sqlx::query("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name")
            .fetch_all(&mut *conn)
            .await
            .map_err(|e| format!("failed to list tables: {e}"))?;
    let mut counts = BTreeMap::new();
    for row in rows {
        let name: String = row.try_get(0).map_err(|e| format!("failed to read table name: {e}"))?;
        let quoted = name.replace('"', "\"\"");
        let count_sql = format!("SELECT count(*) FROM \"{quoted}\"");
        let count: i64 = sqlx::query_scalar(AssertSqlSafe(count_sql))
            .fetch_one(&mut *conn)
            .await
            .map_err(|e| format!("failed to count rows in `{name}`: {e}"))?;
        counts.insert(name, count.max(0) as u64);
    }
    Ok(counts)
}

fn escape_sql_single_quoted(value: &str) -> String {
    value.replace('\'', "''")
}

fn ensure_sufficient_disk_space(db_path: &Path, required_bytes: u64) -> Result<(), String> {
    let dir = db_path.parent().unwrap_or_else(|| Path::new("."));
    let Some(available) = available_disk_bytes(dir) else {
        return Ok(());
    };
    if available < required_bytes {
        return Err(format!(
            "insufficient free disk space to safely encrypt database: need at least {} bytes, only {} bytes available in {}",
            required_bytes,
            available,
            dir.display()
        ));
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn available_disk_bytes(dir: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    let wide: Vec<u16> = dir.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let mut free_bytes_available: u64 = 0;
    let mut total_bytes: u64 = 0;
    let mut total_free_bytes: u64 = 0;
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free_bytes_available,
            &mut total_bytes,
            &mut total_free_bytes,
        )
    };
    (ok != 0).then_some(free_bytes_available)
}

#[cfg(unix)]
fn available_disk_bytes(dir: &Path) -> Option<u64> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let c_path = CString::new(dir.as_os_str().as_bytes()).ok()?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
    if rc != 0 {
        return None;
    }
    let frsize = if stat.f_frsize > 0 {
        stat.f_frsize as u64
    } else {
        stat.f_bsize as u64
    };
    Some((stat.f_bavail as u64).saturating_mul(frsize))
}

#[cfg(not(any(target_os = "windows", unix)))]
fn available_disk_bytes(_dir: &Path) -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::recovery::encode_recovery_key;

    fn test_key(seed: u8) -> DbKey {
        DbKey::from_master_dek(&[seed; 32]).unwrap()
    }

    #[tokio::test]
    async fn encrypted_open_pool_wrong_key_rekey_and_export_work_end_to_end() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("meridian.db");
        let export_path = dir.path().join("exported.db");

        let dek1 = [0x21_u8; 32];
        let key1 = DbKey::from_master_dek(&dek1).unwrap();
        let key2 = test_key(0x99);

        assert_eq!(inspect_db_file(&db_path).unwrap(), DbFileState::Missing);

        // Migrate and open fresh encrypted DB through SeaORM pool
        crate::db::sea::bridge::migrate_file_with_key(&db_path, Some(&key1))
            .await
            .unwrap();
        let db = crate::db::sea::open_encrypted(&db_path, &key1).await.unwrap();
        db.write(async |tx| {
            crate::db::sea::ops::preference::set(tx, "secret.sentinel", "cipher-sentinel-value-98765", 1000).await
        })
        .await
        .unwrap();
        // Close pool cleanly so WAL is flushed before inspecting on-disk bytes.
        db.checkpoint_and_close().await.unwrap();

        assert_eq!(inspect_db_file(&db_path).unwrap(), DbFileState::Encrypted);
        let raw_bytes = fs::read(&db_path).unwrap();
        assert!(!raw_bytes.starts_with(SQLITE_PLAINTEXT_HEADER));
        assert!(
            !raw_bytes.windows(15).any(|w| w == b"cipher-sentinel"),
            "plaintext preference value must never appear on disk"
        );

        // Wrong key must fail verification
        assert!(verify_encrypted_db(&db_path, &key2).await.is_err());

        // Recovery Key derived independently opens and verifies the DB
        let recovery_key = encode_recovery_key(&dek1);
        let key_from_recovery = DbKey::from_recovery_key(&recovery_key).unwrap();
        let report = verify_encrypted_db(&db_path, &key_from_recovery).await.unwrap();
        assert!(report.integrity_ok);
        assert!(!report.cipher_version.is_empty());
        assert!(report.table_count > 10);

        // Export to plaintext and read back
        let exported = export_encrypted_to_plaintext(&db_path, &key_from_recovery, &export_path)
            .await
            .unwrap();
        assert_eq!(inspect_db_file(&export_path).unwrap(), DbFileState::Plaintext);
        assert!(exported.tables_verified > 10);
        let plain_db = crate::db::sea::open(&export_path).await.unwrap();
        assert_eq!(
            crate::db::sea::ops::preference::get(&plain_db, "secret.sentinel")
                .await
                .unwrap()
                .as_deref(),
            Some("cipher-sentinel-value-98765")
        );
        plain_db.checkpoint_and_close().await.unwrap();

        // Rekey from key1 -> key2
        rekey_encrypted_db(&db_path, &key1, &key2).await.unwrap();
        assert!(verify_encrypted_db(&db_path, &key1).await.is_err());
        assert!(verify_encrypted_db(&db_path, &key2).await.is_ok());
    }

    #[tokio::test]
    async fn plaintext_migration_preserves_all_rows_and_crash_recovery_restores_backup() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("meridian.db");
        let key = test_key(0x55);

        // Seed plaintext DB with SeaORM schema + data
        crate::db::sea::bridge::migrate_file(&db_path).await.unwrap();
        let plain = crate::db::sea::open(&db_path).await.unwrap();
        plain
            .write(async |tx| crate::db::sea::ops::preference::set(tx, "migrate.check", "preserved-value", 42).await)
            .await
            .unwrap();
        plain.checkpoint_and_close().await.unwrap();
        assert_eq!(inspect_db_file(&db_path).unwrap(), DbFileState::Plaintext);

        // Simulate a stale partial `.enc.tmp` from a prior crash; migration must clean & succeed
        fs::write(migration_tmp_path(&db_path), b"partial-junk").unwrap();

        let outcome = migrate_plaintext_to_encrypted(&db_path, &key).await.unwrap();
        let EncryptionMigrationOutcome::Migrated(report) = outcome else {
            panic!("expected Migrated, got {outcome:?}");
        };
        assert!(report.tables_verified > 10);
        assert!(report.total_rows_verified >= 1);
        assert_eq!(inspect_db_file(&db_path).unwrap(), DbFileState::Encrypted);
        assert!(!migration_tmp_path(&db_path).exists());
        assert!(!migration_backup_path(&db_path).exists());

        // Second call is idempotent
        assert_eq!(
            migrate_plaintext_to_encrypted(&db_path, &key).await.unwrap(),
            EncryptionMigrationOutcome::AlreadyEncrypted
        );

        let reopened = crate::db::sea::open_encrypted(&db_path, &key).await.unwrap();
        assert_eq!(
            crate::db::sea::ops::preference::get(&reopened, "migrate.check")
                .await
                .unwrap()
                .as_deref(),
            Some("preserved-value")
        );
        reopened.checkpoint_and_close().await.unwrap();

        // Test crash recovery when `meridian.db` vanished mid-swap and `.pre-encrypt.bak` exists
        let crash_dir = tempfile::tempdir().unwrap();
        let crash_db = crash_dir.path().join("meridian.db");
        let mut fake_plain = SQLITE_PLAINTEXT_HEADER.to_vec();
        fake_plain.extend_from_slice(&[0_u8; 64]);
        fs::write(migration_backup_path(&crash_db), &fake_plain).unwrap();
        fs::write(migration_tmp_path(&crash_db), b"half-written").unwrap();

        let action = recover_interrupted_migration(&crash_db).unwrap();
        assert_eq!(action, MigrationRecoveryAction::RestoredBackup);
        assert_eq!(inspect_db_file(&crash_db).unwrap(), DbFileState::Plaintext);
        assert!(!migration_backup_path(&crash_db).exists());
        assert!(!migration_tmp_path(&crash_db).exists());
    }
}
