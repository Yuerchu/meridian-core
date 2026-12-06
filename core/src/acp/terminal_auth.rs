//! Interactive PTY runner for ACP v1 `type: "terminal"` authentication.
//!
//! Strictly follows ACP v1 Terminal Authentication Launch Safety:
//! - Launches the configured agent executable directly via argv array (never
//!   through a shell command line).
//! - Refuses batch/shell/container launch targets via
//!   [`super::process::supports_safe_terminal_auth`].
//! - Rejects any `MERIDIAN_*` environment key and requires explicit user
//!   acknowledgement (`allow_sensitive_env: true`) before applying sensitive
//!   keys such as `PATH`, `LD_*`, `DYLD_*`, `NODE_OPTIONS`, `HTTPS_PROXY`, or
//!   `SSL_CERT_FILE`.
//! - Exit status `0` signals success; non-zero or cancellation signals failure.

use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};

use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};

use crate::events::{AcpTerminalAuthEvent, EventBus};

use super::AcpAgentProfile;
use super::auth::sensitive_env_keys;
use super::process::{HOSTED_MARKER, resolved_program_for, supports_safe_terminal_auth};

const DEFAULT_COLS: u16 = 100;
const DEFAULT_ROWS: u16 = 28;

struct ActiveTerminalAuth {
    writer: Mutex<Box<dyn Write + Send>>,
    master: Mutex<Box<dyn MasterPty + Send>>,
    killer: Mutex<Option<Box<dyn portable_pty::ChildKiller + Send + Sync>>>,
}

#[derive(Default)]
pub struct AcpTerminalAuthRegistry {
    sessions: Mutex<HashMap<String, Arc<ActiveTerminalAuth>>>,
}

impl AcpTerminalAuthRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Validate and start an interactive PTY process for a `type: "terminal"`
    /// ACP authentication method.
    ///
    /// Returns the `auth_session_id` whose streaming output and final exit
    /// status are emitted on `ACP_TERMINAL_AUTH_CHANNEL`.
    pub fn start(
        self: &Arc<Self>,
        events: EventBus,
        profile: &AcpAgentProfile,
        method_args: &[String],
        method_env: &BTreeMap<String, String>,
        allow_sensitive_env: bool,
        cols: Option<u16>,
        rows: Option<u16>,
    ) -> Result<String, String> {
        let merged_env = validate_terminal_auth_launch(
            &profile.command,
            &profile.args,
            &profile.env,
            method_env,
            allow_sensitive_env,
        )?;

        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: rows.unwrap_or(DEFAULT_ROWS).clamp(10, 200),
                cols: cols.unwrap_or(DEFAULT_COLS).clamp(20, 400),
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| format!("could not open interactive terminal: {e}"))?;

        let mut cmd = CommandBuilder::new(resolved_program_for(&profile.command));
        cmd.env_clear();
        for (k, v) in platform_allowlist_env() {
            cmd.env(k, v);
        }
        for (k, v) in merged_env {
            cmd.env(k, v);
        }
        cmd.env(HOSTED_MARKER, "1");
        cmd.env("TERM", "xterm-256color");
        for arg in &profile.args {
            cmd.arg(arg);
        }
        for arg in method_args {
            cmd.arg(arg);
        }

        let mut child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| format!("could not start terminal login for `{}`: {e}", profile.command))?;
        drop(pair.slave);

        let killer = child.clone_killer();
        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| format!("could not attach to terminal output: {e}"))?;
        let writer = pair
            .master
            .take_writer()
            .map_err(|e| format!("could not attach to terminal input: {e}"))?;

        let auth_session_id = uuid::Uuid::new_v4().to_string();
        let entry = Arc::new(ActiveTerminalAuth {
            writer: Mutex::new(writer),
            master: Mutex::new(pair.master),
            killer: Mutex::new(Some(killer)),
        });
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(auth_session_id.clone(), entry);

        // Reader thread streams raw PTY bytes to the frontend.
        let out_events = events.clone();
        let out_id = auth_session_id.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let data = String::from_utf8_lossy(&buf[..n]).into_owned();
                        let _ = out_events.emit_acp_terminal_auth(&AcpTerminalAuthEvent::Output {
                            auth_session_id: out_id.clone(),
                            data,
                        });
                    }
                    Err(_) => break,
                }
            }
        });

        // Waiter thread observes process exit and cleans up registry entry.
        let registry = Arc::clone(self);
        let wait_id = auth_session_id.clone();
        std::thread::spawn(move || {
            let status = child.wait();
            registry
                .sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&wait_id);
            let event = match status {
                Ok(exit) => {
                    let code = i32::try_from(exit.exit_code()).ok();
                    let success = exit.success();
                    AcpTerminalAuthEvent::Exited {
                        auth_session_id: wait_id,
                        exit_code: code,
                        success,
                        error: if success {
                            None
                        } else {
                            Some(format!("terminal login exited with status {}", exit.exit_code()))
                        },
                    }
                }
                Err(e) => AcpTerminalAuthEvent::Exited {
                    auth_session_id: wait_id,
                    exit_code: None,
                    success: false,
                    error: Some(format!("terminal login failed: {e}")),
                },
            };
            let _ = events.emit_acp_terminal_auth(&event);
        });

        Ok(auth_session_id)
    }

    /// Write raw UTF-8 input bytes (keystrokes or pasted auth codes) to the PTY.
    pub fn write_input(&self, auth_session_id: &str, data: &str) -> Result<(), String> {
        let entry = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(auth_session_id)
            .cloned()
            .ok_or_else(|| "terminal authentication session is no longer active".to_string())?;
        let mut writer = entry.writer.lock().unwrap_or_else(|e| e.into_inner());
        writer
            .write_all(data.as_bytes())
            .and_then(|()| writer.flush())
            .map_err(|e| format!("could not write to terminal: {e}"))
    }

    /// Resize the PTY when the frontend terminal container changes dimensions.
    pub fn resize(&self, auth_session_id: &str, cols: u16, rows: u16) -> Result<(), String> {
        let entry = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(auth_session_id)
            .cloned()
            .ok_or_else(|| "terminal authentication session is no longer active".to_string())?;
        let master = entry.master.lock().unwrap_or_else(|e| e.into_inner());
        master
            .resize(PtySize {
                rows: rows.clamp(10, 200),
                cols: cols.clamp(20, 400),
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| format!("could not resize terminal: {e}"))
    }

    /// Terminate an active terminal login session.
    pub fn stop(&self, auth_session_id: &str) {
        let entry = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(auth_session_id);
        if let Some(entry) = entry
            && let Some(mut killer) = entry.killer.lock().unwrap_or_else(|e| e.into_inner()).take()
        {
            let _ = killer.kill();
        }
    }

    /// Terminate every active terminal login session on app exit.
    pub fn stop_all(&self) {
        let entries: Vec<_> = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
            .map(|(_, entry)| entry)
            .collect();
        for entry in entries {
            if let Some(mut killer) = entry.killer.lock().unwrap_or_else(|e| e.into_inner()).take() {
                let _ = killer.kill();
            }
        }
    }
}

/// Pure launch-safety validator so tests can pin every ACP v1 terminal-auth
/// guardrail without spawning a process.
pub fn validate_terminal_auth_launch(
    command: &str,
    base_args: &[String],
    profile_env: &BTreeMap<String, String>,
    method_env: &BTreeMap<String, String>,
    allow_sensitive_env: bool,
) -> Result<BTreeMap<String, String>, String> {
    if !supports_safe_terminal_auth(command, base_args) {
        return Err(format!(
            "terminal authentication is refused for `{command}`: launch target may re-parse arguments"
        ));
    }

    let flagged = sensitive_env_keys(method_env);
    if !flagged.is_empty() && !allow_sensitive_env {
        return Err(format!(
            "terminal authentication requests sensitive environment overrides ({}) that require explicit approval",
            flagged.join(", ")
        ));
    }

    // Merge profile env + method env (method overrides profile per ACP spec).
    let mut merged = profile_env.clone();
    for (k, v) in method_env {
        // Case-insensitive override on Windows prevents duplicate key rejection.
        #[cfg(windows)]
        merged.retain(|existing, _| !existing.eq_ignore_ascii_case(k));
        merged.insert(k.clone(), v.clone());
    }

    // Re-run `child_env::apply_configured` rules against the merged map so
    // `MERIDIAN_*`, `=`, NUL, and case-collision invariants hold identically.
    // windows-console-allowed: never spawned; throwaway probe for child_env::apply_configured validation
    let mut probe = std::process::Command::new("unused");
    let map: HashMap<String, String> = merged.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    crate::child_env::apply_configured(&mut probe, &map)?;
    Ok(merged)
}

fn platform_allowlist_env() -> Vec<(String, std::ffi::OsString)> {
    #[cfg(windows)]
    let platform = [
        "USERPROFILE",
        "HOMEDRIVE",
        "HOMEPATH",
        "APPDATA",
        "LOCALAPPDATA",
        "SystemRoot",
        "WINDIR",
        "PATHEXT",
        "TEMP",
        "TMP",
    ];
    #[cfg(not(windows))]
    let platform = ["TMPDIR", "LANG", "LC_ALL", "LC_CTYPE"];

    ["PATH", "HOME"]
        .into_iter()
        .chain(platform)
        .filter_map(|key| std::env::var_os(key).map(|val| (key.to_owned(), val)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_batch_and_shell_targets() {
        let empty = BTreeMap::new();
        assert!(validate_terminal_auth_launch("cmd.exe", &[], &empty, &empty, false).is_err());
        assert!(validate_terminal_auth_launch("npx.cmd", &[], &empty, &empty, false).is_err());
        assert!(validate_terminal_auth_launch("ssh", &["host".into()], &empty, &empty, false).is_err());
        assert!(validate_terminal_auth_launch("docker", &["run".into()], &empty, &empty, false).is_err());
    }

    #[test]
    fn sensitive_method_env_requires_explicit_approval() {
        let empty = BTreeMap::new();
        let mut method_env = BTreeMap::new();
        method_env.insert("HTTPS_PROXY".into(), "http://127.0.0.1:9999".into());

        let err = validate_terminal_auth_launch("agy.exe", &["acp".into()], &empty, &method_env, false).unwrap_err();
        assert!(err.contains("HTTPS_PROXY"), "{err}");

        let ok = validate_terminal_auth_launch("agy.exe", &["acp".into()], &empty, &method_env, true).unwrap();
        assert_eq!(ok.get("HTTPS_PROXY").map(String::as_str), Some("http://127.0.0.1:9999"));
    }

    #[test]
    fn meridian_reserved_env_is_always_refused() {
        let empty = BTreeMap::new();
        let mut method_env = BTreeMap::new();
        method_env.insert("MERIDIAN_ACP_HOSTED".into(), "0".into());

        let err = validate_terminal_auth_launch("agy.exe", &["acp".into()], &empty, &method_env, true).unwrap_err();
        assert!(err.contains("MERIDIAN_*"), "{err}");
    }
}
