//! Hosting another coding agent, over the Agent Client Protocol.
//!
//! Meridian is the ACP *client*: it starts `claude-code-acp` as a child process
//! and speaks JSON-RPC to it over stdio. The turn runs in the adapter; what this
//! app owns is the transcript, the approval cards and the window.
//!
//! This is not the shape the roadmap's "correct a common wrong turn" paragraph
//! rejected. That one is `~/.claude/ide/*.lock`, where the *editor* is the
//! server and Claude Code connects to it for selections and diffs — which
//! indeed carries no session lifecycle. ACP is the other way round, and the
//! lifecycle is the protocol.
//!
//! Desktop only. Every session is a child process, which Android does not have.

pub mod approvals;
mod attachments;
pub mod auth;
pub mod bridge;
pub mod elicitation;
pub mod import;
pub mod mapping;
pub mod mounts;
pub mod peer;
mod plan_review;
pub mod process;
pub mod protocol;
pub mod session;
pub mod terminal_auth;

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use crate::db::entity::acp_agent::{self, AcpBuiltinKind};
use crate::db::sea::cap::Db;
use crate::secrets::{SecretName, SecretScope, SecretsManager, derived_id_secret_name};

pub use plan_review::AcpPlanReviewResolution;
pub use session::AcpSession;

/// Deterministic secret name holding an ACP agent's JSON-encoded environment map.
pub fn agent_env_secret_name(agent_id: &str) -> SecretName {
    derived_id_secret_name("ACP_AGENT", agent_id, "ENV")
}

/// Read an ACP agent's environment map from [`SecretsManager`].
///
/// Fails loudly if the secret store cannot be read or contains malformed JSON;
/// never silently falls back to an empty map on error.
pub async fn load_agent_env(secrets: &SecretsManager, agent_id: &str) -> Result<BTreeMap<String, String>, String> {
    let raw = secrets
        .get(&SecretScope::Global, &agent_env_secret_name(agent_id))
        .await
        .map_err(|error| format!("failed to read ACP agent `{agent_id}` env secret: {error}"))?;
    let Some(raw) = raw else {
        return Ok(BTreeMap::new());
    };
    serde_json::from_str::<BTreeMap<String, String>>(&raw)
        .map_err(|error| format!("corrupted ACP agent `{agent_id}` env secret JSON: {error}"))
}

/// Persist an ACP agent's environment map into [`SecretsManager`].
/// An empty map removes the secret entry.
pub async fn save_agent_env(
    secrets: &SecretsManager,
    agent_id: &str,
    env: &BTreeMap<String, String>,
) -> Result<(), String> {
    let name = agent_env_secret_name(agent_id);
    if env.is_empty() {
        secrets
            .delete(&SecretScope::Global, &name)
            .await
            .map_err(|error| format!("failed to delete ACP agent `{agent_id}` env secret: {error}"))?;
        return Ok(());
    }
    let encoded =
        serde_json::to_string(env).map_err(|error| format!("failed to encode ACP agent `{agent_id}` env: {error}"))?;
    secrets
        .set(&SecretScope::Global, &name, &encoded)
        .await
        .map_err(|error| format!("failed to save ACP agent `{agent_id}` env secret: {error}"))
}

/// Delete an ACP agent's environment map from [`SecretsManager`].
pub async fn delete_agent_env(secrets: &SecretsManager, agent_id: &str) -> Result<(), String> {
    secrets
        .delete(&SecretScope::Global, &agent_env_secret_name(agent_id))
        .await
        .map_err(|error| format!("failed to delete ACP agent `{agent_id}` env secret: {error}"))?;
    Ok(())
}

/// One-time idempotent migration from plaintext `acp_agents.env_json` in SQLite
/// into [`SecretsManager`].
///
/// Writes to the secret store first and resets `env_json` to `{}` only after
/// the secret write succeeds. Touches neither the secret store nor writes to
/// SQLite when all rows already have an empty `env_json`.
pub async fn migrate_plaintext_env(db: &Db, secrets: &SecretsManager) -> Result<(), String> {
    use crate::db::sea::ops::acp_agent::{self as acp_agent_ops, AcpAgentChangeset};

    // pool-read-before-write: SecretsManager file/keyring I/O must not run under a SQLite write lock;
    // the follow-up write transaction only clears env_json after the encrypted write succeeds.
    let rows = acp_agent_ops::list(db)
        .await
        .map_err(|error| format!("failed to list ACP agents for env migration: {error}"))?;

    let mut migrated = 0usize;
    for row in rows {
        if row.env_json.0.is_empty() {
            continue;
        }
        let name = agent_env_secret_name(&row.id);
        let existing = secrets
            .get(&SecretScope::Global, &name)
            .await
            .map_err(|error| format!("failed to inspect ACP agent `{}` env secret: {error}", row.id))?;
        if existing.is_none() {
            save_agent_env(secrets, &row.id, &row.env_json.0).await?;
        }

        let agent_id = row.id.clone();
        let updated_at = row.updated_at;
        db.write(async |tx| {
            acp_agent_ops::update(
                tx,
                &agent_id,
                AcpAgentChangeset {
                    name: None,
                    command: None,
                    args: None,
                    env: Some(BTreeMap::new()),
                    registry_id: None,
                    enabled: None,
                    is_default: None,
                    sort_order: None,
                    now: updated_at,
                },
            )
            .await
        })
        .await
        .map_err(|error| format!("failed to clear plaintext ACP env for `{}`: {error}", row.id))?;
        migrated += 1;
    }

    if migrated > 0 {
        tracing::info!(migrated, "migrated legacy ACP agent env into encrypted secrets vault");
    }
    Ok(())
}

/// The sessions running right now.
///
/// In memory, and deliberately not persisted. A session is a child process: when
/// this app exits, the adapter goes with it, and the `sessionId` it handed out
/// means nothing to the next one. Reopening a conversation after a restart would
/// need `session/load` — which the adapter does support — and that is the step
/// that earns a table to keep the id in. Until then the honest model is that a
/// hosted session lasts as long as the app does, while its transcript is an
/// ordinary conversation that outlives it.
#[derive(Default)]
pub struct AcpRegistry {
    /// Keyed by conversation, which is what every caller has: the id in the
    /// sidebar, in the approval card, in the IPC command.
    sessions: Mutex<HashMap<String, Arc<AcpSession>>>,
    /// Active interactive PTY login sessions for ACP `type: "terminal"` auth.
    pub terminal_auth: Arc<terminal_auth::AcpTerminalAuthRegistry>,
    /// Sends that have been asked for and have no turn yet, by conversation.
    ///
    /// A send spends a while before there is any turn a stop could reach:
    /// preparing `@` references, and — after a restart — reopening the
    /// session, which recites the whole history and was measured at ~37 s on a
    /// large one. A stop pressed in that window found no session, or one with
    /// no turn, and answered success; the prompt then went out anyway and ran
    /// to the end. This is what a stop can reach instead: the token becomes
    /// the turn's own, and a turn whose token is already cancelled is written
    /// up as stopped without its prompt ever being sent.
    starting: Mutex<HashMap<String, (u64, tokio_util::sync::CancellationToken)>>,
    next_start: std::sync::atomic::AtomicU64,
}

/// A send in progress, from the moment it was asked for. Dropping it is what
/// says the send has ended one way or the other.
pub struct PendingSend {
    registry: Arc<AcpRegistry>,
    conversation_id: String,
    generation: u64,
    token: tokio_util::sync::CancellationToken,
}

impl PendingSend {
    /// What the turn is to be cancelled through. Already cancelled if a stop
    /// arrived before the turn existed.
    pub fn token(&self) -> tokio_util::sync::CancellationToken {
        self.token.clone()
    }
}

impl Drop for PendingSend {
    fn drop(&mut self) {
        let mut starting = self.registry.starting.lock().unwrap_or_else(|e| e.into_inner());
        // Only its own entry: a later send on the same conversation may have
        // replaced it, and that one is still waiting.
        if starting
            .get(&self.conversation_id)
            .is_some_and(|(generation, _)| *generation == self.generation)
        {
            starting.remove(&self.conversation_id);
        }
    }
}

impl AcpRegistry {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn get(&self, conversation_id: &str) -> Option<Arc<AcpSession>> {
        self.lock().get(conversation_id).cloned()
    }

    /// Register a freshly opened session, and say which one won.
    ///
    /// Two callers can reach [`reopen_session`] for the same dormant
    /// conversation at once — two clients, or a window and a phone — and both
    /// will pass the "is there a live one?" check before either has registered
    /// anything. A plain insert lets the second overwrite the first, and the
    /// displaced session is then a running adapter that nothing holds a handle
    /// to: `close` cannot find it, `close_all` cannot find it, and it outlives
    /// the app.
    ///
    /// So the decision is made here, under the lock, and the loser is handed
    /// back to be closed rather than dropped. `Arc` going out of scope is not
    /// enough — the child belongs to a spawned task, which keeps running.
    ///
    /// Returns `(the registered session, the one to close)`.
    #[must_use = "the losing session owns a live adapter and has to be closed"]
    pub fn adopt(&self, session: Arc<AcpSession>) -> (Arc<AcpSession>, Option<Arc<AcpSession>>) {
        let mut map = self.lock();
        match map.get(&session.conversation_id) {
            // Somebody got there first and theirs still works. Keep it, so that
            // every later `cancel` and `close` names the process that is
            // actually serving this conversation.
            Some(live) if live.is_alive() => {
                let winner = live.clone();
                (winner, Some(session))
            }
            _ => {
                let displaced = map.insert(session.conversation_id.clone(), session.clone());
                // A dead one, if there was anything. Still worth closing: dead
                // to us means the pipe ended, which does not by itself mean the
                // process has been reaped.
                (session, displaced)
            }
        }
    }

    /// Everything the registry is holding, dead or alive.
    ///
    /// For shutting things down, where a dead entry is still worth closing —
    /// the pipe ending does not mean the process was reaped.
    pub fn conversations(&self) -> Vec<String> {
        self.lock().keys().cloned().collect()
    }

    /// The ones that could still answer.
    ///
    /// What a caller asking "is this session running" means. A session stays in
    /// the map after its adapter dies — nothing removes it until somebody calls
    /// `close` — so the unfiltered list reports an adapter that exited half an
    /// hour ago as live, and the composer offers knobs for a session that
    /// cannot take them.
    pub fn live_conversations(&self) -> Vec<String> {
        self.lock()
            .iter()
            .filter(|(_, session)| session.is_alive())
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// Take a session out and shut it down. Absent is success: closing twice is
    /// what a window and an app exit racing looks like.
    pub async fn close(&self, conversation_id: &str) {
        let session = self.lock().remove(conversation_id);
        if let Some(session) = session {
            session.close().await;
        }
    }

    /// Close whichever of these conversations has a session, for a caller
    /// holding a whole subtree.
    ///
    /// Deleting a conversation is the case: the rows go, and without this the
    /// adapter that was serving them keeps running with nothing left to serve
    /// and no way for anyone to reach it again.
    pub async fn close_each(&self, conversation_ids: &[String]) {
        for id in conversation_ids {
            self.close(id).await;
        }
    }

    /// Shut everything down, for app exit.
    ///
    /// Worth calling even though every child is `kill_on_drop`: that only fires
    /// if the value is actually dropped, and a process leaving through
    /// `std::process::exit` runs no destructors. Without this a few node
    /// processes outlive the app that started them.
    pub async fn close_all(&self) {
        self.terminal_auth.stop_all();
        let sessions: Vec<_> = self.lock().drain().map(|(_, s)| s).collect();
        for session in sessions {
            session.close().await;
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<AcpSession>>> {
        self.sessions.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Register a send before anything slow happens, so a stop can reach it.
    /// See [`AcpRegistry::starting`].
    pub fn begin_send(self: &Arc<Self>, conversation_id: &str) -> PendingSend {
        let generation = self.next_start.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let token = tokio_util::sync::CancellationToken::new();
        self.starting
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(conversation_id.to_string(), (generation, token.clone()));
        PendingSend {
            registry: Arc::clone(self),
            conversation_id: conversation_id.to_string(),
            generation,
            token,
        }
    }

    /// Stop whatever is running in a conversation: a send still on its way to
    /// becoming a turn, and the turn itself. Either may be absent, and both
    /// being absent is success — the turn this was meant to stop has ended.
    pub async fn stop(&self, conversation_id: &str) {
        if let Some((_, token)) = self
            .starting
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(conversation_id)
        {
            token.cancel();
        }
        if let Some(session) = self.get(conversation_id) {
            session.cancel().await;
        }
    }
}

/// One configured ACP agent profile (built-in or user-defined).
///
/// Not bundled: each agent binary (`agy`, `npx @agentclientprotocol/claude-agent-acp`,
/// etc.) lives on the user's machine and manages its own sign-in and runtime.
#[derive(Debug, Clone)]
pub struct AcpAgentProfile {
    pub id: String,
    pub name: String,
    pub builtin_kind: Option<AcpBuiltinKind>,
    pub command: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub registry_id: Option<String>,
    pub enabled: bool,
    pub is_default: bool,
    pub sort_order: i32,
    pub created_at: i64,
    pub updated_at: i64,
}

impl From<acp_agent::Model> for AcpAgentProfile {
    fn from(model: acp_agent::Model) -> Self {
        Self {
            id: model.id,
            name: model.name,
            builtin_kind: model.builtin_kind,
            command: model.command,
            args: model.args_json.0,
            env: model.env_json.0,
            registry_id: model.registry_id,
            enabled: model.enabled.get(),
            is_default: model.is_default.get(),
            sort_order: model.sort_order,
            created_at: model.created_at,
            updated_at: model.updated_at,
        }
    }
}

/// The default Claude Code ACP adapter package.
///
/// Renamed from `@zed-industries/claude-code-acp`, which is deprecated on npm
/// and stopped at 0.16.2 — a version that announces a tool call twice from its
/// two sources instead of revising the first. The successor deduplicates
/// (`emittedToolCalls`), and is where updates now go.
pub const ADAPTER_PACKAGE: &str = "@agentclientprotocol/claude-agent-acp@0.84.0";

impl Default for AcpAgentProfile {
    fn default() -> Self {
        Self {
            id: crate::db::sea::ops::acp_agent::BUILTIN_CLAUDE_CODE_ID.into(),
            name: "Claude Code".into(),
            builtin_kind: Some(AcpBuiltinKind::ClaudeCode),
            command: "npx".into(),
            args: vec!["-y".into(), ADAPTER_PACKAGE.into()],
            env: BTreeMap::new(),
            registry_id: Some("claude-acp".into()),
            enabled: true,
            is_default: true,
            sort_order: 0,
            created_at: 0,
            updated_at: 0,
        }
    }
}

impl AcpAgentProfile {
    pub fn is_claude_code(&self) -> bool {
        self.builtin_kind == Some(AcpBuiltinKind::ClaudeCode)
    }

    pub fn default_model_label(&self) -> String {
        if self.is_claude_code() {
            "claude-code".into()
        } else {
            self.id.clone()
        }
    }

    async fn hydrate_row(secrets: &SecretsManager, row: acp_agent::Model) -> Result<Self, String> {
        let env = load_agent_env(secrets, &row.id).await?;
        let mut profile = Self::from(row);
        profile.env = env;
        Ok(profile)
    }

    pub async fn load_all(db: &Db, secrets: &SecretsManager) -> Result<Vec<Self>, String> {
        let rows = crate::db::sea::ops::acp_agent::list(db)
            .await
            .map_err(|e| format!("failed to list ACP agents: {e}"))?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            out.push(Self::hydrate_row(secrets, row).await?);
        }
        Ok(out)
    }

    pub async fn load_by_id(db: &Db, secrets: &SecretsManager, id: &str) -> Result<Self, String> {
        let row = crate::db::sea::ops::acp_agent::get(db, id)
            .await
            .map_err(|e| format!("failed to read ACP agent `{id}`: {e}"))?
            .ok_or_else(|| format!("ACP agent `{id}` does not exist"))?;
        Self::hydrate_row(secrets, row).await
    }

    pub async fn load_default(db: &Db, secrets: &SecretsManager) -> Result<Self, String> {
        let row = crate::db::sea::ops::acp_agent::get_default(db)
            .await
            .map_err(|e| format!("failed to read default ACP agent: {e}"))?
            .ok_or_else(|| "no ACP agent is configured".to_string())?;
        Self::hydrate_row(secrets, row).await
    }

    pub async fn resolve(db: &Db, secrets: &SecretsManager, agent_id: Option<&str>) -> Result<Self, String> {
        match agent_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(id) => Self::load_by_id(db, secrets, id).await,
            None => Self::load_default(db, secrets).await,
        }
    }
}

/// Write down what a session opened as, so the next run can pick it up.
async fn remember_session(services: &crate::services::Services, session: &AcpSession) {
    let written = services
        .db
        .write(async |tx| {
            crate::db::sea::ops::acp_session::upsert(
                tx,
                &session.conversation_id,
                &session.agent_id,
                Some(&session.acp_session_id),
                &session.cwd,
                crate::util::now_ms(),
            )
            .await
        })
        .await;
    if let Err(e) = written {
        tracing::warn!(error = %e, "could not record which agent session this conversation is");
    }
}

/// Open a new hosted session, and give it a conversation.
///
/// The adapter starts *first*. A conversation whose adapter never came up is a
/// row in the sidebar that can never be opened, and the usual reason for
/// failure — the command is not installed — is one every attempt would repeat.
pub async fn open_session(
    services: &crate::services::Services,
    cwd: &str,
    agent_id: Option<&str>,
) -> Result<String, String> {
    open_session_as(
        services,
        SessionOpening {
            cwd,
            agent_id,
            project: ProjectChoice::ByPath,
            title: None,
        },
    )
    .await
}

/// Which project a new hosted conversation is filed under.
pub enum ProjectChoice<'a> {
    /// The project whose path is the session's directory, if there is one.
    ByPath,
    /// This one, or none — for a session opened somewhere that is not a
    /// project's own path but belongs to one: an agent board card's worktree.
    Explicit(Option<&'a str>),
}

/// What a new hosted conversation is opened with.
pub struct SessionOpening<'a> {
    pub cwd: &'a str,
    /// Which configured ACP agent profile to start (`None` uses the default).
    pub agent_id: Option<&'a str>,
    pub project: ProjectChoice<'a>,
    /// The conversation's title; `None` names it after the agent and directory.
    pub title: Option<&'a str>,
}

/// `open_session` with the agent, project and title specified explicitly.
pub async fn open_session_as(
    services: &crate::services::Services,
    opening: SessionOpening<'_>,
) -> Result<String, String> {
    let SessionOpening {
        cwd,
        agent_id,
        project,
        title,
    } = opening;
    let profile = AcpAgentProfile::resolve(&services.db, &services.secrets, agent_id).await?;
    if !profile.enabled {
        return Err(format!("ACP agent `{}` is disabled", profile.name));
    }
    let conversation_id = uuid::Uuid::new_v4().to_string();

    let project_id = match project {
        ProjectChoice::ByPath => crate::db::sea::ops::project::find_by_path(&services.db, cwd)
            .await
            .map_err(|e| e.to_string())?
            .map(|p| p.id),
        ProjectChoice::Explicit(id) => id.map(str::to_owned),
    };

    let session = AcpSession::open(
        services.clone(),
        &profile,
        conversation_id.clone(),
        cwd.to_string(),
        project_id.as_deref(),
    )
    .await?;

    if let Err(e) =
        write_conversation_row(services, &conversation_id, &profile, cwd, project_id.as_deref(), title).await
    {
        session.close().await;
        return Err(e);
    }
    let (session, loser) = services.acp.adopt(session);
    if let Some(loser) = loser {
        loser.close().await;
    }
    remember_session(services, &session).await;

    let _ = services.events.emit_conversation_updated(&conversation_id);
    Ok(conversation_id)
}

/// Bring a conversation from an earlier run back to life.
pub async fn reopen_session(
    services: &crate::services::Services,
    conversation_id: &str,
) -> Result<std::sync::Arc<AcpSession>, String> {
    if let Some(existing) = services.acp.get(conversation_id)
        && existing.is_alive()
    {
        return Ok(existing);
    }

    let (agent_id, cwd, resume, transcript_above) = services
        .db
        .read(async |tx| {
            let Some(row) = crate::db::sea::ops::acp_session::get(tx, conversation_id)
                .await?
                .filter(|row| !row.cwd.trim().is_empty())
            else {
                return Ok(Err(
                    "this conversation has no recorded working directory; start a new session".to_string(),
                ));
            };
            let has_messages = crate::db::sea::ops::conversation::get(tx, conversation_id)
                .await
                .ok()
                .flatten()
                .and_then(|c| c.head_message_id)
                .is_some();
            Ok::<_, crate::db::sea::DbErr>(Ok((row.agent_id, row.cwd, row.acp_session_id, has_messages)))
        })
        .await
        .map_err(|e| e.to_string())??;

    let profile = AcpAgentProfile::load_by_id(&services.db, &services.secrets, &agent_id).await?;
    let session = AcpSession::reopen(
        services.clone(),
        &profile,
        conversation_id.to_string(),
        cwd,
        resume,
        transcript_above,
    )
    .await?;

    let (session, loser) = services.acp.adopt(session);
    if let Some(loser) = loser {
        loser.close().await;
    }
    remember_session(services, &session).await;
    Ok(session)
}

/// The sidebar row for a hosted session.
async fn write_conversation_row(
    services: &crate::services::Services,
    conversation_id: &str,
    profile: &AcpAgentProfile,
    cwd: &str,
    project_id: Option<&str>,
    title: Option<&str>,
) -> Result<(), String> {
    let now = crate::util::now_ms();
    let title = title.map_or_else(|| title_for(&profile.name, cwd), str::to_owned);
    services
        .db
        .write(async |tx| {
            let assistant_id = crate::db::sea::ops::assistant::get_default(tx)
                .await
                .ok()
                .flatten()
                .map(|a| a.id);
            crate::db::sea::ops::conversation::insert(
                tx,
                crate::db::entity::conversation::Model {
                    title: Some(title),
                    assistant_id,
                    project_id: project_id.map(str::to_owned),
                    agent_kind: Some(AGENT_KIND.to_string()),
                    ..crate::db::sea::ops::conversation::new_row(conversation_id, now)
                },
            )
            .await?;
            crate::db::sea::ops::acp_session::upsert(tx, conversation_id, &profile.id, None, cwd, now).await
        })
        .await
        .map_err(|e| e.to_string())
}

/// What `conversations.agent_kind` says for any hosted ACP session. Which
/// specific profile (`claude_code`, `antigravity`, custom) backs it lives in
/// `acp_sessions.agent_id`.
pub const AGENT_KIND: &str = "acp";

/// Probe an ACP agent profile's handshake, capabilities, and auth methods.
pub async fn check_adapter(profile: &AcpAgentProfile) -> Result<auth::AgentProbeReport, String> {
    auth::probe_agent(profile).await
}

pub(crate) fn title_for(agent_name: &str, cwd: &str) -> String {
    let leaf = cwd.rsplit(['/', '\\']).find(|s| !s.is_empty()).unwrap_or("(unknown)");
    format!("{agent_name} · {leaf}")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stop pressed while a send is still reopening its session reaches the
    /// send, with no session in the registry at all — the case that used to
    /// answer success and let the prompt go out anyway.
    #[tokio::test]
    async fn a_stop_reaches_a_send_that_has_no_turn_yet() {
        let registry = AcpRegistry::new();
        let pending = registry.begin_send("c1");
        registry.stop("c1").await;
        assert!(pending.token().is_cancelled());

        // And a later send starts clean once the first has ended.
        drop(pending);
        let next = registry.begin_send("c1");
        assert!(!next.token().is_cancelled());
    }

    /// An earlier send ending must not unregister a later one still waiting —
    /// that would leave the later one unreachable by stop again.
    #[tokio::test]
    async fn an_earlier_send_ending_leaves_the_later_one_reachable() {
        let registry = AcpRegistry::new();
        let first = registry.begin_send("c1");
        let second = registry.begin_send("c1");
        drop(first);
        registry.stop("c1").await;
        assert!(second.token().is_cancelled());
    }

    /// The directory a session is about is the useful half of its name, and it
    /// has to survive both separators — a Windows path reaches this with
    /// backslashes and a trailing one is ordinary.
    /// A session opened in a board card's worktree is filed under the card's
    /// project and carries the card's title; its directory names neither — a
    /// worktree path is no project's path, and its leaf is a short id.
    #[tokio::test]
    async fn a_said_project_and_title_reach_the_row() {
        let dir = tempfile::tempdir().unwrap();
        let services = crate::services::bare_services(dir.path()).await;
        crate::db::sea::execute_for_tests(
            &services.db,
            "INSERT INTO projects (id, name, path, created_at, updated_at) VALUES ('p', 'repo', '/r', 1, 1)",
        )
        .await
        .unwrap();

        let profile = AcpAgentProfile::default();
        write_conversation_row(
            &services,
            "said",
            &profile,
            "/r.worktrees/a1b2c3d4",
            Some("p"),
            Some("fix the login loop"),
        )
        .await
        .unwrap();
        write_conversation_row(&services, "derived", &profile, "/r", None, None)
            .await
            .unwrap();

        let said = crate::db::sea::ops::conversation::get(&services.db, "said")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (said.project_id.as_deref(), said.title.as_deref()),
            (Some("p"), Some("fix the login loop"))
        );
        let cwd = crate::db::sea::ops::acp_session::get(&services.db, "said")
            .await
            .unwrap()
            .unwrap()
            .cwd;
        assert_eq!(cwd, "/r.worktrees/a1b2c3d4", "the session works where it was opened");

        let derived = crate::db::sea::ops::conversation::get(&services.db, "derived")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(derived.title.as_deref(), Some("Claude Code · r"));
    }

    #[test]
    fn a_title_names_the_agent_and_directory() {
        assert_eq!(
            title_for("Claude Code", r"C:\Users\me\Code\meridian"),
            "Claude Code · meridian"
        );
        assert_eq!(
            title_for("Antigravity", "/home/me/code/meridian/"),
            "Antigravity · meridian"
        );
        assert_eq!(title_for("Claude Code", ""), "Claude Code · (unknown)");
    }

    #[test]
    fn the_default_profile_does_not_stop_on_an_install_prompt() {
        let default = AcpAgentProfile::default();
        assert_eq!(default.command, "npx");
        assert!(default.args.contains(&"-y".to_string()));
    }

    #[tokio::test]
    async fn seeded_profiles_include_claude_code_and_antigravity() {
        let dir = tempfile::tempdir().unwrap();
        let secrets = SecretsManager::new_with_keyring_store(
            dir.path().to_path_buf(),
            Arc::new(crate::keyring::test_support::MockKeyringStore::new()),
        );
        let db = crate::db::sea::sea_test_db().await;
        let all = AcpAgentProfile::load_all(&db, &secrets).await.unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].id, "claude_code");
        assert_eq!(all[1].id, "antigravity");
        assert_eq!(all[1].command, "agy");
        assert_eq!(all[1].args, vec!["acp", "--process-per-session"]);
    }

    #[tokio::test]
    async fn legacy_plaintext_acp_env_migrates_to_secrets_and_corrupted_json_fails() {
        let dir = tempfile::tempdir().unwrap();
        let secrets = SecretsManager::new_with_keyring_store(
            dir.path().to_path_buf(),
            Arc::new(crate::keyring::test_support::MockKeyringStore::new()),
        );
        let db = crate::db::sea::sea_test_db().await;
        let legacy_env = BTreeMap::from([("ANTHROPIC_API_KEY".into(), "sk-ant-legacy".into())]);
        db.write(async |tx| {
            crate::db::sea::ops::acp_agent::insert(
                tx,
                crate::db::sea::ops::acp_agent::AcpAgentInsert {
                    id: "custom-acp",
                    name: "Custom ACP",
                    builtin_kind: None,
                    command: "demo",
                    args: vec![],
                    env: legacy_env.clone(),
                    registry_id: None,
                    enabled: true,
                    is_default: false,
                    now: 42,
                },
            )
            .await
        })
        .await
        .unwrap();

        migrate_plaintext_env(&db, &secrets).await.unwrap();

        let raw = crate::db::sea::ops::acp_agent::get(&db, "custom-acp")
            .await
            .unwrap()
            .unwrap();
        assert!(
            raw.env_json.0.is_empty(),
            "SQLite env_json must be cleared after migration"
        );
        assert_eq!(raw.updated_at, 42, "migration must preserve updated_at");

        let hydrated = AcpAgentProfile::load_by_id(&db, &secrets, "custom-acp").await.unwrap();
        assert_eq!(hydrated.env, legacy_env);

        // Corrupted JSON in secrets must fail loudly rather than defaulting to {}.
        secrets
            .set(&SecretScope::Global, &agent_env_secret_name("custom-acp"), "{not-json")
            .await
            .unwrap();
        let err = AcpAgentProfile::load_by_id(&db, &secrets, "custom-acp")
            .await
            .expect_err("corrupted ACP env JSON must fail");
        assert!(err.contains("custom-acp"), "{err}");
    }
}
