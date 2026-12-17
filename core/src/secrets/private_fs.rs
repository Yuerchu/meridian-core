//! Atomic file writes with owner-only Unix permissions (`0o600` files, `0o700` dirs).

use std::fs;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Ensure `dir` exists and, on Unix, tighten its permissions to `0o700`.
pub fn create_private_dir_all(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir).with_context(|| format!("failed to create private directory {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("failed to set 0o700 permissions on {}", dir.display()))?;
    }
    Ok(())
}

/// Write `contents` to a unique sibling temporary file created with mode `0o600`
/// (on Unix), `sync_all`, and atomically rename it into place over `path`.
///
/// The mode is applied at file creation rather than via a post-write `chmod` so
/// there is never a window where the file is readable by other local users.
pub fn write_private_atomically(path: &Path, contents: &[u8]) -> Result<()> {
    let dir = path
        .parent()
        .with_context(|| format!("failed to compute parent directory for {}", path.display()))?;
    let file_name = path.file_name().and_then(|name| name.to_str()).unwrap_or("secret");
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = dir.join(format!(".{file_name}.tmp-{}-{nonce}-{seq}", std::process::id()));

    let write_outcome: Result<()> = (|| {
        let mut options = fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut tmp_file = options
            .open(&tmp_path)
            .with_context(|| format!("failed to create temp file at {}", tmp_path.display()))?;
        tmp_file
            .write_all(contents)
            .with_context(|| format!("failed to write temp file at {}", tmp_path.display()))?;
        tmp_file
            .sync_all()
            .with_context(|| format!("failed to sync temp file at {}", tmp_path.display()))?;
        Ok(())
    })();

    if let Err(err) = write_outcome {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    match fs::rename(&tmp_path, path) {
        Ok(()) => Ok(()),
        Err(initial_error) => {
            #[cfg(target_os = "windows")]
            {
                if path.exists() {
                    fs::remove_file(path).with_context(|| {
                        format!("failed to remove existing file at {} before replace", path.display())
                    })?;
                    fs::rename(&tmp_path, path).with_context(|| {
                        format!(
                            "failed to replace file at {} with {}",
                            path.display(),
                            tmp_path.display()
                        )
                    })?;
                    return Ok(());
                }
            }

            let _ = fs::remove_file(&tmp_path);
            Err(initial_error).with_context(|| {
                format!(
                    "failed to atomically replace {} with {}",
                    path.display(),
                    tmp_path.display()
                )
            })
        }
    }
}
