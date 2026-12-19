/// Hosting another coding agent over ACP. Desktop only: every session is a
/// child process.
#[cfg(not(target_os = "android"))]
pub mod acp;
pub mod agent;
/// The JNI calls the core makes into the Android side. The `Java_*` entry
/// points Android calls back into stay in the shell, beside the activity that
/// declares them.
#[cfg(target_os = "android")]
pub mod android_bridge;
pub mod approval;
/// Commands that outlive the turn that started them. Desktop only, like the
/// sandbox they run through.
#[cfg(not(target_os = "android"))]
pub mod background;
#[cfg(not(target_os = "android"))]
pub mod board_collab;
#[cfg(not(target_os = "android"))]
pub mod board_locks;
pub mod bootstrap;
pub(crate) mod child_env;
pub mod client;
pub mod codex_auth;
/// Native Windows desktop automation driver for Computer Use. Desktop only.
#[cfg(not(target_os = "android"))]
pub mod computer_use;
/// Running a command in a container rather than on this machine. Desktop only:
/// Android has no `run_command` to place, and no Docker to place it in.
#[cfg(not(target_os = "android"))]
pub mod container;
pub mod db;
pub mod decimal;
pub mod events;
pub mod files;
/// The endpoint another coding agent's hooks call into. Desktop only: it is a
/// listening socket, and Android has nothing to point at it.
#[cfg(not(target_os = "android"))]
pub mod hooks;
pub mod journal;
pub mod keyring;
pub mod listen_guard;
pub mod logging;
pub mod mcp;
pub mod media;
/// Letting a deployment that trusts its rooms with what it heard one-to-one
/// carry those memories into group turns. Off unless asked for by name.
pub mod memory_policy;
/// Watching the account balance and this install's own spending, and telling
/// somebody over a webhook. Not desktop-only: it is an HTTP client, not a
/// server.
pub mod notify;
pub mod phone_use;
pub mod plan_files;
pub mod provider;
pub mod redaction;
pub mod remote_agent;
#[cfg(not(target_os = "android"))]
pub mod sandbox;
pub mod secrets;
pub mod services;
pub mod sleep_inhibitor;
pub mod som_annotator;
pub mod state;
pub mod tools;
pub mod tts;
pub mod turn;
pub mod util;
pub mod voice;
pub mod workspace;
#[cfg(not(target_os = "android"))]
pub mod worktree;
