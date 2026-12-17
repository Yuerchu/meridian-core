//! The local endpoint another coding agent's hooks call into.
//!
//! "Hook" here means a Claude Code hook, not a git one. Claude Code fires a
//! `PermissionRequest` when it wants to leave plan mode; the plugin behind that
//! hook posts the plan here, and what this answers decides whether the plan
//! goes back for another draft or carries on to the user.
//!
//! The listener is deliberately general — one HTTP server, routes added as more
//! hook events earn one — while [`review`] is the business of this first route.
//!
//! ## The one rule
//!
//! Claude Code treats every failure of an HTTP hook as *proceed*: a refused
//! connection, a non-2xx, a timeout, a body that will not parse. That is the
//! right default and this module is built around it rather than against it.
//! Anything uncertain here becomes a non-200 or an `Inconclusive`, and the plan
//! carries on to the user, who was always the one meant to approve it. The only
//! thing that stops a plan is a review that ran, parsed, and said so.

pub(crate) mod http;
pub(crate) mod protocol;
pub(crate) mod review;
pub(crate) mod verdict;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use tokio::net::TcpListener;
use tokio::sync::{Mutex, watch};

use crate::db::sea::cap::Db;
use crate::listen_guard::validate_listen_config;
use crate::secrets::{SecretName, SecretScope, SecretsManager};
use crate::services::Services;
use crate::util::now_ms;

/// Global secret name holding the loopback hook server bearer token.
pub const HOOKS_TOKEN_SECRET: &str = "HOOKS_SERVER_TOKEN";

fn hooks_token_secret_name() -> SecretName {
    SecretName::new(HOOKS_TOKEN_SECRET).expect("static HOOKS_SERVER_TOKEN is a valid SecretName")
}

/// Which incarnation of the server wrote the handshake file.
///
/// Saving settings stops the old server and starts a new one 300ms later, but
/// the old server deletes the handshake from the tail of its own task — on the
/// runtime's schedule, not inside that window. Busy enough and it runs *after*
/// the new server has written the file, deleting a live server's only
/// advertisement: the endpoint answers fine while the plugin reports it as not
/// running, until the app is restarted.
///
/// So the file records who wrote it, and a departing server only deletes what
/// it still owns. This covers both ways the accept loop can exit — an explicit
/// `stop()` and the channel closing when the server is replaced — which a
/// synchronous delete inside `stop()` would not.
static GENERATION: AtomicU64 = AtomicU64::new(0);

const DEFAULT_PORT: u16 = 8765;
const DEFAULT_TIMEOUT_SECS: u32 = 600;
/// The longest a review is allowed to take, and not a number we are free to
/// choose: three layers have to decrease, or nobody gets to say "timed out".
///
/// ```text
/// this ceiling  1200s  ← Meridian gives up and answers 504
/// plugin budget 1260s  ← plugin gives up and reports it to the user
/// hook timeout  1320s  ← Claude Code kills the hook process; user sees nothing
/// ```
///
/// Raising this without raising `BUDGET_MS` in `plan-review-hook.mjs` and
/// `timeout` in the plugin's `hooks.json` does not buy a longer review — it
/// just moves the cutoff to the layer that cannot explain itself.
///
/// The first ceiling here was 300s, chosen on the assumption that a review is a
/// short verdict after a bit of reading. Measured against a real repository it
/// is not: the reviewer is a model of roughly the capability of the one being
/// reviewed, and it works like one — an observed run took 274s over 71 messages
/// and some sixty tool calls before it had checked what the plan claimed. That
/// is the job being done properly, not a runaway, so the budget follows the
/// work rather than the other way round.
const MAX_TIMEOUT_SECS: u32 = 1200;

fn clamp_timeout(secs: u32) -> u32 {
    secs.clamp(10, MAX_TIMEOUT_SECS)
}

/// How many times a plan may be sent back before the gate gives up and lets it
/// through. `0` means never give up on that count alone.
///
/// Not the mechanism that guarantees termination — that is the plugin's
/// stagnation check, which passes a plan the moment two rounds in a row bring
/// no material change, and which measures progress rather than counting it.
/// This covers the narrower case of an agent that keeps producing genuinely
/// different plans that keep failing review, where the question is not
/// correctness but how much the user is willing to spend. So it is theirs to
/// set, and `0` is a legitimate answer.
const DEFAULT_MAX_ROUNDS: u32 = 5;
const MAX_MAX_ROUNDS: u32 = 20;

fn clamp_rounds(rounds: u32) -> u32 {
    rounds.min(MAX_MAX_ROUNDS)
}
/// The file the plugin reads to find this server.
const HANDSHAKE: &str = "plan-gate.json";
/// The inbound request contract. Version 2 requires every key to be present,
/// including keys whose value may be JSON `null`.
const HOOK_PROTOCOL_VERSION: u32 = 2;

#[derive(Debug, Clone)]
pub struct HookConfig {
    pub enabled: bool,
    pub host: String,
    pub port: u16,
    /// Generated on first enable. Loopback is not a boundary on a desktop —
    /// every process on the machine can reach it, and so can any page the
    /// user's browser has open.
    pub token: Option<String>,
    /// `"<provider_id>:<model_id>"`. No default: which model reviews plans is
    /// the whole point of the feature, and picking one here would quietly
    /// review with whatever happened to be first in the provider list.
    pub review_model: Option<String>,
    /// Supplies temperature, thinking and the rest. `None` uses the default
    /// assistant. The persona is always replaced by the review prompt.
    pub assistant_id: Option<String>,
    pub timeout_secs: u32,
    /// Rounds before the gate stops blocking. `0` = no limit; see
    /// [`DEFAULT_MAX_ROUNDS`].
    pub max_rounds: u32,
}

impl Default for HookConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            host: "127.0.0.1".into(),
            port: DEFAULT_PORT,
            token: None,
            review_model: None,
            assistant_id: None,
            timeout_secs: DEFAULT_TIMEOUT_SECS,
            max_rounds: DEFAULT_MAX_ROUNDS,
        }
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct HookStatus {
    pub enabled: bool,
    pub running: bool,
    pub host: String,
    pub port: u16,
    /// Where the plugin will look for us. Shown in settings so a user who is
    /// debugging can check the file themselves.
    pub handshake_path: Option<String>,
}

fn parse_stored_bool(key: &str, raw: Option<String>, default: bool) -> Result<bool, String> {
    match raw.as_deref() {
        None => Ok(default),
        Some("true") => Ok(true),
        Some("false") => Ok(false),
        Some(value) => Err(format!("preference {key} must be 'true' or 'false', got {value:?}")),
    }
}

fn parse_stored_u16(key: &str, raw: Option<String>, default: u16) -> Result<u16, String> {
    let Some(raw) = raw else {
        return Ok(default);
    };
    let value = raw
        .parse::<u16>()
        .map_err(|error| format!("preference {key} has invalid integer {raw:?}: {error}"))?;
    if value.to_string() != raw {
        return Err(format!(
            "preference {key} must use canonical decimal digits, got {raw:?}"
        ));
    }
    Ok(value)
}

fn parse_stored_u32(key: &str, raw: Option<String>, default: u32) -> Result<u32, String> {
    let Some(raw) = raw else {
        return Ok(default);
    };
    let value = raw
        .parse::<u32>()
        .map_err(|error| format!("preference {key} has invalid integer {raw:?}: {error}"))?;
    if value.to_string() != raw {
        return Err(format!(
            "preference {key} must use canonical decimal digits, got {raw:?}"
        ));
    }
    Ok(value)
}

/// One-time idempotent migration from plaintext `preferences["hooks.token"]`
/// into [`SecretsManager`] (`HOOKS_SERVER_TOKEN`).
///
/// Writes to the secret store first and deletes the SQLite row only after the
/// secret write is confirmed, so a failure leaves the legacy value intact for
/// the next startup. Does not touch the secret store at all when no legacy
/// plaintext token is present.
pub async fn migrate_legacy_token(db: &Db, secrets: &SecretsManager) -> Result<(), String> {
    use crate::db::sea::ops::preference;

    // pool-read-before-write: SecretsManager file/keyring I/O must not run under a SQLite write lock;
    // the follow-up write transaction only deletes hooks.token after the encrypted write succeeds.
    let legacy = preference::get(db, "hooks.token")
        .await
        .map_err(|error| format!("failed to read legacy preference hooks.token: {error}"))?;
    let Some(raw) = legacy else {
        return Ok(());
    };

    if !raw.is_empty() {
        let name = hooks_token_secret_name();
        let existing = secrets
            .get(&SecretScope::Global, &name)
            .await
            .map_err(|error| format!("failed to inspect {HOOKS_TOKEN_SECRET} during migration: {error}"))?;
        if existing.as_deref().is_none_or(str::is_empty) {
            secrets
                .set(&SecretScope::Global, &name, &raw)
                .await
                .map_err(|error| format!("failed to migrate hooks.token into {HOOKS_TOKEN_SECRET}: {error}"))?;
        }
    }

    db.write(async |tx| preference::delete(tx, "hooks.token").await)
        .await
        .map_err(|error| format!("failed to clear legacy preference hooks.token: {error}"))?;
    if !raw.is_empty() {
        tracing::info!("migrated legacy hooks.token preference into encrypted secrets vault");
    }
    Ok(())
}

pub async fn load_config(db: &Db, secrets: &SecretsManager) -> Result<HookConfig, String> {
    let get = async |key: &str| -> Result<Option<String>, String> {
        crate::db::sea::ops::preference::get(db, key)
            .await
            .map_err(|error| format!("failed to read preference {key}: {error}"))
    };

    let enabled = parse_stored_bool("hooks.enabled", get("hooks.enabled").await?, false)?;
    let host = get("hooks.host").await?.unwrap_or_else(|| "127.0.0.1".into());
    let port = parse_stored_u16("hooks.port", get("hooks.port").await?, DEFAULT_PORT)?;
    let token = secrets
        .get(&SecretScope::Global, &hooks_token_secret_name())
        .await
        .map_err(|error| format!("failed to read {HOOKS_TOKEN_SECRET}: {error}"))?
        .filter(|s| !s.is_empty());

    Ok(HookConfig {
        enabled,
        host,
        port,
        token,
        review_model: get("hooks.plan_review.model").await?.filter(|s| !s.is_empty()),
        assistant_id: get("hooks.plan_review.assistant_id").await?.filter(|s| !s.is_empty()),
        // Clamped on the way in as well as on the way out, so a value stored
        // before the ceiling existed corrects itself on the next load instead
        // of waiting for someone to open the settings page and press save.
        timeout_secs: clamp_timeout(parse_stored_u32(
            "hooks.plan_review.timeout_secs",
            get("hooks.plan_review.timeout_secs").await?,
            DEFAULT_TIMEOUT_SECS,
        )?),
        max_rounds: clamp_rounds(parse_stored_u32(
            "hooks.plan_review.max_rounds",
            get("hooks.plan_review.max_rounds").await?,
            DEFAULT_MAX_ROUNDS,
        )?),
    })
}

/// Persists the bearer token in [`SecretsManager`] first, then writes the
/// remaining settings in one transaction (and removes any legacy
/// `preferences["hooks.token"]` row) so a failure part-way never leaves a
/// listener enabled without a token or plaintext in SQLite.
pub async fn save_config(db: &Db, secrets: &SecretsManager, config: &HookConfig) -> Result<(), String> {
    use crate::db::sea::ops::preference;

    let token_name = hooks_token_secret_name();
    match config.token.as_deref().filter(|s| !s.is_empty()) {
        Some(token) => {
            secrets
                .set(&SecretScope::Global, &token_name, token)
                .await
                .map_err(|error| format!("failed to save {HOOKS_TOKEN_SECRET}: {error}"))?;
        }
        None => {
            secrets
                .delete(&SecretScope::Global, &token_name)
                .await
                .map_err(|error| format!("failed to delete {HOOKS_TOKEN_SECRET}: {error}"))?;
        }
    }

    let now = now_ms();
    db.write(async |tx| {
        preference::set(tx, "hooks.enabled", if config.enabled { "true" } else { "false" }, now).await?;
        preference::set(tx, "hooks.host", &config.host, now).await?;
        preference::set(tx, "hooks.port", &config.port.to_string(), now).await?;
        preference::delete(tx, "hooks.token").await?;
        preference::set(
            tx,
            "hooks.plan_review.model",
            config.review_model.as_deref().unwrap_or(""),
            now,
        )
        .await?;
        preference::set(
            tx,
            "hooks.plan_review.assistant_id",
            config.assistant_id.as_deref().unwrap_or(""),
            now,
        )
        .await?;
        preference::set(
            tx,
            "hooks.plan_review.timeout_secs",
            &clamp_timeout(config.timeout_secs).to_string(),
            now,
        )
        .await?;
        preference::set(
            tx,
            "hooks.plan_review.max_rounds",
            &clamp_rounds(config.max_rounds).to_string(),
            now,
        )
        .await?;
        Ok::<(), sea_orm::DbErr>(())
    })
    .await
    .map_err(|e| e.to_string())
}

pub(crate) struct SharedState {
    pub config: HookConfig,
    pub review_slots: Arc<tokio::sync::Semaphore>,
    /// Also how a review announces that its conversation exists or has moved on.
    ///
    /// The review loop deliberately streams to nobody — there is no window
    /// waiting on it. But the conversation it writes shows up in the sidebar,
    /// and the sidebar only refetches when something says so. Without that the
    /// review is invisible for the several minutes it runs, which is the same
    /// as the gate not being installed.
    pub services: Services,
}

pub struct HookServer {
    state: Arc<SharedState>,
    shutdown_tx: watch::Sender<bool>,
    running: Arc<AtomicBool>,
    handshake: Option<std::path::PathBuf>,
}

impl HookServer {
    pub fn new(services: Services, config: HookConfig) -> Self {
        let handshake = Some(services.paths.data_dir.join(HANDSHAKE));
        let (shutdown_tx, _) = watch::channel(false);
        Self {
            state: Arc::new(SharedState {
                config,
                services,
                review_slots: Arc::new(tokio::sync::Semaphore::new(http::MAX_REVIEWS)),
            }),
            shutdown_tx,
            running: Arc::new(AtomicBool::new(false)),
            handshake,
        }
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    pub fn status(&self) -> HookStatus {
        HookStatus {
            enabled: self.state.config.enabled,
            running: self.is_running(),
            host: self.state.config.host.clone(),
            port: self.state.config.port,
            handshake_path: self.handshake.as_ref().map(|p| p.display().to_string()),
        }
    }

    pub fn start(&self) -> Result<(), String> {
        if self.is_running() {
            return Err("hook server is already running".into());
        }
        validate_listen_config(
            &self.state.config.host,
            self.state.config.token.as_deref(),
            "the hook token",
        )?;

        let state = self.state.clone();
        let running = self.running.clone();
        let handshake = self.handshake.clone();
        let mut shutdown_rx = self.shutdown_tx.subscribe();
        let generation = GENERATION.fetch_add(1, Ordering::Relaxed) + 1;

        running.store(true, Ordering::Relaxed);

        tokio::spawn(async move {
            let addr = format!("{}:{}", state.config.host, state.config.port);
            let listener = match TcpListener::bind(&addr).await {
                Ok(l) => {
                    tracing::info!("hook server listening on {addr}");
                    l
                }
                Err(e) => {
                    tracing::error!(error = %e, "failed to bind hook server to {addr}");
                    running.store(false, Ordering::Relaxed);
                    return;
                }
            };

            // Written only after the bind succeeds: the file means "there is
            // something listening on this port", and writing it earlier would
            // point the plugin at a port that lost the race for it.
            if let Some(path) = &handshake {
                write_handshake(path, &state.config, generation);
            }

            let connections = Arc::new(tokio::sync::Semaphore::new(http::MAX_CONNECTIONS));
            loop {
                tokio::select! {
                    changed = shutdown_rx.changed() => {
                        // Err = every sender dropped, i.e. this server was
                        // replaced. Same meaning as `true`, and not treating it
                        // that way spins on a closed channel.
                        if changed.is_err() || *shutdown_rx.borrow() {
                            tracing::info!("hook server shutting down");
                            break;
                        }
                    }
                    accepted = listener.accept() => {
                        match accepted {
                            Ok((stream, peer)) => {
                                // Never queue or spawn excess connections, even when
                                // their clients have not sent a single header byte.
                                if let Some((stream, permit)) = http::admit(stream, &connections) {
                                    http::serve(stream, peer, state.clone(), permit);
                                }
                            }
                            Err(e) => tracing::warn!(error = %e, "hook server accept failed"),
                        }
                    }
                }
            }

            if let Some(path) = &handshake {
                remove_handshake_if_ours(path, generation);
            }
            running.store(false, Ordering::Relaxed);
        });

        Ok(())
    }

    pub fn stop(&self) {
        let _ = self.shutdown_tx.send(true);
        self.running.store(false, Ordering::Relaxed);
    }
}

fn write_handshake(path: &std::path::Path, config: &HookConfig, generation: u64) {
    let body = serde_json::json!({
        "version": HOOK_PROTOCOL_VERSION,
        "host": config.host,
        "port": config.port,
        "token": config.token.as_deref().unwrap_or(""),
        "pid": std::process::id(),
        "timeoutMs": config.timeout_secs as u64 * 1000,
        // The plugin counts the rounds, so it needs the ceiling. Carried here
        // rather than configured on that side because this is where the user
        // already sets the model and the timeout.
        "maxRounds": config.max_rounds,
        "generation": generation,
    });
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    // Written to a sibling created with owner-only permissions (`0o600` on Unix),
    // synced and renamed over the target: two generations overlapping would
    // otherwise leave a half-written file, and the file carries the bearer token.
    match crate::secrets::private_fs::write_private_atomically(path, body.to_string().as_bytes()) {
        // The token is in this file, so say where it is and nothing else.
        Ok(()) => tracing::info!(path = %path.display(), generation, "hook handshake written"),
        Err(e) => {
            tracing::error!(error = %e, path = %path.display(), "failed to write hook handshake");
        }
    }
}

/// Delete the handshake only if this generation is still the one it names.
///
/// Anything else — a newer generation, an unreadable file, one with no
/// generation at all — is left alone. A stale file costs one failed connection
/// that the plugin reports accurately; deleting a live server's file costs a
/// silently disabled gate until the next restart.
fn remove_handshake_if_ours(path: &std::path::Path, generation: u64) {
    let owner = std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .and_then(|v| v.get("generation").and_then(serde_json::Value::as_u64));

    match owner {
        Some(found) if found == generation => {
            let _ = std::fs::remove_file(path);
            tracing::debug!(path = %path.display(), generation, "hook handshake removed");
        }
        other => tracing::debug!(
            path = %path.display(),
            generation,
            found = ?other,
            "hook handshake left in place; it belongs to someone else"
        ),
    }
}

/// Start the server if the user has it enabled, and hand it back either way.
///
/// Returned rather than registered here: the caller is the shell, and where the
/// IPC commands look this up is its business. Nothing inside `HookServer` knows
/// a window exists, and this is the last place that could have.
pub async fn maybe_start(services: Services, config: HookConfig) -> AppHooks {
    let enabled = config.enabled;

    let server = HookServer::new(services, config);

    if enabled {
        if let Err(e) = server.start() {
            tracing::error!(error = %e, "failed to auto-start hook server");
        }
    } else {
        tracing::info!("hook server disabled, skipping auto-start");
    }

    AppHooks(Arc::new(Mutex::new(server)))
}

pub struct AppHooks(pub Arc<Mutex<HookServer>>);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::sea::sea_test_db;
    use crate::keyring::test_support::MockKeyringStore;

    fn test_secrets() -> (tempfile::TempDir, SecretsManager) {
        let dir = tempfile::tempdir().unwrap();
        let mgr = SecretsManager::new_with_keyring_store(dir.path().to_path_buf(), Arc::new(MockKeyringStore::new()));
        (dir, mgr)
    }

    async fn set_preference(db: &Db, key: &str, value: &str) {
        db.write(async |tx| crate::db::sea::ops::preference::set(tx, key, value, 1).await)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn absent_hook_preferences_keep_the_documented_defaults() {
        let (_dir, secrets) = test_secrets();
        let config = load_config(&sea_test_db().await, &secrets).await.unwrap();
        let expected = HookConfig::default();

        assert_eq!(config.enabled, expected.enabled);
        assert_eq!(config.host, expected.host);
        assert_eq!(config.port, expected.port);
        assert_eq!(config.token, expected.token);
        assert_eq!(config.timeout_secs, expected.timeout_secs);
        assert_eq!(config.max_rounds, expected.max_rounds);
    }

    #[tokio::test]
    async fn malformed_hook_preferences_are_not_defaulted() {
        let (_dir, secrets) = test_secrets();
        for (key, value) in [
            ("hooks.enabled", "yes"),
            ("hooks.port", "08765"),
            ("hooks.plan_review.timeout_secs", "ten"),
            ("hooks.plan_review.max_rounds", "-1"),
        ] {
            let db = sea_test_db().await;
            set_preference(&db, key, value).await;
            let error = load_config(&db, &secrets)
                .await
                .expect_err("malformed stored preference must fail");
            assert!(error.contains(key), "{key}: {error}");
        }
    }

    #[tokio::test]
    async fn hook_preference_read_errors_are_not_defaulted() {
        let (_dir, secrets) = test_secrets();
        let db = sea_test_db().await;
        crate::db::sea::execute_for_tests(&db, "DROP TABLE preferences")
            .await
            .unwrap();

        let error = load_config(&db, &secrets)
            .await
            .expect_err("database errors must fail config loading");
        assert!(error.contains("hooks.enabled"), "{error}");
    }

    #[tokio::test]
    async fn legacy_hooks_token_migrates_to_secrets_and_clears_sqlite() {
        let (_dir, secrets) = test_secrets();
        let db = sea_test_db().await;
        set_preference(&db, "hooks.token", "legacy-hook-token-1234567890").await;

        migrate_legacy_token(&db, &secrets).await.unwrap();

        assert_eq!(
            crate::db::sea::ops::preference::get(&db, "hooks.token").await.unwrap(),
            None,
            "legacy plaintext preference must be deleted after migration"
        );
        let config = load_config(&db, &secrets).await.unwrap();
        assert_eq!(config.token.as_deref(), Some("legacy-hook-token-1234567890"));
        assert_eq!(
            secrets
                .get(&SecretScope::Global, &hooks_token_secret_name())
                .await
                .unwrap()
                .as_deref(),
            Some("legacy-hook-token-1234567890")
        );

        // Saving updates the secret and never re-creates the plaintext preference row.
        let updated = HookConfig {
            token: Some("rotated-hook-token-9876543210".into()),
            ..config
        };
        save_config(&db, &secrets, &updated).await.unwrap();
        assert_eq!(
            crate::db::sea::ops::preference::get(&db, "hooks.token").await.unwrap(),
            None
        );
        assert_eq!(
            load_config(&db, &secrets).await.unwrap().token.as_deref(),
            Some("rotated-hook-token-9876543210")
        );
    }

    #[cfg(unix)]
    #[test]
    fn handshake_file_is_written_owner_only_0600() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = handshake_with(dir.path(), 1);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    fn handshake_with(dir: &std::path::Path, generation: u64) -> std::path::PathBuf {
        let path = dir.join(HANDSHAKE);
        write_handshake(&path, &HookConfig::default(), generation);
        path
    }

    #[test]
    fn the_handshake_advertises_the_strict_protocol_version() {
        let dir = tempfile::tempdir().unwrap();
        let path = handshake_with(dir.path(), 1);
        let body: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();

        assert_eq!(body["version"], HOOK_PROTOCOL_VERSION);
    }

    #[test]
    fn a_departing_server_deletes_only_its_own_handshake() {
        let dir = tempfile::tempdir().unwrap();
        let path = handshake_with(dir.path(), 1);

        // The generation that has been replaced tries to clean up last.
        remove_handshake_if_ours(&path, 1);
        assert!(!path.exists(), "its own file should go");

        // Now the case that used to disable the gate: generation 2 is live and
        // generation 1 wakes up late.
        let path = handshake_with(dir.path(), 2);
        remove_handshake_if_ours(&path, 1);
        assert!(path.exists(), "a live server's file must survive a stale cleanup");
    }

    #[test]
    fn a_handshake_that_names_nobody_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(HANDSHAKE);

        for body in ["not json at all", r#"{"port":8765}"#] {
            std::fs::write(&path, body).unwrap();
            remove_handshake_if_ours(&path, 1);
            assert!(path.exists(), "should not delete on `{body}`");
        }
    }

    /// Zero survives, because "never give up on a count" is a real answer here
    /// and not the same as "unset".
    #[test]
    fn the_round_limit_allows_no_limit_at_all() {
        assert_eq!(clamp_rounds(0), 0);
        assert_eq!(clamp_rounds(5), 5);
        assert_eq!(clamp_rounds(999), MAX_MAX_ROUNDS);
    }

    /// A value stored before the ceiling existed (the author's own config held
    /// 1200) has to come back clamped, not honoured.
    #[test]
    fn the_review_timeout_cannot_outlive_the_layers_above_it() {
        assert_eq!(clamp_timeout(3600), MAX_TIMEOUT_SECS);
        assert_eq!(clamp_timeout(1200), 1200);
        assert_eq!(clamp_timeout(300), 300);
        assert_eq!(clamp_timeout(0), 10);
    }
}
