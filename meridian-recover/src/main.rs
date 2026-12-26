//! Standalone disaster recovery CLI for Meridian encrypted vaults & SQLCipher
//! databases (#57).
//!
//! Runs with zero GUI / WebView dependencies so a user can always verify,
//! derive raw SQLCipher keys, export plaintext SQLite backups, or repair OS
//! keyring slots using their Recovery Key (`MRK1-...`) even if the desktop app
//! itself cannot start.

use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use meridian_core::secrets::cli as vault_cli;
use zeroize::Zeroizing;

#[derive(Parser, Debug)]
#[command(
    name = "meridian-recover",
    about = "Standalone recovery tool for Meridian SQLCipher databases and local.vault.",
    version
)]
struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Derive the SQLCipher 4 raw PRAGMA key from a Recovery Key (offline, touches no files).
    DeriveKey {
        /// Read Recovery Key from a file instead of prompting on stdin.
        #[arg(long, value_name = "PATH")]
        recovery_key_file: Option<PathBuf>,
    },
    /// Verify that a Recovery Key decrypts meridian.db (and local.vault if present).
    Verify {
        /// Meridian data directory (defaults to the desktop app's platform data dir).
        #[arg(short, long, value_name = "PATH", env = "MERIDIAN_DATA_DIR")]
        data_dir: Option<PathBuf>,
        /// Read Recovery Key from a file instead of prompting on stdin.
        #[arg(long, value_name = "PATH")]
        recovery_key_file: Option<PathBuf>,
    },
    /// Export an encrypted meridian.db to a standalone plaintext SQLite file.
    Export {
        /// Destination path for the decrypted SQLite database (must not already exist).
        #[arg(short, long, value_name = "PATH")]
        out: PathBuf,
        /// Meridian data directory (defaults to the desktop app's platform data dir).
        #[arg(short, long, value_name = "PATH", env = "MERIDIAN_DATA_DIR")]
        data_dir: Option<PathBuf>,
        /// Read Recovery Key from a file instead of prompting on stdin.
        #[arg(long, value_name = "PATH")]
        recovery_key_file: Option<PathBuf>,
    },
    /// Re-bind this machine's OS keyring slot in local.vault using your Recovery Key.
    RepairSlots {
        /// Meridian data directory (defaults to the desktop app's platform data dir).
        #[arg(short, long, value_name = "PATH", env = "MERIDIAN_DATA_DIR")]
        data_dir: Option<PathBuf>,
        /// Read Recovery Key from a file instead of prompting on stdin.
        #[arg(long, value_name = "PATH")]
        recovery_key_file: Option<PathBuf>,
    },
}

fn main() -> ExitCode {
    let args = Args::parse();
    match run(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("meridian-recover: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: Args) -> Result<(), String> {
    match args.command {
        Command::DeriveKey { recovery_key_file } => {
            let key = read_recovery_key(recovery_key_file)?;
            let derived = vault_cli::derive_key_from_recovery_key(&key)?;
            println!("DEK fingerprint : {}", derived.dek_fingerprint);
            println!(
                "SQLCipher PRAGMA: PRAGMA key = {};",
                derived.pragma_key_literal.as_str()
            );
            Ok(())
        }
        Command::Verify {
            data_dir,
            recovery_key_file,
        } => {
            let data_dir = resolve_data_dir(data_dir)?;
            let key = read_recovery_key(recovery_key_file)?;
            let rt = build_runtime()?;
            let summary = rt.block_on(vault_cli::verify_data_dir(&data_dir, &key))?;
            println!("Data directory  : {}", data_dir.display());
            println!("DEK fingerprint : {}", summary.dek_fingerprint);
            println!("Database state  : {:?}", summary.db_state);
            if let Some(v) = summary.db_verify {
                println!("SQLCipher       : {}", v.cipher_version);
                println!("Integrity check : {}", if v.integrity_ok { "ok" } else { "FAILED" });
                println!("Tables          : {}", v.table_count);
            }
            println!(
                "local.vault     : {}",
                if !summary.local_vault_present {
                    "missing (meridian.db is still recoverable with Recovery Key alone)"
                } else if summary.local_vault_decrypted {
                    "present and verified"
                } else {
                    "present, but payload did not match this Recovery Key"
                }
            );
            Ok(())
        }
        Command::Export {
            out,
            data_dir,
            recovery_key_file,
        } => {
            let data_dir = resolve_data_dir(data_dir)?;
            let key = read_recovery_key(recovery_key_file)?;
            let rt = build_runtime()?;
            let report = rt.block_on(vault_cli::export_data_dir(&data_dir, &key, &out))?;
            println!("Exported plaintext SQLite database to {}", out.display());
            println!(
                "Verified {} tables ({} rows, {} bytes)",
                report.tables_verified, report.total_rows_verified, report.exported_bytes
            );
            Ok(())
        }
        Command::RepairSlots {
            data_dir,
            recovery_key_file,
        } => {
            let data_dir = resolve_data_dir(data_dir)?;
            let key = read_recovery_key(recovery_key_file)?;
            let rt = build_runtime()?;
            let summary = rt.block_on(vault_cli::repair_primary_slot(&data_dir, &key))?;
            println!("Rebound primary OS keyring slot for {}", data_dir.display());
            println!("DEK fingerprint : {}", summary.dek_fingerprint);
            println!(
                "Database check  : {}",
                if summary.db_verified {
                    "verified encrypted meridian.db"
                } else {
                    "no encrypted meridian.db present"
                }
            );
            Ok(())
        }
    }
}

fn build_runtime() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("failed to start async runtime: {e}"))
}

fn resolve_data_dir(explicit: Option<PathBuf>) -> Result<PathBuf, String> {
    if let Some(dir) = explicit {
        return Ok(dir);
    }
    vault_cli::default_desktop_data_dir()
        .ok_or_else(|| "could not resolve platform data directory; pass --data-dir".to_string())
}

fn read_recovery_key(file: Option<PathBuf>) -> Result<Zeroizing<String>, String> {
    if let Some(path) = file {
        let raw = std::fs::read_to_string(&path)
            .map_err(|e| format!("failed to read recovery key file {}: {e}", path.display()))?;
        return Ok(Zeroizing::new(raw.trim().to_owned()));
    }
    eprint!("Enter Meridian Recovery Key (MRK1-...): ");
    let _ = io::stderr().flush();
    let mut line = String::new();
    io::stdin()
        .lock()
        .read_line(&mut line)
        .map_err(|e| format!("failed to read recovery key from stdin: {e}"))?;
    let trimmed = line.trim().to_owned();
    if trimmed.is_empty() {
        return Err("recovery key input was empty".into());
    }
    Ok(Zeroizing::new(trimmed))
}
