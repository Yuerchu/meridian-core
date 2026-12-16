//! Bringing in a Claude Code session that started somewhere else.
//!
//! The other half of [`super::session`]'s replay rule. Reopening a conversation
//! this app already has the rows for throws the recital away; a session started
//! in a terminal has no rows here at all, so the recital is the only transcript
//! there is and gets written down.
//!
//! **It is not necessarily the whole session** — above 5 MiB the SDK recites
//! only what follows the last compaction, and says so nowhere. See
//! [`CONTINUATION_PREFIX`], which is the one thread this hangs by.
//!
//! Three operations, and the middle one is the only one that talks to a model's
//! worth of data:
//!
//! - [`discover`] asks an adapter what sessions exist on this machine and marks
//!   the ones a conversation here already owns.
//! - [`import`] loads one, turns the recital into rows, and writes the whole
//!   conversation in a single transaction.
//! - [`attach`] points an existing conversation at a session without writing
//!   anything else, which is how a conversation from before `acp_sessions`
//!   existed gets its id back.
//!
//! **Importing takes the session over rather than copying it.** `session/load`
//! resumes the real thing, so every later turn in Meridian appends to the same
//! transcript on disk and `claude --resume` would see them. That is the point —
//! the sessions are meant to move here — but it also means importing one that a
//! terminal still has open leaves two processes appending to one file. Nothing
//! enforces that; the list shows `updatedAt` so a session touched a moment ago
//! is visible as such.

use std::sync::Arc;

use crate::agent::tool_calls::serialize_tool_calls_openai;
use crate::db::entity::message as message_entity;
use crate::db::models::turn::TurnStatus;
use crate::db::sea::DbErr;
use crate::db::sea::cap::WriteTx;
use crate::db::sea::ops as sea_ops;
use crate::events::ToolOutcome;
use crate::provider;
use crate::services::Services;
use crate::turn::TurnOrigin;
use crate::util::now_ms;

use super::mapping::{Effect, PlanItem, SessionNoticeRecord};
use super::peer::{Handler, Peer};
use super::process::AdapterProcess;
use super::session::Recital;
use super::{AcpAgentProfile, AcpSession, protocol};

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Decode `%XX` UTF-8 percent-encoded runs while leaving malformed `%` sequences
/// intact. Antigravity App sessions on Windows report paths such as
/// `/c%3A/Users/...` or `%20`-encoded folder names.
fn percent_decode_utf8(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| input.to_string())
}

/// Normalize agent-reported session working directories.
///
/// Some ACP servers on Windows (measured on `agy acp` and `agy acp
/// --app-data-dir antigravity`) report URI-style or percent-encoded paths
/// (`/C:/Users/...`, `/c%3A/Users/...`, `file:///c%3A/...`), which
/// `std::path::Path::is_dir` rejects on Windows.
pub(crate) fn normalize_agent_cwd(raw: &str) -> String {
    let stripped = raw.trim().strip_prefix("file://").unwrap_or(raw.trim());
    let decoded = percent_decode_utf8(stripped);
    let bytes = decoded.as_bytes();
    if bytes.len() >= 3 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() && bytes[2] == b':' {
        let mut s = decoded[1..].to_string();
        if let Some(first) = s.get_mut(0..1) {
            first.make_ascii_uppercase();
        }
        s
    } else if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let mut s = decoded;
        if let Some(first) = s.get_mut(0..1) {
            first.make_ascii_uppercase();
        }
        s
    } else {
        decoded
    }
}

fn is_windows_drive_path(path: &str) -> bool {
    let b = path.as_bytes();
    b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

fn normalize_for_cwd_match(raw: &str) -> String {
    let agent = normalize_agent_cwd(raw);
    if is_windows_drive_path(&agent) {
        agent.replace('\\', "/").trim_end_matches('/').to_ascii_lowercase()
    } else {
        sea_ops::project::normalize_path(&agent)
    }
}

/// Client-side directory filter for `discover`, because some ACP servers (e.g.
/// `agy acp --app-data-dir antigravity`) ignore the optional `cwd` filter in
/// `session/list`. Matches the directory itself, nested subdirectories, and
/// Meridian's sibling `<repo>.worktrees/` directory.
pub(crate) fn cwd_matches_filter(session_cwd: &str, filter_cwd: &str) -> bool {
    let session = normalize_for_cwd_match(session_cwd);
    let filter = normalize_for_cwd_match(filter_cwd);
    if filter.is_empty() {
        return true;
    }
    session == filter
        || session
            .strip_prefix(&filter)
            .is_some_and(|rest| rest.starts_with('/') || rest.starts_with(".worktrees/"))
}

/// How long the adapter has to come up and answer `session/list`.
///
/// The same generosity [`super::check_adapter`] needs and for the same reason:
/// the default command is `npx -y`, and the first run on a machine downloads the
/// package before anything is said.
const LIST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// A bound on how many pages this client will follow.
///
/// `claude-agent-acp` answers with everything at once and never sets a cursor,
/// so this exists for an agent that does — and to stop one that answers with the
/// same cursor for ever from spinning here.
const MAX_PAGES: usize = 20;

/// One session the agent knows about, plus what this app has already done with
/// it.
///
/// This is a core-domain value. The application shell owns the public IPC
/// spelling and maps every field explicitly.
#[derive(Debug, Clone)]
pub struct DiscoveredSession {
    pub session_id: String,
    pub cwd: String,
    pub title: Option<String>,
    /// ISO 8601, as the agent spelled it.
    pub updated_at: Option<String>,
    /// The conversation that already resumes this session, if there is one.
    ///
    /// **Marked rather than filtered out.** The adapter cannot be asked to
    /// exclude them — the SDK's `includeProgrammatic` defaults to true and
    /// `session/list` does not forward it, so every session Meridian itself
    /// started comes back in this list. And hiding them would make "where did
    /// my session go" a question with no answer on screen.
    pub owned_by: Option<String>,
}

/// Ask an adapter what sessions exist, and say which are already spoken for.
///
/// A short-lived process, exactly like [`super::check_adapter`]: no session is
/// opened, because listing is a question about the disk rather than about a
/// conversation.
pub async fn discover(
    services: &Services,
    agent_id: Option<&str>,
    cwd: Option<&str>,
) -> Result<Vec<DiscoveredSession>, String> {
    let profile = AcpAgentProfile::resolve(&services.db, &services.secrets, agent_id).await?;
    let listed = list_sessions(services, &profile, cwd).await?;

    let owners = sea_ops::acp_session::owners(&services.db, &profile.id)
        .await
        .map_err(|e| e.to_string())?;

    Ok(listed
        .into_iter()
        .map(|info| DiscoveredSession {
            owned_by: owned_by(&owners, &info.session_id),
            session_id: info.session_id,
            cwd: normalize_agent_cwd(&info.cwd),
            title: info.title,
            updated_at: info.updated_at,
        })
        .filter(|session| cwd.is_none_or(|filter| cwd_matches_filter(&session.cwd, filter)))
        .collect())
}

/// Which conversation, if any, holds a listed session.
///
/// **Matched against the id as listed**, while what `acp_sessions` stores is
/// the id the *resume answered with* — the two are the same in
/// `claude-agent-acp` today (its resume branch hands back the id it was given)
/// and the protocol does not promise it. If they ever diverge the failure is
/// silent in a nasty way: no row would ever look owned, the same session could
/// be imported over and over, and the UNIQUE index would not catch it because
/// each row would name a different id. There is nowhere to keep both without a
/// second column, so [`import`] logs the divergence instead — that log is the
/// only warning this would give.
fn owned_by(owners: &[(String, String)], session_id: &str) -> Option<String> {
    owners
        .iter()
        .find(|(session, _)| session == session_id)
        .map(|(_, conversation)| conversation.clone())
}

/// The raw list, straight off an adapter started for the purpose.
async fn list_sessions(
    services: &Services,
    profile: &AcpAgentProfile,
    cwd: Option<&str>,
) -> Result<Vec<protocol::SessionInfo>, String> {
    struct Deaf;

    #[async_trait::async_trait]
    impl Handler for Deaf {
        async fn notification(&self, _method: String, _params: serde_json::Value) {}

        async fn request(&self, method: String, _params: serde_json::Value) -> Result<serde_json::Value, String> {
            Err(format!("`{method}` arrived while listing sessions"))
        }
    }

    let process = AdapterProcess::spawn_with_env(&profile.command, &profile.args, &profile.env).await?;
    let peer = Peer::start(process, Arc::new(Deaf) as Arc<dyn Handler>);

    let outcome = tokio::time::timeout(LIST_TIMEOUT, gather(services, profile, &peer, cwd)).await;
    peer.stop().await;
    match outcome {
        Ok(result) => result,
        Err(_) => Err(format!(
            "`{}` did not answer within {}s",
            profile.command,
            LIST_TIMEOUT.as_secs()
        )),
    }
}

async fn gather(
    services: &Services,
    profile: &AcpAgentProfile,
    peer: &Arc<Peer>,
    cwd: Option<&str>,
) -> Result<Vec<protocol::SessionInfo>, String> {
    let allow_terminal = super::process::supports_safe_terminal_auth(&profile.command, &profile.args);
    let init = peer
        .request(
            "initialize",
            serde_json::to_value(protocol::InitializeParams {
                protocol_version: protocol::PROTOCOL_VERSION,
                client_capabilities: protocol::ClientCapabilities::with_terminal_auth(allow_terminal),
                client_info: protocol::Implementation {
                    name: "meridian".into(),
                    title: Some("Meridian".into()),
                    version: env!("CARGO_PKG_VERSION").into(),
                },
            })
            .map_err(|e| e.to_string())?,
        )
        .await
        .map_err(|e| e.to_string())?;
    let init: protocol::InitializeResult =
        serde_json::from_value(init).map_err(|e| format!("the adapter's greeting could not be read: {e}"))?;

    if !init.agent_capabilities.lists_sessions() {
        return Err("this adapter cannot list existing sessions".into());
    }

    let mut all = Vec::new();
    let mut cursor = None;
    for _ in 0..MAX_PAGES {
        let params = serde_json::to_value(protocol::ListSessionsParams {
            cwd: cwd.map(str::to_string),
            cursor: cursor.take(),
        })
        .map_err(|e| e.to_string())?;
        let page = match peer.request("session/list", params).await {
            Ok(page) => page,
            Err(e) => {
                if e.is_auth_required() {
                    let event = super::auth::build_auth_required_event(profile, None, &init, allow_terminal);
                    let _ = services.events.emit_acp_auth_required(&event);
                }
                return Err(e.to_string());
            }
        };
        let page: protocol::ListSessionsResult = serde_json::from_value(page).map_err(|e| e.to_string())?;
        all.extend(page.sessions);
        match page.next_cursor {
            Some(next) if !next.is_empty() => cursor = Some(next),
            _ => break,
        }
    }
    tracing::info!(
        agent_id = %profile.id,
        count = all.len(),
        scoped = cwd.is_some(),
        "listed agent sessions"
    );
    Ok(all)
}

#[derive(Debug, Clone)]
pub struct ImportRequest {
    pub agent_id: Option<String>,
    pub session_id: String,
    pub cwd: String,
    pub title: Option<String>,
    pub updated_at: Option<String>,
}

/// What one import produced.
///
/// More than the conversation id because of `truncated`, which is a thing the
/// user has to be told and cannot find out any other way — see
/// [`CONTINUATION_PREFIX`]. Reported at the moment they chose to import,
/// because that is the moment it is actionable.
#[derive(Debug, Clone)]
pub struct ImportedSession {
    pub conversation_id: String,
    /// The agent recited only the part of the session after its last
    /// compaction, so what came back is a tail rather than the whole thing.
    pub truncated: bool,
    pub messages: usize,
}

/// Take a session over: load it, write its transcript, and hand back the
/// conversation it became.
///
/// The conversation id is minted here and nothing is written under it until the
/// recital is complete, so an import either produces a whole conversation or
/// leaves the sidebar exactly as it was.
pub async fn import(services: &Services, listed: &ImportRequest) -> Result<ImportedSession, String> {
    let cwd = normalize_agent_cwd(&listed.cwd);
    if !std::path::Path::new(&cwd).is_dir() {
        return Err(format!("`{cwd}` is not a folder any more"));
    }

    let profile = AcpAgentProfile::resolve(&services.db, &services.secrets, listed.agent_id.as_deref()).await?;

    // pool-read-before-write: fail fast before spawning an adapter process (which takes seconds
    // and must not hold a write lock); the UNIQUE (agent_id, acp_session_id) index enforces
    // ownership atomically inside the final write transaction.
    let owner = sea_ops::acp_session::owners(&services.db, &profile.id)
        .await
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|(session, _)| *session == listed.session_id)
        .map(|(_, conversation)| conversation);
    if let Some(owner) = owner {
        return Err(format!("this session is already open as conversation {owner}"));
    }

    let conversation_id = uuid::Uuid::new_v4().to_string();
    let session = AcpSession::open_for_import(
        services.clone(),
        &profile,
        conversation_id.clone(),
        &cwd,
        &listed.session_id,
    )
    .await?;

    // The id the agent answered with, which on a resume is whichever session it
    // actually recovered rather than the one that was asked for.
    let acp_session_id = session.acp_session_id.clone();
    if acp_session_id != listed.session_id {
        // See `owned_by`: the store keeps this one, the list offers the other,
        // and nothing downstream can tell they were the same session.
        tracing::warn!(
            asked = %listed.session_id,
            recovered = %acp_session_id,
            "the agent resumed a different session than the one requested",
        );
    }
    let model = session.model();
    // **Closed before the recital is taken, not after.** `take_recital` puts
    // the session back to live, and between the two an update arriving late
    // would be handled as though a turn were running — against a conversation
    // whose row does not exist yet, so a `plan` update would write a todo list
    // onto a missing foreign key and a config update would announce knobs for a
    // conversation nobody has heard of. Shutting down first closes the window
    // rather than arguing about how small it is.
    //
    // Nothing further is wanted from the session either way: everything after
    // this goes through the ordinary lazy reopen, so a hosted conversation
    // keeps exactly one way of coming alive.
    session.close().await;
    let recital = session.take_recital();
    let lost = session.dropped_notifications();

    // **A recital that lost part of itself is not imported.** The reader drops
    // notifications when its queue is full and counts them, and a replay is the
    // burstiest traffic this client ever sees. A live turn logs the loss and
    // fails; here nothing has been written yet, so the honest answer is to
    // write nothing and let the user try again. A transcript with an invisible
    // hole in it would be believed.
    if lost > 0 {
        return Err(format!(
            "{lost} update(s) were lost while reading this session, so nothing was imported. Try again."
        ));
    }

    let imported = plan(recital);
    // Reported rather than inferred by whoever reads the transcript later. See
    // [`CONTINUATION_PREFIX`]: what came back is a tail, and the only place
    // that can be said usefully is where somebody just chose to import it.
    let truncated = imported.turns.first().is_some_and(|t| t.question_is_summary);
    let title = listed
        .title
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| super::title_for(&profile.name, &cwd));
    let last_active = listed
        .updated_at
        .as_deref()
        .and_then(parse_iso_ms)
        .unwrap_or_else(now_ms);

    let written = Written {
        conversation_id: conversation_id.clone(),
        agent_id: profile.id.clone(),
        provider_name: profile.name.clone(),
        acp_session_id,
        cwd,
        title,
        model,
        last_active,
        imported,
    };
    // Timed, because a big session is slow twice over and neither is visible
    // from anywhere else: the load is tens of seconds inside the SDK, and the
    // write holds SQLite's one writer for as long as it takes — every other
    // conversation's turn queues behind it.
    let started = std::time::Instant::now();
    let counts = services
        .db
        .write(async |tx| write(tx, &written).await)
        .await
        .map_err(|e| e.to_string())?;

    tracing::info!(
        conversation_id = %conversation_id,
        session_id = %listed.session_id,
        turns = counts.turns,
        messages = counts.messages,
        truncated,
        wrote_ms = started.elapsed().as_millis(),
        "imported an agent session"
    );
    let _ = services.events.emit_conversation_updated(&conversation_id);
    Ok(ImportedSession {
        conversation_id,
        truncated,
        messages: counts.messages,
    })
}

/// Point an existing conversation at a session on disk.
///
/// **Only the id is written.** The transcript is already here and came from that
/// same session, so replaying it would double every row — which is why this
/// never opens an adapter at all: the list is the evidence that the session
/// exists, and the resume happens on the conversation's next message down the
/// path that already exists.
///
/// What it rescues is a conversation from before `acp_sessions` did, which has a
/// directory and no id and therefore starts a blank agent every time.
pub async fn attach(services: &Services, conversation_id: &str, session_id: &str, cwd: &str) -> Result<(), String> {
    // **Held, not checked.** The adapter is shut down at the end of this, which
    // mid-turn means killing an answer somebody is watching arrive. A check
    // would only cover the harmless direction — busy now, finished by the time
    // we look — and leave the one that costs something wide open: idle when
    // asked, a turn started by the composer or the queue during the database
    // round trip below, and `close` cancels it. The lease is the same one a
    // turn takes, so the two cannot both exist.
    let lease = Arc::clone(&services.turns)
        .try_acquire_turn_with(
            conversation_id,
            TurnOrigin::Acp,
            uuid::Uuid::new_v4().to_string(),
            tokio_util::sync::CancellationToken::new(),
        )
        .map_err(|busy| busy.to_string())?;

    // One transaction, because the checks are read-then-write: two clients
    // pointing two conversations at one session would both pass the ownership
    // read and the loser would get the raw
    // `UNIQUE constraint failed: acp_sessions.acp_session_id` — which is the
    // message those checks exist to keep off the screen.
    services
        .db
        .write(async |tx| Ok::<_, DbErr>(repoint(tx, conversation_id, session_id, cwd).await))
        .await
        .map_err(|e| e.to_string())??;

    // Whatever adapter this conversation had is pointing at the old session.
    // Closed rather than reloaded: the next message reopens it lazily against
    // the id just written, which is the one path a hosted conversation has.
    // Still under the lease, so nothing can have started a turn on the session
    // being closed.
    services.acp.close(conversation_id).await;
    drop(lease);
    let _ = services.events.emit_conversation_updated(conversation_id);
    Ok(())
}

/// The database half of [`attach`], and the whole of what it checks.
///
/// Its own function so the refusals can be tested against a real SQLite. They
/// are the point of the operation — writing the id is one line. A refusal is
/// the inner `Err`, a sentence for the user; it writes nothing.
async fn repoint(tx: &WriteTx, conversation_id: &str, session_id: &str, cwd: &str) -> Result<(), String> {
    let row = sea_ops::conversation::get(tx, conversation_id)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "no such conversation".to_string())?;
    // An ordinary conversation has no directory and no agent to resume, and
    // making it hosted by writing a row would leave a transcript no agent has
    // any record of under a header saying it does.
    if row.agent_kind.as_deref() != Some(super::AGENT_KIND) {
        return Err("only a hosted ACP conversation can follow an agent session".to_string());
    }
    let agent_id = sea_ops::acp_session::get(tx, conversation_id)
        .await
        .map_err(|e| e.to_string())?
        .map(|s| s.agent_id)
        .unwrap_or_else(|| sea_ops::acp_agent::BUILTIN_CLAUDE_CODE_ID.to_string());
    let owners = sea_ops::acp_session::owners(tx, &agent_id)
        .await
        .map_err(|e| e.to_string())?;
    if let Some((_, owner)) = owners.iter().find(|(id, _)| id == session_id)
        && owner != conversation_id
    {
        return Err(format!("that session is already open as conversation {owner}"));
    }
    let cwd = normalize_agent_cwd(cwd);
    sea_ops::acp_session::upsert(tx, conversation_id, &agent_id, Some(session_id), &cwd, now_ms())
        .await
        .map_err(|e| e.to_string())
}

// -------------------------------------------------------------- the planning

/// A recital, arranged into the rows it will become.
#[derive(Debug, Default)]
pub(super) struct Imported {
    turns: Vec<ImportedTurn>,
    /// The agent's todo list as the session last left it. Only the final
    /// snapshot: a plan is a state, not a log, and the earlier ones are the
    /// same list part-way done.
    plan: Vec<PlanItem>,
    /// Incidents recited before any turn — the adapter restores typed
    /// history errors on `session/load`, and one can precede the first
    /// question this app gets to see. Filed against no turn.
    session_notices: Vec<SessionNoticeRecord>,
}

/// One question and everything said in answer to it.
#[derive(Debug, Default)]
struct ImportedTurn {
    /// Empty when the recital opens with the agent talking, which happens for a
    /// session whose first message this app cannot see. No row is written for
    /// an empty one.
    question: String,
    /// The "question" is the SDK's own summary of everything before it, not
    /// something a person typed. See [`CONTINUATION_PREFIX`].
    question_is_summary: bool,
    rows: Vec<ImportedRow>,
    /// Incidents recited while this turn was the open one.
    notices: Vec<SessionNoticeRecord>,
}

/// One assistant row: the prose of a single API message, the calls it made, and
/// what they returned.
#[derive(Debug, Default)]
struct ImportedRow {
    /// The `messageId` this row was opened for. `None` until a chunk claims it
    /// — a row can be opened by a tool call, which carries no id.
    message_id: Option<String>,
    text: String,
    reasoning: String,
    calls: Vec<provider::ToolCall>,
    /// `(call_id, output, outcome)`, in the order the calls finished.
    results: Vec<(String, String, ToolOutcome)>,
    /// What the agent said each Edit/Write changed, by call id.
    diffs: std::collections::BTreeMap<String, Vec<crate::events::ToolCallDiff>>,
}

impl ImportedRow {
    fn is_empty(&self) -> bool {
        self.text.trim().is_empty() && self.reasoning.is_empty() && self.calls.is_empty()
    }
}

/// How the Claude Agent SDK opens a transcript it has compacted.
///
/// The one signal available that a recital is a *tail*. Above 5 MiB the SDK
/// replays only what follows the last compaction boundary — a decision taken
/// inside `getSessionMessages` with no flag, no warning and no marker on the
/// wire (`compact_boundary` is a `system` message, and the adapter asks for
/// none). Measured on a 39.7 MB session: 17 of its 199 questions came back.
///
/// So this prefix is what tells a summary from something a person typed, and
/// getting it wrong is not cosmetic — see [`plan`].
const CONTINUATION_PREFIX: &str = "This session is being continued from a previous conversation";

/// Turn what the agent recited into the rows it means.
///
/// **The row boundary comes off the wire where it can, and off the rhythm where
/// it cannot.** ACP's `messageId` is documented as "a change indicates a new
/// message has started", and for an assistant message that is exactly one API
/// response — its prose plus the tool calls it issued — which is the shape a
/// live turn writes a round as.
///
/// It is not enough on its own, twice over. A row opened by a `tool_call`
/// carries no id to compare against, so the prose of the *next* message was
/// landing on it: measured against real transcripts, 82 turns in 2064 came out
/// with their closing sentence sitting before the call it followed and their
/// last row a tool result — which `lib/turns.ts` reads as a turn with no
/// conclusion and draws as `interrupted`, the exact failure the row-per-round
/// shape exists to avoid. And the retired adapter stamps no ids at all, under
/// which every turn collapsed into a single row. So a landed result closes a
/// row here too, the same way `Shared::open_round_if_settled` closes one live.
///
/// Pure, and separately tested, because it is the part most likely to drift
/// when the adapter changes what it recites.
pub(super) fn plan(recital: Vec<Recital>) -> Imported {
    let mut out = Imported::default();
    let mut turn: Option<ImportedTurn> = None;
    // The `messageId` of the question being accumulated. A chunk with the same
    // one continues it; a different one is somebody asking again.
    let mut question_id: Option<String> = None;
    let mut orphan_results = 0usize;

    for effect in recital {
        match effect {
            Effect::UserText { message_id, text } => {
                let continues = turn.as_ref().is_some_and(|t| t.rows.is_empty())
                    && (message_id.is_none() || message_id == question_id);
                if continues {
                    if let Some(open) = turn.as_mut() {
                        open.question.push_str(&text);
                    }
                    continue;
                }
                if let Some(finished) = turn.take() {
                    out.turns.push(finished);
                }
                question_id = message_id;
                turn = Some(ImportedTurn {
                    question_is_summary: text.trim_start().starts_with(CONTINUATION_PREFIX),
                    question: text,
                    rows: Vec::new(),
                    notices: Vec::new(),
                });
            }
            Effect::Text { message_id, text } => {
                row_for(&mut turn, message_id).text.push_str(&text);
            }
            Effect::Reasoning { message_id, text } => {
                row_for(&mut turn, message_id).reasoning.push_str(&text);
            }
            Effect::ToolCall {
                call_id,
                tool_name,
                arguments,
            } => {
                // The adapter announces a call from two sources — once when it
                // knows one is coming and once when the input has streamed —
                // so the same id twice is one call, not two.
                if let Some(row) = call_row(&mut turn, &mut out.turns, &call_id) {
                    fill_in(row, &call_id, &tool_name, &arguments);
                    continue;
                }
                row_for(&mut turn, None).calls.push(provider::ToolCall {
                    id: call_id,
                    name: tool_name,
                    arguments,
                });
            }
            Effect::ToolCallRevised {
                call_id,
                tool_name,
                arguments,
            } => {
                if let Some(row) = call_row(&mut turn, &mut out.turns, &call_id) {
                    fill_in(row, &call_id, &tool_name, &arguments);
                }
            }
            Effect::ToolResult {
                call_id,
                result,
                outcome,
            } => {
                // Onto the row that made the call, wherever that was — and it is
                // routinely **not in the turn that is open**. A person can type
                // while a tool runs, and that message closes the turn between
                // the call and its answer; measured against real transcripts
                // that happens 40 times in 2064 turns, every one of them a
                // `Bash`, `Read` or MCP call whose result was being dropped on
                // the floor. What it costs is not one missing row: the assistant
                // row keeps a `tool_calls` entry with nothing answering it, and
                // the card sits unfinished for the life of the conversation.
                match call_row(&mut turn, &mut out.turns, &call_id) {
                    // Once. A call announced already finished and then
                    // reported finished again would otherwise write two tool
                    // rows answering one call.
                    Some(row) if row.results.iter().any(|(id, ..)| *id == call_id) => {}
                    Some(row) => row.results.push((call_id, result, outcome)),
                    // A result whose call really was never recited. Written out
                    // it would be a tool row answering nothing, which is exactly
                    // what `remove_orphan_tool_messages` strips back off every
                    // payload.
                    None => orphan_results += 1,
                }
            }
            Effect::Plan(items) => out.plan = items,
            // A typed failure the adapter restored from the session's own
            // history, at the position it happened. Kept with the turn that
            // was open, which is where the transcript will draw it.
            Effect::SessionNotice(record) => match turn.as_mut() {
                Some(open) => open.notices.push(record),
                None => out.session_notices.push(record),
            },
            // None of these belongs to the transcript. Usage is how full the
            // window was at some past moment; the option set arrives again in
            // the load's own reply — which is where the model on these rows
            // comes from; and the title was taken from `session/list`.
            // Onto the row that made the call, like a result — and for the
            // same reason it can be a turn back.
            Effect::ToolCallDiff { call_id, diffs } => {
                if let Some(row) = call_row(&mut turn, &mut out.turns, &call_id) {
                    row.diffs.insert(call_id, diffs);
                }
            }
            Effect::Usage { .. } | Effect::ConfigOptions(_) | Effect::SessionTitle(_) | Effect::Ignored => {}
        }
    }
    if let Some(finished) = turn.take() {
        out.turns.push(finished);
    }

    if orphan_results > 0 {
        tracing::debug!(orphan_results, "a recited tool result had no call to belong to");
    }
    // A row can be opened and left empty — by a revision for a call that never
    // arrived, say — and an empty assistant bubble is worse than none.
    for turn in &mut out.turns {
        turn.rows.retain(|row| !row.is_empty());
    }
    out.turns
        .retain(|turn| !turn.question.trim().is_empty() || !turn.rows.is_empty());
    out
}

/// The shape of a planned import, flattened enough to write down in an
/// assertion: per turn, the question and then each row's prose with how many
/// calls it made and how many results came back to it.
///
/// For [`super::peer`]'s end-to-end test, which is the only place the planner
/// is fed real frames off a pipe rather than hand-written effects.
#[cfg(test)]
pub(super) type PlannedShape = Vec<(String, Vec<(String, usize, usize)>)>;

#[cfg(test)]
pub(super) fn plan_for_test(recital: Vec<Recital>) -> PlannedShape {
    plan(recital)
        .turns
        .into_iter()
        .map(|turn| {
            (
                turn.question,
                turn.rows
                    .into_iter()
                    .map(|row| (row.text, row.calls.len(), row.results.len()))
                    .collect(),
            )
        })
        .collect()
}

/// The row prose or a call should land on, opening one if this is a new
/// message.
fn row_for(turn: &mut Option<ImportedTurn>, message_id: Option<String>) -> &mut ImportedRow {
    // Content before anyone asked anything. It still belongs somewhere, and a
    // turn with no question writes no user row.
    let turn = turn.get_or_insert_with(ImportedTurn::default);

    let opens_a_row = match turn.rows.last() {
        None => true,
        // **A landed result closes a row**, whatever the ids say. This is the
        // live path's rule (`Shared::open_round_if_settled`) and it is what
        // makes the two cases `messageId` cannot decide come out right: a row
        // opened by a `tool_call` has no id to compare against, and the retired
        // adapter stamps no ids at all. Without it the sentence that follows a
        // tool result joins the row that *made* the call, leaving the turn with
        // its conclusion before its calls and a tool result as its last row —
        // which the transcript reader draws as `interrupted`.
        Some(row) if !row.results.is_empty() => true,
        Some(row) => match (&row.message_id, &message_id) {
            // A beat with no id belongs wherever we already are.
            (_, None) => false,
            // A row opened by a tool call has not claimed an id yet, so the
            // first chunk to name one is naming *this* row rather than the next.
            (None, Some(_)) => false,
            (Some(current), Some(id)) => current != id,
        },
    };
    if opens_a_row {
        turn.rows.push(ImportedRow::default());
    }
    let row = turn.rows.last_mut().expect("just pushed or already there");
    if row.message_id.is_none() {
        row.message_id = message_id;
    }
    row
}

/// The row holding a given call, across every turn planned so far.
///
/// **Not just the open one.** A `toolCallId` is unique for the whole session,
/// and the thing that separates a call from its answer is a person typing while
/// it runs — which opens a new turn in between. Searched newest-first because
/// that is where it nearly always is.
fn call_row<'a>(
    open: &'a mut Option<ImportedTurn>,
    finished: &'a mut [ImportedTurn],
    call_id: &str,
) -> Option<&'a mut ImportedRow> {
    open.iter_mut().chain(finished.iter_mut().rev()).find_map(|turn| {
        turn.rows
            .iter_mut()
            .rev()
            .find(|row| row.calls.iter().any(|c| c.id == call_id))
    })
}

/// Fill in a call already recited.
///
/// Only ever adds: a revision that arrived without arguments would otherwise
/// blank the ones already recorded, and the adapter sends plain progress beats
/// on the same shape.
fn fill_in(row: &mut ImportedRow, call_id: &str, tool_name: &str, arguments: &str) {
    let Some(call) = row.calls.iter_mut().find(|c| c.id == call_id) else {
        return;
    };
    if !tool_name.is_empty() {
        call.name = tool_name.to_string();
    }
    if !arguments.trim().is_empty() && arguments != "{}" {
        call.arguments = arguments.to_string();
    }
}

// --------------------------------------------------------------- the writing

/// Everything one import needs to become rows.
struct Written {
    conversation_id: String,
    agent_id: String,
    provider_name: String,
    acp_session_id: String,
    cwd: String,
    title: String,
    model: String,
    last_active: i64,
    imported: Imported,
}

struct Counts {
    turns: usize,
    messages: usize,
}

/// Monotonic timestamps for the rows of one import.
///
/// ACP recites no per-message time, so the only thing left to record honestly
/// is the order: one millisecond apart, so no two rows tie and anything that
/// sorts by time sees the transcript.
///
/// **It counts up from when the session was last worked on, not from now**, and
/// that is not cosmetic. `trg_messages_count_insert` sets
/// `conversations.updated_at = NEW.created_at` on every insert, so whatever the
/// last row says is where the sidebar files the conversation — stamped at the
/// import instant, every session imported in one sitting would pile up at the
/// top of the list in the order they happened to be clicked.
struct Clock(i64);

/// One recited incident, through the same conditional write the live path
/// uses — a recital can carry several revisions of one incident, and only the
/// newest should be left standing.
async fn write_notice(
    tx: &WriteTx,
    conversation_id: &str,
    turn_id: Option<&str>,
    record: &SessionNoticeRecord,
    now: i64,
) -> Result<(), DbErr> {
    sea_ops::acp_session_notice::upsert_if_newer(
        tx,
        crate::db::entity::acp_session_notice::Model {
            id: uuid::Uuid::new_v4().to_string(),
            conversation_id: conversation_id.to_string(),
            turn_id: turn_id.map(str::to_owned),
            notice_id: record.notice_id.clone(),
            revision: i32::try_from(record.revision).unwrap_or(i32::MAX),
            category: record.category,
            severity: record.severity,
            title: record.title.clone(),
            details: record.details.clone(),
            reason: record.reason.clone(),
            actions: crate::db::types::Json(record.actions.clone()),
            created_at: now,
            updated_at: now,
        },
    )
    .await?;
    Ok(())
}

impl Clock {
    fn tick(&mut self) -> i64 {
        self.0 += 1;
        self.0
    }

    fn at(&self) -> i64 {
        self.0
    }
}

/// Write the whole conversation, inside the caller's transaction.
///
/// **Not through `begin_assistant` / `complete_assistant`.** Those are a
/// `spawn_blocking` round trip each, and the second one files an audit copy of
/// every reply. Live ACP replies belong there under `billing_mode = external`;
/// an imported recital carries no trustworthy per-message usage, so writing
/// zero-valued audit rows would add volume but no accounting fact. (A user row
/// still audit-copies, through `append_message`, and should: those are things a
/// person said.)
async fn write(tx: &WriteTx, w: &Written) -> Result<Counts, DbErr> {
    let now = now_ms();
    let project_id = sea_ops::project::find_by_path(tx, &w.cwd).await?.map(|p| p.id);
    // An assistant that cannot be read leaves the row with none, as before.
    let assistant_id = sea_ops::assistant::get_default(tx).await.ok().flatten().map(|a| a.id);

    sea_ops::conversation::insert(
        tx,
        crate::db::entity::conversation::Model {
            title: Some(w.title.clone()),
            assistant_id,
            project_id,
            agent_kind: Some(super::AGENT_KIND.to_string()),
            // When the session was last worked on, not when it was imported.
            // `updated_at` is written again by the row trigger as each message
            // lands, which is why [`Clock`] starts here too — the two have to
            // agree or the sidebar files the conversation under today.
            ..sea_ops::conversation::new_row(&w.conversation_id, w.last_active)
        },
    )
    .await?;
    sea_ops::acp_session::upsert(
        tx,
        &w.conversation_id,
        &w.agent_id,
        Some(&w.acp_session_id),
        &w.cwd,
        now,
    )
    .await?;

    let mut clock = Clock(w.last_active);
    let mut parent: Option<String> = None;
    let mut counts = Counts { turns: 0, messages: 0 };

    for record in &w.imported.session_notices {
        write_notice(tx, &w.conversation_id, None, record, clock.at()).await?;
    }

    for turn in &w.imported.turns {
        let turn_id = uuid::Uuid::new_v4().to_string();
        sea_ops::turn::begin(tx, &turn_id, &w.conversation_id, TurnOrigin::Acp, None, clock.at()).await?;
        for record in &turn.notices {
            write_notice(tx, &w.conversation_id, Some(&turn_id), record, clock.at()).await?;
        }

        if !turn.question.trim().is_empty() {
            let question = sea_ops::message::new_row(
                "",
                &w.conversation_id,
                // **A compaction summary is not something a person said.**
                // Filed as `user` it would be a model-written wall of text
                // in the only trust layer `auto_review`'s projection lets
                // authorise anything — while its contents came out of the
                // tool output of the conversation it summarises. It would
                // also be copied whole into `audit_messages`, and drawn as
                // a question nobody asked.
                //
                // `context` is where the frozen memory block already lives
                // for exactly these reasons: on the parent chain, skipped
                // by the audit copy, `untrusted_*` in the projection. Not
                // `is_compact_summary`, whose invariant wants an anchor and
                // no turn — this row has both.
                if turn.question_is_summary { "context" } else { "user" },
                &turn.question,
                0,
            );
            parent = Some(row(tx, &turn_id, parent.as_deref(), clock.tick(), question).await?);
            counts.messages += 1;
        }

        for assistant in &turn.rows {
            let calls = (!assistant.calls.is_empty()).then(|| serialize_tool_calls_openai(&assistant.calls));
            let reply = message_entity::Model {
                reasoning_content: (!assistant.reasoning.is_empty()).then(|| assistant.reasoning.clone()),
                tool_calls: calls,
                model_id: Some(w.model.clone()),
                provider_name: Some(w.provider_name.clone()),
                ..sea_ops::message::new_row("", &w.conversation_id, "assistant", &assistant.text, 0)
            };
            let assistant_id = row(tx, &turn_id, parent.as_deref(), clock.tick(), reply).await?;
            for (call_id, hunks) in &assistant.diffs {
                sea_ops::message::record_tool_diffs(tx, &assistant_id, call_id, hunks).await?;
            }
            parent = Some(assistant_id);
            counts.messages += 1;

            for (call_id, output, outcome) in &assistant.results {
                let result = message_entity::Model {
                    tool_call_id: Some(call_id.clone()),
                    tool_outcome: Some(outcome.as_str().to_string()),
                    ..sea_ops::message::new_row("", &w.conversation_id, "tool", output, 0)
                };
                parent = Some(row(tx, &turn_id, parent.as_deref(), clock.tick(), result).await?);
                counts.messages += 1;
            }
        }

        // Every imported turn is over by definition. Left running they would be
        // exactly what startup reconciliation reports as cut off, on a
        // conversation nobody was in the room for.
        sea_ops::turn::finish(tx, &turn_id, TurnStatus::Done, None, clock.at()).await?;
        counts.turns += 1;
    }

    if !w.imported.plan.is_empty() {
        let items: Vec<sea_ops::todo::TodoItemSpec> = w
            .imported
            .plan
            .iter()
            .map(|item| sea_ops::todo::TodoItemSpec {
                active_form: item.content.clone(),
                content: item.content.clone(),
                status: crate::db::models::todo::ItemStatus::parse(&item.status)
                    .unwrap_or(crate::db::models::todo::ItemStatus::Pending),
            })
            .collect();
        sea_ops::todo::replace_active_list(tx, &w.conversation_id, "Claude Code", &items, now).await?;
    }

    Ok(counts)
}

/// One row, with the fields every caller here fills in the same way: a fresh
/// id, the turn, the clock's instant, linked under `parent`. Nobody was
/// billed here, or rather nobody this app can see: the tokens went to whatever
/// `claude` is signed in as.
async fn row(
    tx: &WriteTx,
    turn_id: &str,
    parent: Option<&str>,
    created_at: i64,
    fields: message_entity::Model,
) -> Result<String, DbErr> {
    let id = uuid::Uuid::new_v4().to_string();
    sea_ops::message::append(
        tx,
        message_entity::Model {
            id: id.clone(),
            turn_id: Some(turn_id.to_string()),
            created_at,
            ..fields
        },
        parent,
    )
    .await?;
    Ok(id)
}

/// An ISO 8601 instant as epoch milliseconds.
///
/// Best effort: a timestamp this cannot read costs the conversation its place
/// in the sidebar's ordering and nothing else, so it falls back to now rather
/// than failing an import over a format.
fn parse_iso_ms(raw: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|t| t.timestamp_millis())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(id: &str, text: &str) -> Recital {
        Effect::UserText {
            message_id: Some(id.into()),
            text: text.into(),
        }
    }

    fn agent(id: &str, text: &str) -> Recital {
        Effect::Text {
            message_id: Some(id.into()),
            text: text.into(),
        }
    }

    fn call(id: &str, name: &str, arguments: &str) -> Recital {
        Effect::ToolCall {
            call_id: id.into(),
            tool_name: name.into(),
            arguments: arguments.into(),
        }
    }

    fn result(id: &str, output: &str) -> Recital {
        Effect::ToolResult {
            call_id: id.into(),
            result: output.into(),
            outcome: ToolOutcome::Success,
        }
    }

    /// The shape a hosted turn is written in, arrived at from a recital instead
    /// of from a live stream: one row per API message, its calls on it, their
    /// results after it.
    #[test]
    fn a_recital_becomes_one_row_per_message() {
        let imported = plan(vec![
            user("u1", "run the tests"),
            agent("m1", "Let me look."),
            call("t1", "Bash", r#"{"command":"npm test"}"#),
            result("t1", "3 passed"),
            agent("m2", "All green."),
        ]);

        assert_eq!(imported.turns.len(), 1);
        let turn = &imported.turns[0];
        assert_eq!(turn.question, "run the tests");
        assert_eq!(turn.rows.len(), 2, "a change of messageId opens the next row");
        assert_eq!(turn.rows[0].text, "Let me look.");
        assert_eq!(turn.rows[0].calls.len(), 1);
        assert_eq!(
            turn.rows[0].results,
            vec![("t1".into(), "3 passed".into(), ToolOutcome::Success)]
        );
        assert_eq!(turn.rows[1].text, "All green.");
        assert!(turn.rows[1].calls.is_empty());
    }

    /// Chunks are chunks: several with one id are one message, and only a
    /// change of id is a boundary. Getting this wrong writes a row per word.
    #[test]
    fn chunks_sharing_a_message_id_are_one_row() {
        let imported = plan(vec![
            user("u1", "hi"),
            agent("m1", "Hel"),
            agent("m1", "lo "),
            Effect::Reasoning {
                message_id: Some("m1".into()),
                text: "hmm".into(),
            },
            agent("m1", "there"),
        ]);
        let rows = &imported.turns[0].rows;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].text, "Hello there");
        assert_eq!(rows[0].reasoning, "hmm");
    }

    /// A new user message is a new turn even with no answer between the two,
    /// which is what a queued follow-up looks like on replay.
    #[test]
    fn every_user_message_opens_a_turn() {
        let imported = plan(vec![
            user("u1", "first"),
            agent("m1", "ok"),
            user("u2", "second"),
            agent("m2", "ok again"),
            user("u3", "third"),
            user("u4", "and fourth"),
        ]);
        let questions: Vec<&str> = imported.turns.iter().map(|t| t.question.as_str()).collect();
        assert_eq!(questions, ["first", "second", "third", "and fourth"]);
        assert!(imported.turns[3].rows.is_empty(), "a question nobody answered");
    }

    /// A session can open with the agent talking — the first exchange may be
    /// something this app never sees. It still has to land somewhere, and no
    /// user row is invented for it.
    #[test]
    fn prose_before_any_question_still_gets_a_turn() {
        let imported = plan(vec![agent("m1", "Continuing where we left off.")]);
        assert_eq!(imported.turns.len(), 1);
        assert_eq!(imported.turns[0].question, "");
        assert_eq!(imported.turns[0].rows[0].text, "Continuing where we left off.");
    }

    /// The adapter announces a call twice from two sources, the first without
    /// its arguments. Two cards there would be two commands.
    #[test]
    fn the_same_call_announced_twice_is_one_call() {
        let imported = plan(vec![
            user("u1", "go"),
            agent("m1", "sure"),
            call("t1", "Bash", "{}"),
            call("t1", "Bash", r#"{"command":"ls"}"#),
            Effect::ToolCallRevised {
                call_id: "t1".into(),
                tool_name: String::new(),
                arguments: "{}".into(),
            },
        ]);
        let calls = &imported.turns[0].rows[0].calls;
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "Bash");
        assert_eq!(
            calls[0].arguments, r#"{"command":"ls"}"#,
            "a beat carrying nothing must not blank what is already known"
        );
    }

    /// Calls run in parallel, so a result can land after the next message has
    /// started. It belongs to the row that made the call, not to the one open
    /// when it came back.
    #[test]
    fn a_late_result_lands_on_the_row_that_made_the_call() {
        let imported = plan(vec![
            user("u1", "go"),
            agent("m1", "starting two"),
            call("t1", "Read", "{}"),
            call("t2", "Read", "{}"),
            agent("m2", "one is back"),
            result("t1", "first"),
            result("t2", "second"),
        ]);
        let rows = &imported.turns[0].rows;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].results.len(), 2, "both belong to the message that called");
        assert!(rows[1].results.is_empty());
    }

    /// A result whose call was never recited would write a tool row answering
    /// nothing, which every payload builder strips straight back off.
    #[test]
    fn a_result_with_no_call_is_dropped() {
        let imported = plan(vec![user("u1", "go"), agent("m1", "hm"), result("ghost", "output")]);
        assert_eq!(imported.turns[0].rows.len(), 1);
        assert!(imported.turns[0].rows[0].results.is_empty());
    }

    /// A tool call arrives with no `messageId`, so it opens a row that has not
    /// claimed one. The prose that follows is that same message, not the next.
    #[test]
    fn a_row_opened_by_a_tool_call_is_claimed_by_the_next_chunk() {
        let imported = plan(vec![
            user("u1", "go"),
            call("t1", "Bash", "{}"),
            agent("m1", "running it"),
        ]);
        let rows = &imported.turns[0].rows;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].calls.len(), 1);
        assert_eq!(rows[0].text, "running it");
    }

    /// **The turn's conclusion must not join the row that made the call.**
    ///
    /// Claude routinely calls a tool with no preamble, so the row is opened by
    /// the `tool_call` and has no id to compare the next message against.
    /// Merged, the turn ends on a tool result with its closing sentence sitting
    /// *before* the call — which `lib/turns.ts` reads as a turn with no
    /// conclusion and draws as `interrupted`, folding the whole answer away as
    /// process. Measured against real transcripts: 82 turns in 2064.
    #[test]
    fn a_result_closes_its_row_so_the_conclusion_is_the_last_thing_said() {
        let imported = plan(vec![
            user("u1", "run the tests"),
            call("t1", "Bash", r#"{"command":"npm test"}"#),
            result("t1", "3 passed"),
            agent("m1", "All green."),
        ]);
        let rows = &imported.turns[0].rows;
        assert_eq!(rows.len(), 2, "the sentence after a result is the next round talking");
        assert_eq!(rows[0].text, "", "the call had no preamble");
        assert_eq!(rows[0].calls.len(), 1);
        assert_eq!(rows[0].results.len(), 1);
        assert_eq!(rows[1].text, "All green.");
        assert!(rows[1].calls.is_empty(), "the turn ends on prose, not on a tool row");
    }

    /// The same rule is the whole fallback when an agent stamps no ids at all —
    /// which the retired `@zed-industries/claude-code-acp` does not. Without
    /// it every turn of such a session collapses into one row with the text
    /// run together.
    #[test]
    fn a_session_with_no_message_ids_is_still_split_by_its_results() {
        let unstamped = |text: &str| Effect::Text {
            message_id: None,
            text: text.into(),
        };
        let imported = plan(vec![
            Effect::UserText {
                message_id: None,
                text: "go".into(),
            },
            unstamped("looking"),
            call("t1", "Read", "{}"),
            result("t1", "contents"),
            unstamped("found it"),
            call("t2", "Edit", "{}"),
            result("t2", "written"),
            unstamped("done"),
        ]);
        let rows = &imported.turns[0].rows;
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].text, "looking");
        assert_eq!(rows[1].text, "found it");
        assert_eq!(rows[2].text, "done");
        assert!(rows[2].calls.is_empty(), "and it still ends on a conclusion");
    }

    /// **A result belongs to the call, not to the turn that happens to be
    /// open.** Somebody typing while a tool runs — a queued message, an
    /// interjection — closes the turn between the call and its answer.
    /// Measured against real transcripts: 40 results in 2064 turns, every one
    /// of them being dropped. The cost is not one missing row; the row that
    /// made the call keeps a `tool_calls` entry with nothing answering it, and
    /// the card never finishes.
    #[test]
    fn a_result_finds_its_call_in_an_earlier_turn() {
        let imported = plan(vec![
            user("u1", "run the long one"),
            agent("m1", "starting"),
            call("t1", "Bash", r#"{"command":"sleep 60"}"#),
            // The user gets bored and types while it runs.
            user("u2", "actually also check the lint"),
            result("t1", "done at last"),
            agent("m2", "both finished"),
        ]);
        assert_eq!(imported.turns.len(), 2);
        let first = &imported.turns[0];
        assert_eq!(first.rows.len(), 1);
        assert_eq!(
            first.rows[0].results,
            vec![("t1".into(), "done at last".into(), ToolOutcome::Success)],
            "the answer goes back to the round that asked",
        );
        assert!(imported.turns[1].rows[0].results.is_empty());
    }

    /// The SDK truncates a transcript over 5 MiB to whatever follows its last
    /// compaction, and opens the recital with its own summary. Filed as `user`
    /// that summary is a model-written wall of text in the one trust layer
    /// `auto_review` lets authorise an action.
    #[test]
    fn the_sdks_continuation_summary_is_context_not_a_question() {
        let imported = plan(vec![
            user(
                "u1",
                "This session is being continued from a previous conversation that ran out of context. \
                 The summary below covers the earlier portion…",
            ),
            agent("m1", "Picking up where we left off."),
            user("u2", "carry on"),
        ]);
        assert!(imported.turns[0].question_is_summary);
        assert!(!imported.turns[1].question_is_summary, "the real question is not one");
    }

    /// Only the last plan survives. The earlier ones are the same list with
    /// fewer boxes ticked, and replaying them would end on whichever happened
    /// to come last rather than on the state the session was left in.
    #[test]
    fn the_last_plan_is_the_one_kept() {
        let imported = plan(vec![
            Effect::Plan(vec![PlanItem {
                content: "read".into(),
                status: "pending".into(),
            }]),
            user("u1", "go"),
            Effect::Plan(vec![PlanItem {
                content: "read".into(),
                status: "completed".into(),
            }]),
        ]);
        assert_eq!(imported.plan.len(), 1);
        assert_eq!(imported.plan[0].status, "completed");
    }

    /// Nothing in a recital but a keepalive is not a conversation.
    #[test]
    fn an_empty_recital_produces_nothing() {
        for recital in [Vec::new(), vec![Effect::Usage { used: 1, size: 2 }]] {
            let imported = plan(recital);
            assert!(imported.turns.is_empty());
            assert!(imported.plan.is_empty());
        }
    }

    async fn write_on(db: &crate::db::sea::cap::Db, written: &Written) -> Counts {
        db.write(async |tx| write(tx, written).await).await.unwrap()
    }

    async fn repoint_on(
        db: &crate::db::sea::cap::Db,
        conversation_id: &str,
        session_id: &str,
        cwd: &str,
    ) -> Result<(), String> {
        db.write(async |tx| Ok::<_, DbErr>(repoint(tx, conversation_id, session_id, cwd).await))
            .await
            .unwrap()
    }

    /// The rows an import produces, read back the way the transcript view
    /// reads them: down the parent chain from the head.
    ///
    /// Three things this pins that nothing else would. The chain is unbroken,
    /// so `active_context` finds every row rather than stopping at the first
    /// gap. Every turn is `done`, so startup reconciliation does not report an
    /// imported conversation as cut off. And no assistant row reaches
    /// `audit_messages` — the recital has no trustworthy per-message usage to
    /// record, while live hosted replies are recorded separately as External.
    #[tokio::test]
    async fn an_import_writes_one_readable_chain_and_bills_nobody() {
        let db = crate::db::sea::sea_test_db().await;

        let imported = plan(vec![
            user("u1", "run the tests"),
            agent("m1", "Let me look."),
            call("t1", "Bash", r#"{"command":"npm test"}"#),
            result("t1", "3 passed"),
            agent("m2", "All green."),
            user("u2", "thanks"),
            agent("m3", "Any time."),
        ]);
        let written = Written {
            conversation_id: "imported-1".into(),
            agent_id: "claude_code".into(),
            provider_name: "Claude Code".into(),
            acp_session_id: "sess-99".into(),
            cwd: "/work/meridian".into(),
            title: "Fix the queue".into(),
            model: "claude-opus-5".into(),
            last_active: 1_700_000_000_000,
            imported,
        };

        let counts = write_on(&db, &written).await;
        assert_eq!(counts.turns, 2);
        assert_eq!(counts.messages, 6);

        let conversation = sea_ops::conversation::get(&db, "imported-1").await.unwrap().unwrap();
        assert_eq!(conversation.title.as_deref(), Some("Fix the queue"));
        assert_eq!(conversation.agent_kind.as_deref(), Some(super::super::AGENT_KIND));
        // Not exactly `last_active`: `trg_messages_count_insert` drags it to
        // the last row's `created_at`, which is why the clock starts there.
        // What matters is that it stayed in the session's own era instead of
        // jumping to the import, which is what would sort it to the top.
        assert!(
            (1_700_000_000_000..1_700_000_001_000).contains(&conversation.updated_at),
            "the session's own last activity, or the sidebar puts it at the top: {}",
            conversation.updated_at,
        );

        let history = sea_ops::message::list(&db, "imported-1").await.unwrap();
        let path = sea_ops::message::active_context(&history, conversation.head_message_id.as_deref());
        let shape: Vec<(&str, &str)> = path
            .path
            .iter()
            .map(|m| (m.role.as_str(), m.content.as_str()))
            .collect();
        assert_eq!(
            shape,
            [
                ("user", "run the tests"),
                ("assistant", "Let me look."),
                ("tool", "3 passed"),
                ("assistant", "All green."),
                ("user", "thanks"),
                ("assistant", "Any time."),
            ],
            "every row on one chain, in the order it was said",
        );

        let assistant = path.path.iter().find(|m| m.role == "assistant").unwrap();
        assert_eq!(assistant.model_id.as_deref(), Some("claude-opus-5"));
        assert_eq!(assistant.provider_name.as_deref(), Some("Claude Code"));
        assert!(
            assistant
                .tool_calls
                .as_deref()
                .is_some_and(|j: &str| j.contains("npm test")),
            "the call belongs on the row that made it",
        );

        let session = sea_ops::acp_session::get(&db, "imported-1").await.unwrap().unwrap();
        assert_eq!(session.acp_session_id.as_deref(), Some("sess-99"));
        assert_eq!(session.cwd, "/work/meridian");

        let turns: Vec<&str> = sea_ops::turn::list_for_conversation(&db, "imported-1")
            .await
            .unwrap()
            .iter()
            .map(|t| t.status.as_str())
            .collect();
        assert_eq!(turns, ["done", "done"], "an imported turn is over by definition");

        let logged = sea_ops::audit::list_recent(&db, 50).await.unwrap();
        assert!(
            logged.iter().all(|row| row.role == "user"),
            "an imported reply was billed to somebody else and is reported nowhere",
        );
    }

    /// A recited Write's refinement lands on the row that made the call, and
    /// is read back as the typed hunk list — with the pre-overwrite text the
    /// arguments alone could never give.
    #[tokio::test]
    async fn an_import_keeps_the_diff_the_agent_reported_beside_its_call() {
        use crate::events::ToolCallDiff;

        let db = crate::db::sea::sea_test_db().await;
        let hunk = ToolCallDiff {
            path: "/w/src/lib.rs".into(),
            old_text: Some("line1\nold line2\nline3".into()),
            new_text: "line1\nNEW line2\nline3".into(),
            line: Some(1),
        };
        let imported = plan(vec![
            user("u1", "fix it"),
            agent("m1", "Writing."),
            call(
                "toolu_w",
                "Write",
                r#"{"file_path":"/w/src/lib.rs","content":"line1\nNEW line2\nline3"}"#,
            ),
            Effect::ToolCallDiff {
                call_id: "toolu_w".into(),
                diffs: vec![hunk.clone()],
            },
            result("toolu_w", ""),
        ]);
        let written = Written {
            conversation_id: "imported-3".into(),
            agent_id: "claude_code".into(),
            provider_name: "Claude Code".into(),
            acp_session_id: "sess-97".into(),
            cwd: "/w".into(),
            title: "Fix".into(),
            model: "claude-opus-5".into(),
            last_active: 1_700_000_000_000,
            imported,
        };
        write_on(&db, &written).await;

        let rows = sea_ops::message::list(&db, "imported-3").await.unwrap();
        let assistant = rows.iter().find(|m| m.role == "assistant").unwrap();
        let stored: std::collections::BTreeMap<String, Vec<ToolCallDiff>> =
            serde_json::from_str(assistant.tool_diffs.as_deref().expect("the diff is on the row")).unwrap();
        assert_eq!(stored.get("toolu_w"), Some(&vec![hunk]));
        assert!(rows.iter().filter(|m| m.role == "user").all(|m| m.tool_diffs.is_none()));
    }

    /// A recital restores typed history errors at the position they happened,
    /// and can recite one incident more than once. One row per incident, at
    /// its newest revision, on the turn that was open when it was said — and
    /// one from before any question this app can see, on no turn at all.
    #[tokio::test]
    async fn an_import_keeps_each_recited_incident_once_at_its_newest_revision() {
        use crate::events::{AcpNoticeAction, AcpNoticeCategory, AcpNoticeSeverity};

        let notice = |revision: u32, severity: AcpNoticeSeverity, title: &str| {
            Effect::SessionNotice(SessionNoticeRecord {
                notice_id: "prompt-1:error".into(),
                revision,
                category: AcpNoticeCategory::Limit,
                severity,
                title: title.into(),
                details: None,
                reason: None,
                actions: vec![AcpNoticeAction::Retry],
            })
        };
        let orphan = Effect::SessionNotice(SessionNoticeRecord {
            notice_id: "sess:history-error:0".into(),
            revision: 1,
            category: AcpNoticeCategory::Access,
            severity: AcpNoticeSeverity::Error,
            title: "Sign in to continue using Claude.".into(),
            details: None,
            reason: None,
            actions: vec![AcpNoticeAction::Login],
        });

        let db = crate::db::sea::sea_test_db().await;
        let imported = plan(vec![
            orphan,
            user("u1", "run the tests"),
            agent("m1", "Let me look."),
            notice(1, AcpNoticeSeverity::Warning, "Retrying Claude, attempt 1 of 5."),
            notice(2, AcpNoticeSeverity::Error, "Rate limit reached."),
            user("u2", "thanks"),
            agent("m3", "Any time."),
        ]);
        let written = Written {
            conversation_id: "imported-2".into(),
            agent_id: "claude_code".into(),
            provider_name: "Claude Code".into(),
            acp_session_id: "sess-98".into(),
            cwd: "/work/meridian".into(),
            title: "Fix the queue".into(),
            model: "claude-opus-5".into(),
            last_active: 1_700_000_000_000,
            imported,
        };
        write_on(&db, &written).await;

        let notices = sea_ops::acp_session_notice::list_for_conversation(&db, "imported-2")
            .await
            .unwrap();
        assert_eq!(notices.len(), 2, "one row per incident: {notices:?}");
        let session_scoped = notices.iter().find(|n| n.notice_id == "sess:history-error:0").unwrap();
        assert_eq!(session_scoped.turn_id, None, "recited before any turn");
        let turn_scoped = notices.iter().find(|n| n.notice_id == "prompt-1:error").unwrap();
        assert_eq!(turn_scoped.revision, 2, "the newest revision wins");
        assert_eq!(turn_scoped.severity, AcpNoticeSeverity::Error);
        assert_eq!(turn_scoped.title, "Rate limit reached.");
        let turn_id = turn_scoped.turn_id.as_deref().expect("filed on the turn that was open");
        let first_turn_question = sea_ops::message::list(&db, "imported-2")
            .await
            .unwrap()
            .into_iter()
            .find(|m| m.content == "run the tests")
            .unwrap();
        assert_eq!(first_turn_question.turn_id.as_deref(), Some(turn_id));
    }

    /// What attaching refuses, which is the whole of what it does beyond one
    /// write.
    ///
    /// The case it exists for is the third one: a conversation from before
    /// `acp_sessions` has a directory and no id, so every reopen starts a blank
    /// agent under a transcript it cannot see, and this is the only way to give
    /// it back the session that wrote those rows.
    #[tokio::test]
    async fn attaching_refuses_the_wrong_conversation_and_a_session_already_taken() {
        let db = crate::db::sea::sea_test_db().await;
        db.write(async |tx| {
            for (id, kind) in [
                ("ordinary", None),
                ("theirs", Some(super::super::AGENT_KIND)),
                ("pre-migration", Some(super::super::AGENT_KIND)),
            ] {
                sea_ops::conversation::insert(
                    tx,
                    crate::db::entity::conversation::Model {
                        title: Some(id.to_string()),
                        agent_kind: kind.map(str::to_owned),
                        ..sea_ops::conversation::new_row(id, 1)
                    },
                )
                .await?;
            }
            sea_ops::acp_session::upsert(tx, "theirs", "claude_code", Some("sess-taken"), "/work/a", 1).await?;
            // The state this rescues: a directory, and no id to resume.
            sea_ops::acp_session::upsert(tx, "pre-migration", "claude_code", None, "/work/b", 1).await
        })
        .await
        .unwrap();

        assert!(
            repoint_on(&db, "nobody", "sess-free", "/work/b").await.is_err(),
            "a conversation that is not there"
        );
        assert!(
            repoint_on(&db, "ordinary", "sess-free", "/work/b")
                .await
                .unwrap_err()
                .contains("hosted ACP"),
            "an ordinary conversation has no agent to resume",
        );
        assert!(
            repoint_on(&db, "pre-migration", "sess-taken", "/work/a")
                .await
                .unwrap_err()
                .contains("theirs"),
            "the refusal names the conversation holding it, not a column",
        );

        repoint_on(&db, "pre-migration", "sess-free", "/work/b").await.unwrap();
        let row = sea_ops::acp_session::get(&db, "pre-migration").await.unwrap().unwrap();
        assert_eq!(row.acp_session_id.as_deref(), Some("sess-free"));

        // Re-pointing at the session it already holds is not a collision with
        // itself, and re-pointing somewhere else afterwards still works.
        repoint_on(&db, "pre-migration", "sess-free", "/work/b").await.unwrap();
        repoint_on(&db, "pre-migration", "sess-other", "/work/c").await.unwrap();
        let row = sea_ops::acp_session::get(&db, "pre-migration").await.unwrap().unwrap();
        assert_eq!(row.acp_session_id.as_deref(), Some("sess-other"));
        assert_eq!(row.cwd, "/work/c", "the session's own directory wins");
    }

    #[test]
    fn a_timestamp_that_cannot_be_read_is_not_a_failure() {
        assert_eq!(
            parse_iso_ms("2026-08-20T11:00:00.000Z"),
            Some(1_787_223_600_000),
            "the adapter's own spelling"
        );
        assert_eq!(parse_iso_ms("yesterday"), None);
        assert_eq!(parse_iso_ms(""), None);
    }

    #[test]
    fn normalizes_windows_uri_style_cwd_from_agy() {
        assert_eq!(
            normalize_agent_cwd("/C:/Users/Administrator/Documents/Code/meridian"),
            "C:/Users/Administrator/Documents/Code/meridian"
        );
        assert_eq!(
            normalize_agent_cwd("/c%3A/Users/Administrator/Documents/Code/meridian"),
            "C:/Users/Administrator/Documents/Code/meridian"
        );
        assert_eq!(
            normalize_agent_cwd("file:///c%3A/My%20Code/%E4%B8%AD%E6%96%87"),
            "C:/My Code/中文"
        );
        assert_eq!(normalize_agent_cwd("/home/me/meridian"), "/home/me/meridian");
        assert_eq!(normalize_agent_cwd(r"C:\work\repo"), r"C:\work\repo");
    }

    #[test]
    fn cwd_filter_matches_exact_subpath_and_worktrees_only() {
        assert!(cwd_matches_filter(
            "/c%3A/Users/Administrator/Documents/Code/meridian",
            r"C:\Users\Administrator\Documents\Code\meridian"
        ));
        assert!(cwd_matches_filter(
            "C:/Users/Administrator/Documents/Code/meridian/src",
            r"C:\Users\Administrator\Documents\Code\meridian"
        ));
        assert!(cwd_matches_filter(
            "C:/Users/Administrator/Documents/Code/meridian.worktrees/abc123",
            r"C:\Users\Administrator\Documents\Code\meridian"
        ));
        assert!(!cwd_matches_filter(
            "C:/Users/Administrator/Documents/Code/meridian-other",
            r"C:\Users\Administrator\Documents\Code\meridian"
        ));
        assert!(!cwd_matches_filter(
            "/c%3A/Users/Administrator/Documents/Code/foxline-pro-backend-server",
            r"C:\Users\Administrator\Documents\Code\meridian"
        ));
    }
}
