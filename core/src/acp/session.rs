//! One hosted session: a conversation here, a session id there, and the turn
//! that connects them.
//!
//! The transcript is written with the same three functions a native turn uses
//! (`begin_assistant`, `complete_assistant`, `append_tool_result`), so an ACP
//! conversation is an ordinary row set that search, branching, compaction and
//! the transcript view all already understand. Nothing about it is a special
//! case below `chat-view`.
//!
//! **A turn is written round by round**, the way a native one is: the prose
//! that introduced a call stays on the row carrying that call, its result is
//! its own row, and whatever the agent says afterwards opens the next row.
//!
//! This used to be flattened onto a single assistant row, on the reasoning that
//! the shape was legal and only lost which text came before which call. It lost
//! more than that. `lib/turns.ts` takes the steps *after* the last tool call as
//! the turn's conclusion, so a flattened turn has none — its closing sentence
//! sits before the calls — and a turn with tools and no conclusion is drawn as
//! `interrupted`, with the whole answer folded away as process. Every finished
//! hosted turn that called a tool was reported as stopped.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;

use crate::agent::engine::transcript::{
    SteeringRole, append_tool_result_in, begin_assistant, complete_assistant_in, splice_tool_result, write_steering_in,
};
use crate::agent::tool_calls::serialize_tool_calls_openai;
use crate::db::entity::queued_prompt;
use crate::db::models::message::MessageUsage;
use crate::db::models::turn::{TurnPhase, TurnStatus};
use crate::events::{
    AcpNoticeSeverity, AcpSessionNoticeEvent, ChatStopReason, ChatStreamEvent, ToolCallDiff, ToolOutcome,
};
use crate::provider;
use crate::services::Services;
use crate::turn::{TurnOrigin, TurnTrigger};
use crate::util::now_ms;

use super::mapping::{self, Effect};
use super::peer::{Handler, Peer, PeerError};
use super::process::AdapterProcess;
use super::protocol::{self, SessionNotification};
use super::{AcpAgentProfile, approvals, bridge, elicitation};

/// What this app calls itself when it introduces itself to the adapter.
const CLIENT_NAME: &str = "meridian";
/// Fallback provider label used only by isolated unit tests that build a
/// `Shared` without a profile.
#[cfg(test)]
const TEST_PROVIDER_LABEL: &str = "Claude Code";

/// One assistant row, while it is still being written.
///
/// A row holds the prose that came *before* its tool calls, plus those calls.
/// Everything after their results belongs to the next row — which is how a
/// native turn writes a multi-round answer, and it is not cosmetic. The
/// transcript reader takes the steps after the last tool call as the turn's
/// conclusion (`lib/turns.ts`, `splitAtConclusion`); with every round crammed
/// into one row the final sentence sits *before* the calls instead of after
/// them, so there is no conclusion, and a finished turn is drawn as
/// `interrupted` with its whole answer folded away as process.
struct OpenRow {
    message_id: String,
    /// The ACP wire `messageId` this row belongs to, when the adapter stamps
    /// one (`claude-agent-acp` does; `agy acp` 1.5.24 does not). A change in
    /// `messageId` indicates a new assistant message has started.
    acp_message_id: Option<String>,
    text: String,
    reasoning: String,
    tool_calls: Vec<provider::ToolCall>,
    /// `(call_id, output, outcome)`, in the order the calls finished.
    results: Vec<(String, String, ToolOutcome)>,
    /// Every call on this row has a result, so the next prose or a new call
    /// opens the next one. Not the first result: Claude Code runs calls in
    /// parallel, and thought can land between them.
    settled: bool,
    /// This row is already in the database and must not be written again.
    /// Only set when opening the next round failed part way — see
    /// [`Shared::rotate_round_if`].
    written: bool,
    /// The diff the agent reported for each Edit/Write on this row, by call
    /// id. Arrives after the tool ran, as a whole hunk list per call, and is
    /// written beside the row once the row itself has landed.
    diffs: BTreeMap<String, Vec<ToolCallDiff>>,
}

impl OpenRow {
    fn new(message_id: String) -> Self {
        Self {
            message_id,
            acp_message_id: None,
            text: String::new(),
            reasoning: String::new(),
            tool_calls: Vec::new(),
            results: Vec::new(),
            settled: false,
            written: false,
            diffs: BTreeMap::new(),
        }
    }

    /// Whether an incoming wire `messageId` explicitly differs from the one
    /// this row has already claimed.
    fn acp_message_id_changed(&self, incoming: Option<&str>) -> bool {
        matches!((self.acp_message_id.as_deref(), incoming), (Some(cur), Some(next)) if cur != next)
    }

    /// Record the wire `messageId` the first time a chunk on this row names one.
    fn claim_acp_message_id(&mut self, incoming: Option<String>) {
        if self.acp_message_id.is_none() {
            self.acp_message_id = incoming;
        }
    }

    /// Nothing worth a row of its own. Checked before opening a new round so a
    /// turn cannot end on an empty bubble.
    fn is_empty(&self) -> bool {
        self.text.trim().is_empty() && self.reasoning.is_empty() && self.tool_calls.is_empty()
    }
}

/// Session-scoped record for a `toolCallId` announced during a live turn.
#[derive(Debug, Clone)]
struct AnnouncedCall {
    tool_name: String,
    /// The assistant row that owns this tool call, once placed onto a row.
    message_id: Option<String>,
    /// The turn that announced this call.
    turn_id: Option<String>,
    /// Whether a terminal `ToolResult` has already been accepted for this call.
    answered: bool,
}

/// What a `session/load`'s recital is for.
///
/// A load replays the whole conversation as ordinary `session/update`
/// notifications, and there are two entirely different reasons to ask for one.
///
/// It happens to be harmless without any of this — every branch of
/// [`Shared::absorb`] asks `with_turn` first and no turn is running during a
/// load, so the replay falls on the floor. But that is an accident of two
/// unrelated rules lining up, and two of the branches (`Plan`,
/// `ConfigOptions`) do not ask. Saying it out loud is also what makes the other
/// answer expressible: adopting a session this app did not start needs the
/// replay *written*, because there it is the only transcript there is.
enum Replay {
    /// No load in progress. Updates are the turn talking.
    No,
    /// Reopening a conversation this database already has the rows for. Every
    /// update is one of them said twice.
    Discard,
    /// Importing a session started somewhere else. Every update is a row
    /// nothing here has ever written, kept until the load is over and then
    /// turned into a transcript in one transaction.
    Collect(Vec<Recital>),
}

impl Replay {
    /// Whether an update belongs to the conversation happening now, rather than
    /// to a recital of one that already happened.
    fn is_live(&self) -> bool {
        matches!(self, Replay::No)
    }
}

/// One line of a recited conversation, kept in the order it arrived.
///
/// Deliberately the mapping's own vocabulary rather than a second one: the
/// difference between a live update and a replayed one is what is *done* with
/// it, and inventing a parallel type here would be somewhere for the two to
/// drift apart.
pub(super) type Recital = Effect;

/// A message the user put into a turn that was already running, which the
/// agent has taken and the transcript still owes a row.
struct Interjection {
    /// The queue item it came from, so the row can be named on it once written.
    queue_id: String,
    text: String,
}

/// The turn in flight, if there is one.
struct TurnState {
    turn_id: String,
    cancel: CancellationToken,
    /// The round being written.
    row: OpenRow,
    /// The last row landed in the database, which the next one hangs off.
    parent: String,
    /// Steered messages waiting for a round boundary to be written at.
    ///
    /// Not written when they are sent, which is the tempting thing to do and
    /// forks the transcript: the open row's children are its own tool results,
    /// and a user row landing beside them makes two branches out of one round.
    /// Written at the boundary instead, they sit exactly where they belong —
    /// after the round that was running when they were sent, before the round
    /// that answers them.
    interjected: Vec<Interjection>,
    /// The title of an `error`-severity incident the adapter reported while
    /// this turn ran, if any. Read by `finish`: the adapter answers the prompt
    /// with a plain `end_turn` once `sessionFailure` is declared, and this is
    /// what says the turn nevertheless failed.
    error_notice: Option<String>,
    /// What set this turn going. Sent with every round's `MessageStart`, not
    /// only the first: the front end files the trigger per turn, and a later
    /// round claiming `User` would re-file a turn nobody asked for as one
    /// somebody did.
    trigger: TurnTrigger,
    /// Present when nobody's `session/prompt` is behind this turn — see
    /// [`Unprompted`].
    unprompted: Option<Unprompted>,
}

/// A turn the agent started by itself, and what closing it needs.
///
/// **A background command finishing is the common case.** Claude Code runs it
/// with `run_in_background`, the prompt that started it is answered, and when
/// it finishes the CLI feeds the completion back to the model, which answers
/// it — a whole cycle of text, tool calls and permission requests with no
/// `session/prompt` open. Before this existed every one of those updates was
/// dropped (no turn to land on), and worse, its permission requests were
/// answered `cancelled`, which the adapter documents as *aborting* the tool
/// rather than as a refusal: the follow-up work was cut off unseen.
///
/// What a prompted turn gets from `prompt_with` — the lease, the record, the
/// `finish` — an unprompted one gets from [`Shared::open_unprompted`] and
/// [`Shared::close_unprompted`], because there is no request to hang them on.
struct Unprompted {
    /// Held for the turn's length, so a prompt sent meanwhile is told the
    /// conversation is busy and queued rather than started beside it.
    lease: crate::turn::TurnLease,
    /// The peer's drop counter when the turn opened; see `finish`.
    dropped_before: u64,
    /// When the adapter last said anything this turn heard. Read by the
    /// watchdog, which is the only thing that can end a turn whose `idle` never
    /// comes.
    last_heard: Instant,
}

/// How an unprompted turn ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ending {
    /// The agent said it was done: `session_state_changed: idle`.
    Idle,
    /// Nothing heard for [`QUIET_FOR`] with nothing outstanding.
    Quiet,
    /// Somebody pressed stop.
    Stopped,
    /// The adapter went away under it.
    AdapterGone,
}

/// How often an unprompted turn is checked on.
const WATCH_EVERY: Duration = Duration::from_secs(15);
/// How long an unprompted turn may go quiet, with no call outstanding and no
/// question on screen, before it is taken to be over without its `idle`.
///
/// The `idle` is what normally ends it; this is only for when it never comes.
/// It is long because being wrong in that direction costs little — the next
/// update opens another turn — while an open turn holds the conversation's
/// lease, and every message typed meanwhile is queued behind it.
const QUIET_FOR: Duration = Duration::from_secs(600);

/// The half of a session the protocol handler needs.
///
/// Separate from [`AcpSession`] because the handler has to exist before the
/// peer does, and the session cannot exist before the peer. This is what both
/// of them hold.
struct Shared {
    services: Services,
    conversation_id: String,
    provider_label: String,
    default_model_label: String,
    turn: Mutex<Option<TurnState>>,
    /// The agent's id for the model that is answering, once it has said.
    ///
    /// Kept on the session rather than the turn: it is a property of the
    /// session, arrives before the first turn, and can change under one.
    model: Mutex<Option<String>>,
    /// Every knob the agent exposes, as it last described them.
    ///
    /// Held whole rather than as the one value this app reads, because the
    /// composer offers them: what a `select` may be set to is the agent's to
    /// decide and changes under us — picking a model re-derives which modes
    /// exist. See [`Shared::adopt_config`] for why this is replaced rather than
    /// merged.
    config: Mutex<Vec<protocol::SessionConfigOption>>,
    /// Whether a `session/load` is in progress, and what to do with what it
    /// recites. See [`Replay`].
    replay: Mutex<Replay>,
    /// Every `toolCallId` this session has ever announced.
    ///
    /// **On the session, because that is the scope the id is unique in** — and
    /// because the row it landed on is gone by the time the repeat arrives. The
    /// adapter announces a call twice, from two sources that can arrive in
    /// either order, and the second one can be overtaken by the first call's
    /// result *and* by the next call. Asked of the open row instead, that late
    /// repeat looks new: it is pushed onto whichever round is open by then,
    /// drawing a second card no result will ever close, and leaving that round
    /// with more calls than results — which is what
    /// [`Shared::absorb`]'s `ToolResult` arm reads to decide the turn has
    /// stopped running tools, so the phase stays at `RunningTool` for the rest
    /// of the turn.
    ///
    /// Only ever grows, and only during a live turn: the [`Replay`] gate at the
    /// top of `absorb` returns before this is reached, so a recital cannot fill
    /// it with ids belonging to rows this app already has.
    ///
    /// **And what each one is called.** From 0.82 the adapter treats this app
    /// as an AIR client (it declares `_meta.jetbrains.air`), and an AIR client
    /// is sent a call's name once: the first report carries
    /// `_meta.claudeCode.toolName`, later updates leave out every key that has
    /// not changed, and a permission request's call carries only its id, title
    /// and input — "the client already has the rest of the tool call". So the
    /// name is kept here, from the announcement, for the two places that need
    /// it later.
    announced: Mutex<HashMap<String, AnnouncedCall>>,
    /// `toolCallId`s the user explicitly rejected through `session/request_permission`.
    ///
    /// Some ACP servers (such as `agy acp`) report a rejected call as a plain
    /// `status: "failed"` update without Claude Code's
    /// `_meta.claudeCode.nonExecutionKind`. Tracking rejections by session-unique
    /// `toolCallId` lets [`Shared::apply`] preserve `ToolOutcome::Denied` for
    /// every ACP agent.
    denied_calls: Mutex<std::collections::HashSet<String>>,
    /// Assistant rows this turn produced and could not store.
    ///
    /// A refused write leaves the answer on screen and absent from the
    /// database: well-formed, and missing a paragraph the moment anybody
    /// reloads. That is the same shape as an update the reader had to drop, and
    /// it gets the same treatment — [`AcpSession::finish`] refuses to call such
    /// a turn `Done`. Counted rather than returned because the two writers are
    /// `rotate_round_if`, which cannot fail a turn from where it stands,
    /// and `finish` itself.
    unwritten_rows: std::sync::atomic::AtomicUsize,
    /// The agent is answering into a conversation it cannot see, and has not
    /// been told yet.
    ///
    /// Set when a session was opened for a conversation that already had a
    /// transcript and the agent's own memory of it could not be resumed. Read
    /// when a turn assembles its prompt and cleared only once that prompt has
    /// been delivered — the same rule the interrupted-turn report follows, for
    /// the same reason.
    memory_lost: Mutex<bool>,
    /// Whether this session was opened without its tool bridge.
    ///
    /// Same lifecycle as `memory_lost`: set at the open, read when a turn
    /// assembles its prompt, cleared only once that prompt came back. See
    /// [`NO_TOOLS`] for why the failure is visible rather than silent.
    tools_lost: Mutex<bool>,
    /// The transient ACP option sender for a durable plan review. The plan and
    /// decision live in SQLite; this only connects a still-running adapter to
    /// that state and may disappear on restart without retiring the review.
    plan_reviews: Arc<super::plan_review::ReviewControl>,
    /// The last title the agent gave this conversation, in this process.
    ///
    /// The agent's title is adopted only over a title nobody chose: the
    /// placeholder the conversation was created with, or the agent's own
    /// previous one. A title the user typed in the sidebar is theirs, and the
    /// adapter republishing its own at the next turn end must not take it
    /// back.
    agent_title: Mutex<Option<String>>,
    /// What the conversation was called before anybody named it — see
    /// [`super::title_for`]. Held here so `absorb` can tell a placeholder
    /// from a choice without a second lookup.
    placeholder_title: String,
    /// This value, for the watchdog an unprompted turn spawns. Weak because the
    /// peer's handler already holds it strongly, and empty in tests that build
    /// a `Shared` by hand — which then simply get no watchdog.
    me: Weak<Shared>,
    /// The session's tool bridge, whose window an unprompted turn opens and
    /// shuts itself. The same one [`AcpSession::bridge`] holds.
    bridge: Option<Arc<bridge::Bridge>>,
    /// The peer this is the handler of. Set once, right after the peer starts —
    /// the handler has to exist first — and weak, since the peer holds this.
    peer: OnceLock<Weak<Peer>>,
    /// The background task whose completion the agent was last told about,
    /// while no turn was running to be told with it. Taken by the next
    /// unprompted turn to open, which is the one answering it; cleared by the
    /// `idle` that ends a cycle nobody saw, so it cannot mislabel a later one.
    woken_by: Mutex<Option<String>>,
    /// Held while an unprompted turn is being opened. A permission request is
    /// handled on a task of its own while updates are handled in order, so the
    /// two can both find no turn and both try to open one.
    opening: tokio::sync::Mutex<()>,
}

impl Shared {
    fn emit(&self, event: ChatStreamEvent) {
        // Failure here is a window that has gone away. A native turn treats
        // that as fatal because its events *are* its answer; this one has
        // already written the row, and the adapter is mid-turn on the other
        // side of a pipe that cannot be rewound.
        if let Err(e) = self.services.events.emit_chat(event) {
            tracing::debug!(error = %e, "an ACP update reached no window");
        }
    }

    /// Run `f` against the turn in flight. `None` when nothing is running,
    /// which is how every update that arrives between turns is dropped.
    fn with_turn<T>(&self, f: impl FnOnce(&mut TurnState) -> T) -> Option<T> {
        let mut guard = self.turn.lock().ok()?;
        guard.as_mut().map(f)
    }

    fn mark_denied(&self, call_id: &str) {
        if let Ok(mut denied) = self.denied_calls.lock() {
            denied.insert(call_id.to_string());
        }
    }

    fn take_denied(&self, call_id: &str) -> bool {
        self.denied_calls.lock().is_ok_and(|mut denied| denied.remove(call_id))
    }

    /// Record a `toolCallId` as announced, answering whether that was the first
    /// time. `None` is a poisoned lock, treated the way [`Shared::with_turn`]
    /// treats one: the update is dropped rather than guessed at.
    ///
    /// See [`Shared::announced`] for why the session is the right scope.
    fn announce(&self, call_id: &str, tool_name: &str) -> Option<bool> {
        let mut seen = self.announced.lock().ok()?;
        if seen.contains_key(call_id) {
            return Some(false);
        }
        seen.insert(
            call_id.to_string(),
            AnnouncedCall {
                tool_name: tool_name.to_string(),
                message_id: None,
                turn_id: None,
                answered: false,
            },
        );
        Some(true)
    }

    /// Bind an announced call to the assistant row and turn that now hold it.
    fn bind_announced_owner(&self, call_id: &str, turn_id: &str, message_id: &str) {
        let Ok(mut seen) = self.announced.lock() else { return };
        if let Some(entry) = seen.get_mut(call_id) {
            entry.turn_id = Some(turn_id.to_string());
            entry.message_id = Some(message_id.to_string());
        }
    }

    /// Mark a call's terminal result as consumed on the open row so a duplicate
    /// completion arriving after the row is rotated cannot splice a second row.
    fn mark_announced_answered(&self, call_id: &str) {
        let Ok(mut seen) = self.announced.lock() else { return };
        if let Some(entry) = seen.get_mut(call_id) {
            entry.answered = true;
        }
    }

    /// Claim the owning `(message_id, turn_id)` for a late result whose call
    /// was already rotated out to SQLite. Returns `None` if unknown or already
    /// answered.
    fn claim_stored_result_owner(&self, call_id: &str) -> Option<(String, String)> {
        let mut seen = self.announced.lock().ok()?;
        let entry = seen.get_mut(call_id)?;
        if entry.answered {
            return None;
        }
        let message_id = entry.message_id.clone()?;
        let turn_id = entry.turn_id.clone()?;
        entry.answered = true;
        Some((message_id, turn_id))
    }

    /// The assistant row that owns `call_id`, if already announced and placed.
    fn announced_message_id(&self, call_id: &str) -> Option<String> {
        self.announced
            .lock()
            .ok()?
            .get(call_id)
            .and_then(|entry| entry.message_id.clone())
    }

    /// The name a call was announced under, for a message about it that does
    /// not say. See [`Shared::announced`].
    fn announced_name(&self, call_id: &str) -> Option<String> {
        self.announced
            .lock()
            .ok()?
            .get(call_id)
            .map(|entry| &entry.tool_name)
            .filter(|name| !name.is_empty())
            .cloned()
    }

    /// Give a call that does not say what it is the name it was announced
    /// under. See [`Shared::announced`].
    fn name_from_announcement(&self, call: &mut protocol::ToolCall) {
        if mapping::explicit_tool_name(call).is_none() {
            call.name = self.announced_name(&call.tool_call_id);
        }
    }

    /// What to record as the model on a row written now.
    fn model(&self) -> String {
        self.model
            .lock()
            .ok()
            .and_then(|m| m.clone())
            .unwrap_or_else(|| self.default_model_label.clone())
    }

    fn set_model(&self, model: String) {
        let Ok(mut slot) = self.model.lock() else { return };
        if slot.as_deref() == Some(model.as_str()) {
            return;
        }
        tracing::info!(model = %model, conversation_id = %self.conversation_id, "ACP session model");
        *slot = Some(model);
    }

    /// Take in a set of options the agent just described.
    ///
    /// **Replaced, never merged.** Every source of this set — `session/new`,
    /// `session/load`, `config_option_update` and the reply to
    /// `session/set_config_option` — is defined by the schema as "the full set
    /// of configuration options", and a `select` must carry its `options`. This
    /// used to merge on the reading that an update could carry only what
    /// changed, which the schema does not allow; what the merge actually did was
    /// keep knobs the agent had withdrawn. `effort` exists only for a model that
    /// supports it, so after switching to one that does not, the composer kept
    /// offering an effort the adapter answered with "Unknown config option".
    ///
    /// Also keeps the model in step: it is one of these options, and reading it
    /// from anywhere else would be a second source that could disagree.
    ///
    /// **And it announces, on every path.** The emit used to sit on the
    /// `config_option_update` branch alone, so a set established by
    /// `session/new` or `session/load` reached nobody: the composer fetches
    /// once when the conversation is opened, which for a session started
    /// lazily — every reopen after a restart — is *before* there is anything to
    /// fetch. The knobs then stayed missing until the agent happened to change
    /// one of its own accord. Announcing here is what makes that unforgettable,
    /// since there is no other way to change the set.
    /// **Except while a session is being imported**, where the conversation
    /// this would name does not exist yet — it is written in the same
    /// transaction as the transcript, once the recital is complete. The model
    /// is still merged, because that is how the imported rows learn which model
    /// answered; only the announcement is held back.
    fn adopt_config(&self, incoming: Vec<protocol::SessionConfigOption>) {
        if let Some(model) = incoming.iter().find_map(|o| o.as_model()) {
            self.set_model(model.to_string());
        }
        if let Ok(mut held) = self.config.lock() {
            *held = incoming;
        }
        if !self.importing() {
            self.emit(ChatStreamEvent::AcpConfig {
                conversation_id: self.conversation_id.clone(),
                config_options: self.config_options().into_iter().map(Into::into).collect(),
            });
        }
    }

    /// Whether this session exists only to be read into a transcript.
    ///
    /// Takes the `replay` lock, which is not reentrant: no caller may already
    /// hold it. Today none does — `absorb`'s gate is a `let` chain whose guard
    /// is dropped at the end of its `if`, and the `match` after it is a
    /// separate statement — but a `adopt_config` moved *into* that gate block
    /// would deadlock rather than fail to compile.
    fn importing(&self) -> bool {
        self.replay.lock().is_ok_and(|r| matches!(*r, Replay::Collect(_)))
    }

    fn set_replay(&self, mode: Replay) {
        if let Ok(mut slot) = self.replay.lock() {
            *slot = mode;
        }
    }

    fn config_options(&self) -> Vec<protocol::SessionConfigOption> {
        self.config.lock().map(|c| c.clone()).unwrap_or_default()
    }

    async fn absorb(&self, notification: SessionNotification) {
        self.heard();
        for effect in mapping::effects_of(notification.update) {
            self.absorb_effect(effect).await;
        }
    }

    async fn absorb_effect(&self, effect: Effect) {
        // The agent reciting rather than answering. Which of the two things
        // that means is [`Replay`]'s to say; this is the one place either is
        // acted on, and both of them end the update's journey here.
        if let Ok(mut replay) = self.replay.lock()
            && !replay.is_live()
        {
            if let Replay::Collect(recital) = &mut *replay
                && effect != Effect::Ignored
            {
                recital.push(effect);
            }
            return;
        }

        // Output with no turn to land on is the agent carrying on by itself —
        // see [`Unprompted`]. These three and nothing else: a usage figure, a
        // title or a config change arrives between turns as a matter of course
        // and is not the agent doing anything. A tool *result* with no turn is
        // an answer to a call nothing here recorded, which no turn opened now
        // could place.
        if matches!(
            effect,
            Effect::Text { .. } | Effect::Reasoning { .. } | Effect::ToolCall { .. }
        ) && self.with_turn(|_| ()).is_none()
        {
            self.open_unprompted().await;
        }

        // Every branch below takes the lock, drops it, and only then emits.
        // Emitting under the lock would put a sink's latency inside a critical
        // section the reader is feeding.
        match effect {
            // The agent echoing back the prompt it was sent. This app wrote
            // that row before the prompt ever reached the adapter, so drawing
            // the echo would show the question twice. Dropped *here* rather
            // than in the mapping because it is a fact about this path: the
            // same update, arriving during an import, is the only record of the
            // question there is.
            Effect::UserText { .. } => {}
            Effect::Text {
                message_id,
                text: chunk,
            } => {
                // Any prose arriving after a tool call — even if a background
                // sibling on that row is still `in_progress` — must open a new
                // row: a single stored row always hydrates `content` *before*
                // `tool_calls`, so leaving post-tool prose on the same row
                // moves the turn's conclusion ahead of its tools and causes
                // `lib/turns.ts` to draw the finished turn as `interrupted`.
                self.rotate_round_if(|row| {
                    row.settled || !row.tool_calls.is_empty() || row.acp_message_id_changed(message_id.as_deref())
                })
                .await;
                let Some(row_message_id) = self.with_turn(|t| {
                    t.row.claim_acp_message_id(message_id);
                    t.row.text.push_str(&chunk);
                    t.row.message_id.clone()
                }) else {
                    return;
                };
                self.emit(ChatStreamEvent::Text {
                    content: chunk,
                    message_id: row_message_id,
                    conversation_id: self.conversation_id.clone(),
                });
            }
            Effect::Reasoning {
                message_id,
                text: chunk,
            } => {
                // Rotate when settled or when the wire `messageId` advances
                // (ACP's explicit boundary). Do not rotate on `message_id: None`
                // while calls are still outstanding, so a thought between
                // parallel tool results stays on the same round.
                self.rotate_round_if(|row| row.settled || row.acp_message_id_changed(message_id.as_deref()))
                    .await;
                let Some(row_message_id) = self.with_turn(|t| {
                    t.row.claim_acp_message_id(message_id);
                    t.row.reasoning.push_str(&chunk);
                    t.row.message_id.clone()
                }) else {
                    return;
                };
                self.emit(ChatStreamEvent::Reasoning {
                    content: chunk,
                    message_id: row_message_id,
                    conversation_id: self.conversation_id.clone(),
                });
            }
            Effect::ToolCall {
                call_id,
                tool_name,
                arguments,
            } => {
                // **Deduplicated before the round is rotated, and the order is
                // the whole of it.** The adapter announces a call twice, and
                // the second announcement can arrive *after* the result — at
                // which point the row is settled. Rotating first empties the
                // row this call is already on, so the repeat finds nothing to
                // match, opens a round of its own and draws a second card that
                // no result will ever close.
                //
                // So: a known id revises where it stands. Only an id nobody has
                // seen is allowed to start the next round — which it must,
                // because a round can end and the next one open with a call and
                // no prose at all. Left joined to the previous row the
                // transcript records `assistant(A, B) → result A → result B`:
                // two calls issued together, when B was in fact decided after
                // seeing A's result. A serial dependency persisted as a
                // parallel one.
                //
                // A `toolCallId` is unique within an ACP session, so the same id
                // twice is one call being announced twice — which the adapter
                // does, from two sources that can arrive in either order, and
                // older ones did without deduplicating at all.
                //
                // The front end deliberately does *not* dedupe by call id
                // (`handleToolCall` pushes regardless: OpenAI-compatible
                // gateways reuse "0" within a turn and two cards there are two
                // calls). That makes this the only place that can tell the
                // difference, and getting it wrong drew every shell command
                // twice — once as the placeholder, once as itself.
                //
                // **Asked of the session, not of the row.** The row is the wrong
                // scope by exactly one boundary: `Call(A) → Result(A) → Call(B)`
                // rotates the round, and a repeat of `A` arriving after that
                // finds a row holding only `B`. See [`Shared::announced`].

                // Nothing to land on, so nothing is recorded as announced
                // either — an id spent between turns must not suppress itself.
                if self.with_turn(|_| ()).is_none() {
                    return;
                }
                match self.announce(&call_id, &tool_name) {
                    // Where it still stands, this fills it in; where the round
                    // holding it has already been written out, `revise` reaches
                    // the stored row instead. That second case is the common
                    // one for the announcement that carries the real arguments,
                    // which is why it may not simply be dropped.
                    Some(false) => {
                        self.revise(&call_id, &tool_name, &arguments).await;
                        return;
                    }
                    Some(true) => {}
                    None => return,
                }

                // Only now, with the id known to be new. Rotate when the row is
                // settled OR has already received at least one tool result: a
                // brand-new call arriving after results landed means the model
                // has started the next round while a background sibling stays
                // `in_progress`.
                self.rotate_round_if(|row| row.settled || !row.results.is_empty()).await;

                let Some((turn_id, message_id)) = self.with_turn(|t| {
                    t.row.tool_calls.push(provider::ToolCall {
                        id: call_id.clone(),
                        name: tool_name.clone(),
                        arguments: arguments.clone(),
                    });
                    (t.turn_id.clone(), t.row.message_id.clone())
                }) else {
                    return;
                };
                self.bind_announced_owner(&call_id, &turn_id, &message_id);
                self.emit(ChatStreamEvent::ToolCall {
                    call_id,
                    tool_name: tool_name.clone(),
                    arguments,
                    message_id,
                    conversation_id: self.conversation_id.clone(),
                });
                self.record_phase(TurnPhase::RunningTool, Some(&tool_name)).await;
            }
            Effect::ToolCallRevised {
                call_id,
                tool_name,
                arguments,
            } => self.revise(&call_id, &tool_name, &arguments).await,
            Effect::ToolResult {
                call_id,
                result,
                outcome,
            } => {
                let outcome = if outcome == ToolOutcome::Error && self.take_denied(&call_id) {
                    ToolOutcome::Denied
                } else {
                    outcome
                };
                enum ToolResultPlacement {
                    OnOpenRow { message_id: String, quiet: bool },
                    OnStoredRow { message_id: String, turn_id: String },
                    Ignored,
                }

                // **Matched by id, never counted.** Fast path checks the open
                // row; if the call was already rotated out to SQLite because a
                // background sibling stayed `in_progress`, fall back to the
                // session-scoped `announced` map and splice the late result
                // directly beneath its owning assistant row.
                let placement = match self.with_turn(|t| {
                    let made_here = t.row.tool_calls.iter().any(|c| c.id == call_id);
                    if !made_here {
                        return None;
                    }
                    let answered = t.row.results.iter().any(|(id, ..)| *id == call_id);
                    if answered {
                        return Some(ToolResultPlacement::Ignored);
                    }
                    t.row.results.push((call_id.clone(), result.clone(), outcome));
                    // Round is over only when every call on it has a result.
                    // Settling on the first one closed the row under a parallel
                    // sibling still outstanding, so a thought between A and B
                    // parked B's result on a new round that never asked for it.
                    let quiet = t
                        .row
                        .tool_calls
                        .iter()
                        .all(|c| t.row.results.iter().any(|(id, ..)| *id == c.id));
                    t.row.settled = quiet;
                    Some(ToolResultPlacement::OnOpenRow {
                        message_id: t.row.message_id.clone(),
                        quiet,
                    })
                }) {
                    Some(Some(placement)) => placement,
                    _ => match self.claim_stored_result_owner(&call_id) {
                        Some((message_id, turn_id)) => ToolResultPlacement::OnStoredRow { message_id, turn_id },
                        None => ToolResultPlacement::Ignored,
                    },
                };

                match placement {
                    ToolResultPlacement::OnOpenRow { message_id, quiet } => {
                        self.mark_announced_answered(&call_id);
                        if quiet {
                            self.record_phase(TurnPhase::Streaming, None).await;
                        }
                        self.emit(ChatStreamEvent::ToolResult {
                            call_id,
                            result,
                            media: Vec::new(),
                            outcome,
                            message_id,
                            conversation_id: self.conversation_id.clone(),
                        });
                    }
                    ToolResultPlacement::OnStoredRow { message_id, turn_id } => {
                        if let Some(spliced) = splice_tool_result(
                            &self.services.db,
                            &self.conversation_id,
                            &turn_id,
                            &message_id,
                            &call_id,
                            &result,
                            2,
                            outcome.as_str(),
                        )
                        .await
                        {
                            self.with_turn(|t| {
                                if t.parent == spliced.replaced_parent {
                                    t.parent = spliced.tool_row_id.clone();
                                }
                            });
                        }
                        self.emit(ChatStreamEvent::ToolResult {
                            call_id,
                            result,
                            media: Vec::new(),
                            outcome,
                            message_id,
                            conversation_id: self.conversation_id.clone(),
                        });
                    }
                    ToolResultPlacement::Ignored => {
                        tracing::debug!(
                            call_id = %call_id,
                            conversation_id = %self.conversation_id,
                            "an ACP tool result matched no outstanding call"
                        );
                    }
                }
            }
            Effect::Plan(items) => self.write_plan(items).await,
            // Reported but not stored. `used`/`size` is how full the context is,
            // which is not what `input_tokens`/`output_tokens` mean, and writing
            // it into those columns would feed a wrong number to everything that
            // reads them — the usage report most of all.
            Effect::Usage { used, size } => {
                // Passed on, still not stored. It is how full the *agent's*
                // window is, which is the only honest thing to show for a
                // hosted conversation — this app's own estimate describes a
                // request it never makes, against a model that is not
                // answering and a limit that is not in force. Writing it into
                // `input_tokens`/`output_tokens` would still be wrong, which is
                // why it travels as an event rather than to a column.
                self.emit(ChatStreamEvent::AcpUsage {
                    conversation_id: self.conversation_id.clone(),
                    used,
                    size,
                });
            }
            // Nothing to do beyond merging: `adopt_config` announces.
            Effect::ConfigOptions(options) => self.adopt_config(options),
            // Not gated on a running turn: an incident noticed between turns
            // (a login that expired, a worker that died) is still one to keep,
            // filed against no turn.
            Effect::SessionNotice(record) => {
                let turn_id = self.with_turn(|t| {
                    if record.severity == AcpNoticeSeverity::Error {
                        t.error_notice = Some(record.title.clone());
                    }
                    t.turn_id.clone()
                });
                self.record_notice(record, turn_id).await;
            }
            Effect::SessionTitle(title) => self.adopt_title(title).await,
            Effect::ToolCallDiff { call_id, diffs } => self.record_diffs(call_id, diffs).await,
            Effect::Ignored => {}
        }
    }

    /// Keep what the agent said an Edit or Write changed, beside the call.
    ///
    /// Two tiers, for the same reason [`Shared::revise`] has two: the call is
    /// on the open row if its round is still being written, and in the
    /// database if the round closed before the refinement arrived — which it
    /// routinely does, since `Call(A) → Result(A) → Call(B)` rotates the round
    /// and the refinement for `A` comes after its result. The open row's copy
    /// is written out with the row by `write_row`; the stored path writes at
    /// once. Either way the card learns of it through one event naming the
    /// row it landed on.
    async fn record_diffs(&self, call_id: String, diffs: Vec<ToolCallDiff>) {
        let on_open_row = self.with_turn(|t| {
            let here = !t.row.written && t.row.tool_calls.iter().any(|c| c.id == call_id);
            here.then(|| {
                t.row.diffs.insert(call_id.clone(), diffs.clone());
                t.row.message_id.clone()
            })
        });
        let message_id = match on_open_row {
            Some(Some(message_id)) => Some(message_id),
            _ => match self.with_turn(|t| t.turn_id.clone()) {
                Some(turn_id) => {
                    let found = self
                        .services
                        .db
                        .write(async |tx| {
                            crate::db::sea::ops::message::record_tool_diffs_for_call(tx, &turn_id, &call_id, &diffs)
                                .await
                        })
                        .await;
                    // Logged, never fatal: what is lost is one card's gutter.
                    match found {
                        Ok(row) => row,
                        Err(e) => {
                            tracing::debug!(error = %e, "could not store an ACP tool diff");
                            None
                        }
                    }
                }
                None => None,
            },
        };
        let Some(message_id) = message_id else {
            return;
        };
        self.emit(ChatStreamEvent::ToolCallDiff {
            conversation_id: self.conversation_id.clone(),
            message_id,
            call_id,
            diffs,
        });
    }

    /// Keep an incident the adapter reported, and say so if it is new.
    ///
    /// `turn_id` is passed rather than read off the turn because one caller —
    /// `finish`, reading the record off the prompt's own reply — runs after
    /// the turn state has been taken, while the turn it belongs to is still
    /// known. `None` files a session-scoped incident.
    ///
    /// Announced only when the write changed something: a replayed revision
    /// is the adapter repeating itself, and the frontend already holds it.
    /// Held back during an import, where the conversation does not exist yet.
    async fn record_notice(&self, record: mapping::SessionNoticeRecord, turn_id: Option<String>) {
        let now = now_ms();
        let notice = crate::db::entity::acp_session_notice::Model {
            id: uuid::Uuid::new_v4().to_string(),
            conversation_id: self.conversation_id.clone(),
            turn_id,
            notice_id: record.notice_id,
            revision: i32::try_from(record.revision).unwrap_or(i32::MAX),
            category: record.category,
            severity: record.severity,
            title: record.title,
            details: record.details,
            reason: record.reason,
            actions: crate::db::types::Json(record.actions),
            created_at: now,
            updated_at: now,
        };
        let written = self
            .services
            .db
            .write(async |tx| crate::db::sea::ops::acp_session_notice::upsert_if_newer(tx, notice).await)
            .await;
        let row = match written {
            Ok(Some(row)) => row,
            Ok(None) => return,
            Err(error) => {
                tracing::warn!(%error, conversation_id = %self.conversation_id, "could not record an ACP notice");
                return;
            }
        };
        match AcpSessionNoticeEvent::try_from(row) {
            Ok(notice) => {
                tracing::info!(
                    conversation_id = %self.conversation_id,
                    notice_id = %notice.notice_id,
                    revision = notice.revision,
                    category = notice.category.as_str(),
                    severity = notice.severity.as_str(),
                    "ACP session notice"
                );
                if !self.importing() {
                    self.emit(ChatStreamEvent::AcpNotice {
                        conversation_id: self.conversation_id.clone(),
                        notice,
                    });
                }
            }
            Err(error) => tracing::warn!(%error, "an ACP notice was written but could not be read back"),
        }
    }

    /// Take the agent's name for this conversation — over a placeholder, or
    /// over its own earlier name, and over nothing else.
    ///
    /// The sidebar refetches on `conversation-updated`, which `finish` emits
    /// unconditionally at the end of every turn; the title lands before that
    /// because the adapter publishes it before it answers the prompt. Emitted
    /// here as well for the case where it does not.
    async fn adopt_title(&self, title: String) {
        // An import already took the title `session/list` reported, and the
        // conversation it would name does not exist yet.
        if self.importing() {
            return;
        }
        let previous = self
            .agent_title
            .lock()
            .ok()
            .and_then(|mut slot| slot.replace(title.clone()));
        let placeholder = self.placeholder_title.clone();
        // The current title read under the lock the new one is written under.
        let conversation_id = &self.conversation_id;
        let written = self
            .services
            .db
            .write(async |tx| {
                let Some(current) = crate::db::sea::ops::conversation::get(tx, conversation_id).await? else {
                    return Ok(false);
                };
                let current = current.title;
                let nobodys = match current.as_deref() {
                    None => true,
                    Some(current) => current == placeholder || Some(current) == previous.as_deref(),
                };
                if !nobodys || current.as_deref() == Some(title.as_str()) {
                    return Ok::<bool, crate::db::sea::DbErr>(false);
                }
                crate::db::sea::ops::conversation::update_title(tx, conversation_id, &title, now_ms()).await?;
                Ok(true)
            })
            .await;
        match written {
            Ok(true) => {
                tracing::info!(conversation_id = %self.conversation_id, "adopted the agent's title");
                let _ = self.services.events.emit_conversation_updated(&self.conversation_id);
            }
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(%error, conversation_id = %self.conversation_id, "could not adopt the agent's title")
            }
        }
    }

    /// Land a finished round atomically in one write transaction: the assistant
    /// row, its tool diffs (savepoint), and all of its tool results (each in a
    /// savepoint so a single refused tool row does not lose the round).
    ///
    /// Returns the id of the last row written, which is what the next one hangs
    /// off. A failed tool-result write leaves the chain on the last row that did
    /// land, for the same reason a native turn does — the tool already ran, so
    /// the row is worth less than the turn.
    async fn write_row(&self, turn_id: &str, parent: &str, row: &OpenRow) -> String {
        let tool_calls_json = (!row.tool_calls.is_empty()).then(|| serialize_tool_calls_openai(&row.tool_calls));
        let usage = MessageUsage::default();
        let timing = crate::db::models::message::StreamTiming::default();
        let conversation_id = &self.conversation_id;

        match self
            .services
            .db
            .write(async |tx| {
                complete_assistant_in(
                    tx,
                    &row.message_id,
                    &row.text,
                    (!row.reasoning.is_empty()).then_some(row.reasoning.as_str()),
                    tool_calls_json.as_deref(),
                    None,
                    // Nothing to declare, and nothing this path could declare: the
                    // tokens went to whatever `claude` is signed in as and no figure
                    // here would be about a request this app made. Written as the
                    // default rather than five `None`s so that a column added to the
                    // usage struct does not have to be echoed by a module that has no
                    // opinion about any of them.
                    &usage,
                    None,
                    timing,
                )
                .await?;

                // Beside the row, in the same transaction under a savepoint. A
                // refused write here is one card's gutter and the pre-overwrite
                // text of a diff — logged, not counted against the turn, the
                // same class as a stored revision.
                if !row.diffs.is_empty()
                    && let Err(e) = tx
                        .nested(async |tx| {
                            for (call_id, hunks) in &row.diffs {
                                crate::db::sea::ops::message::record_tool_diffs(tx, &row.message_id, call_id, hunks)
                                    .await?;
                            }
                            Ok::<(), crate::db::sea::DbErr>(())
                        })
                        .await
                {
                    tracing::warn!(error = %e, "could not store an ACP row's tool diffs");
                }

                let mut last = row.message_id.clone();
                for (call_id, output, outcome) in &row.results {
                    match tx
                        .nested(async |tx| {
                            append_tool_result_in(
                                tx,
                                conversation_id,
                                turn_id,
                                call_id,
                                output,
                                2,
                                outcome.as_str(),
                                Some(&last),
                            )
                            .await
                        })
                        .await
                    {
                        Ok(id) => last = id,
                        Err(e) => tracing::error!("failed to persist tool result: {e}"),
                    }
                }
                Ok::<String, crate::db::sea::DbErr>(last)
            })
            .await
        {
            Ok(last) => last,
            Err(e) => {
                tracing::error!(error = %e, "could not store an ACP assistant row");
                // Counted, not just logged. What the reader saw stream past is now
                // in no database, and every later row still lands — so the
                // transcript reloads well-formed with a paragraph missing and
                // nothing to say so. `finish` reads this and refuses to call the
                // turn `Done`, exactly as it does for a dropped update.
                self.unwritten_rows.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                parent.to_string()
            }
        }
    }

    /// Write the rows owed to messages steered into this turn in one atomic
    /// write transaction, and say what the next round hangs off.
    ///
    /// Called immediately after a round is written out, which is the only place
    /// in a turn where the chain has exactly one loose end. Each steered row
    /// and its `queue::attach_message` link commit inside the same savepoint so
    /// a failure never leaves a transcript row detached from its queue item,
    /// and `UserMessage` events emit only after the transaction commits.
    async fn write_interjections(&self, turn_id: &str, parent: &str, interjected: &[Interjection]) -> String {
        if interjected.is_empty() {
            return parent.to_string();
        }
        let conversation_id = &self.conversation_id;
        let committed = self
            .services
            .db
            .write(async |tx| {
                let mut last = parent.to_string();
                let mut written: Vec<(String, String)> = Vec::with_capacity(interjected.len());
                for item in interjected {
                    // The same write a native turn's steering uses, and for the same
                    // reason: a user row, filed under the turn it was said *to* rather
                    // than the one it causes, because that is where the agent read it.
                    match tx
                        .nested(async |tx| {
                            let id = write_steering_in(
                                tx,
                                conversation_id,
                                turn_id,
                                &item.text,
                                None,
                                Some(&last),
                                SteeringRole::User,
                                crate::util::now_ms(),
                            )
                            .await?;
                            crate::db::sea::ops::queue::attach_message(tx, &item.queue_id, &id).await?;
                            Ok::<String, crate::db::sea::DbErr>(id)
                        })
                        .await
                    {
                        Ok(id) => {
                            written.push((id.clone(), item.text.clone()));
                            last = id;
                        }
                        // The agent has it either way — this is the transcript's copy.
                        // Losing it leaves an answer that changes direction for no
                        // visible reason, which is worth a loud log and not worth
                        // ending a turn over.
                        Err(e) => {
                            tracing::error!(error = %e, "an interjection reached the agent but not the transcript")
                        }
                    }
                }
                Ok::<(String, Vec<(String, String)>), crate::db::sea::DbErr>((last, written))
            })
            .await;

        match committed {
            Ok((last, written)) => {
                for (id, text) in written {
                    self.emit(ChatStreamEvent::UserMessage {
                        message_id: id,
                        content: text,
                        conversation_id: self.conversation_id.clone(),
                    });
                }
                last
            }
            Err(e) => {
                tracing::error!(error = %e, "interjections reached the agent but could not commit to the transcript");
                parent.to_string()
            }
        }
    }

    /// Close the current round and open the next one when `should_rotate` holds.
    ///
    /// Called before prose, thinking or a new tool call is recorded so a turn
    /// with tools keeps the row-per-round shape a native turn writes — even
    /// when a background tool call stays `in_progress` across later rounds.
    async fn rotate_round_if(&self, should_rotate: impl FnOnce(&OpenRow) -> bool) {
        // Decided and taken in one critical section: nothing may land on a row
        // that is already being written out.
        let taken = self
            .with_turn(|t| {
                if t.row.written || t.row.is_empty() || !should_rotate(&t.row) {
                    return None;
                }
                let carried = OpenRow::new(t.row.message_id.clone());
                Some((
                    t.turn_id.clone(),
                    t.parent.clone(),
                    std::mem::replace(&mut t.row, carried),
                    std::mem::take(&mut t.interjected),
                    t.trigger,
                ))
            })
            .flatten();
        let Some((turn_id, parent, finished, interjected, trigger)) = taken else {
            return;
        };

        let last = self.write_row(&turn_id, &parent, &finished).await;
        // A round boundary is the one place in a turn where the chain has a
        // single loose end, which is what a steered message needs to hang off.
        let last = self.write_interjections(&turn_id, &last, &interjected).await;

        let model = self.model();
        match begin_assistant(
            &self.services.db,
            &self.conversation_id,
            &turn_id,
            (None, Some(self.provider_label.as_str())),
            &model,
            Some(&last),
        )
        .await
        {
            Ok(id) => {
                self.with_turn(|t| {
                    t.row = OpenRow::new(id.clone());
                    t.parent = last;
                });
                // Same event a native turn sends at the top of every round; it
                // is what makes the front end start a new bubble rather than
                // append to the one that just closed.
                self.emit(ChatStreamEvent::MessageStart {
                    message_id: id,
                    turn_id: turn_id.clone(),
                    conversation_id: self.conversation_id.clone(),
                    trigger,
                    model_id: Some(model),
                });
            }
            // The database is not answering, which the rest of this turn is
            // going to keep discovering. Stop here rather than carry on writing
            // into a row that has already been completed — that would replace
            // what was just stored with what comes next. The turn is cancelled
            // so it ends down the ordinary path and reports the failure.
            Err(e) => {
                tracing::error!(error = %e, "could not open the next ACP round");
                self.with_turn(|t| {
                    t.parent = last;
                    t.row.written = true;
                    t.cancel.cancel();
                });
            }
        }
    }

    /// Record where in a turn this session is, for whoever finds the row after
    /// a crash.
    ///
    /// Written *before* the thing it describes, which is the whole point: what
    /// is stored when the process dies is where it died. `RunningTool` is the
    /// one that earns this — the agent had started a call and no result was
    /// recorded, so whatever it does may already be done. Without it a hosted
    /// turn killed mid-`Bash` reports as "stopped part way through writing a
    /// reply", the mildest of the four, when it is the most dangerous.
    ///
    /// The tool ran in the adapter rather than here, but the fact being
    /// recorded is the same one: a call was announced and never came back.
    async fn record_phase(&self, phase: TurnPhase, tool: Option<&str>) {
        let Some(turn_id) = self.with_turn(|t| t.turn_id.clone()) else {
            return;
        };
        let written = self
            .services
            .db
            .write(async |tx| crate::db::sea::ops::turn::set_phase(tx, &turn_id, phase, tool, now_ms()).await)
            .await;
        // Logged, never fatal. A phase that did not land costs a vaguer warning
        // after a crash that may not happen; a turn ended over it costs the
        // answer somebody is reading.
        if let Err(e) = written {
            tracing::debug!(error = %e, "could not record an ACP turn phase");
        }
    }

    /// Fill in a call that was announced before it knew what it was.
    ///
    /// Both the stored row and the card on screen: the row because that is what
    /// a reload rebuilds from, the card because otherwise it keeps saying
    /// "Terminal" with no arguments for the life of the conversation.
    ///
    /// Only ever *adds* information. A revision that arrived without arguments
    /// would otherwise blank the ones already shown — the adapter sends plain
    /// progress beats on the same shape, and those are the majority.
    ///
    /// **Two places to look, and the second one is not an edge case.** The open
    /// row is the fast path. But the two announcements come from two sources
    /// that arrive in either order, and `Call(A) {} → Result(A) → Call(B)`
    /// closes the round holding `A` — so the one carrying its real arguments
    /// can land after the row is already in the database. Stopping at the open
    /// row leaves `{}` in the transcript and in the audit copy for ever, which
    /// reads as a call that genuinely took no arguments.
    async fn revise(&self, call_id: &str, tool_name: &str, arguments: &str) {
        let name = (!tool_name.is_empty()).then_some(tool_name);
        let args = (!(arguments.trim().is_empty() || arguments == "{}")).then_some(arguments);
        if name.is_none() && args.is_none() {
            // An ordinary progress beat. Nothing to add, and nothing worth a
            // database scan — these arrive throughout a long call.
            return;
        }

        let updated = self.with_turn(|t| {
            let call = t.row.tool_calls.iter_mut().find(|c| c.id == call_id)?;
            if let Some(name) = name {
                call.name = name.to_string();
            }
            if let Some(args) = args {
                call.arguments = args.to_string();
            }
            Some((call.name.clone(), call.arguments.clone(), t.row.message_id.clone()))
        });

        let landed = match updated {
            Some(Some((tool_name, arguments, message_id))) => Some((message_id, tool_name, arguments)),
            // Either no turn is running, or the round this call belongs to has
            // been written out. Only the second is worth chasing, and it needs
            // the turn id to bound the search.
            _ => match self.with_turn(|t| t.turn_id.clone()) {
                Some(turn_id) => self.revise_stored(&turn_id, call_id, name, args).await,
                None => None,
            },
        };

        let Some((message_id, tool_name, arguments)) = landed else {
            return;
        };
        self.emit(ChatStreamEvent::ToolCallRevised {
            call_id: call_id.to_string(),
            tool_name,
            arguments,
            message_id,
            conversation_id: self.conversation_id.clone(),
        });
    }

    /// The half of [`Shared::revise`] that reaches a row already stored.
    async fn revise_stored(
        &self,
        turn_id: &str,
        call_id: &str,
        tool_name: Option<&str>,
        arguments: Option<&str>,
    ) -> Option<(String, String, String)> {
        let found = self
            .services
            .db
            .write(async |tx| {
                crate::db::sea::ops::message::revise_tool_call(tx, turn_id, call_id, tool_name, arguments).await
            })
            .await;

        // Logged, never fatal. What is lost is the arguments on one card, which
        // is what was already lost before this path existed.
        match found {
            Ok(row) => row,
            Err(e) => {
                tracing::debug!(error = %e, "could not fill in a stored ACP tool call");
                None
            }
        }
    }

    /// Mirror the agent's plan into the todo list.
    ///
    /// Goes straight to `replace_active_list` rather than through the
    /// `update_todos` tool: that one also retires an approved plan once every
    /// step is done, and an ACP session has no plan of this app's to retire.
    async fn write_plan(&self, items: Vec<mapping::PlanItem>) {
        use crate::db::models::todo::ItemStatus;
        use crate::db::sea::ops::todo::TodoItemSpec;

        let items: Vec<TodoItemSpec> = items
            .into_iter()
            .map(|item| TodoItemSpec {
                // ACP has no present-continuous form, and the todo bar shows
                // that one while a step runs. Repeating the content reads
                // slightly wrong; leaving it blank leaves the bar empty.
                active_form: item.content.clone(),
                content: item.content,
                status: ItemStatus::parse(&item.status).unwrap_or(ItemStatus::Pending),
            })
            .collect();
        if items.is_empty() {
            return;
        }

        let written = self
            .services
            .db
            .write(async |tx| {
                crate::db::sea::ops::todo::replace_active_list(
                    tx,
                    &self.conversation_id,
                    "Claude Code",
                    &items,
                    now_ms(),
                )
                .await
            })
            .await;
        if let Err(e) = written {
            tracing::warn!(error = %e, "could not store the agent's plan");
        }
    }

    /// Where an inbound question can draw its card, if a turn is running.
    ///
    /// The peer this handler belongs to, while it is still there.
    fn peer(&self) -> Option<Arc<Peer>> {
        self.peer.get().and_then(Weak::upgrade)
    }

    /// Note that the adapter said something, for an unprompted turn's
    /// watchdog.
    fn heard(&self) {
        self.with_turn(|t| {
            if let Some(unprompted) = &mut t.unprompted {
                unprompted.last_heard = Instant::now();
            }
        });
    }

    /// One of the SDK messages [`protocol::SessionMeta`] subscribes to.
    async fn on_sdk_message(&self, message: protocol::SdkMessage) {
        // A recital is history, and none of this is about history. The load
        // does not replay these today; the gate is so that it cannot matter.
        if !self.replay.lock().is_ok_and(|r| r.is_live()) {
            return;
        }
        self.heard();
        match message {
            // Inside a turn the completion is part of that turn — the adapter
            // holds a prompt open for background agents it spawned, and the
            // answer to their completion is that prompt's own. Outside one, it
            // is what the next unprompted turn is answering.
            protocol::SdkMessage::TaskNotification { task_id, status } => {
                tracing::info!(
                    conversation_id = %self.conversation_id,
                    task_id = %task_id,
                    status = %status,
                    "Claude Code reported a background task finished"
                );
                if self.with_turn(|_| ()).is_none()
                    && let Ok(mut slot) = self.woken_by.lock()
                {
                    *slot = Some(task_id);
                }
            }
            protocol::SdkMessage::SessionStateChanged {
                state: protocol::SdkSessionState::Idle,
            } => {
                // Only an unprompted turn is ended here. A prompted one ends
                // when its `session/prompt` is answered — and measured, its own
                // `idle` arrives *after* that answer, by which time `finish` has
                // taken it or is about to. Ending it here as well would race
                // `finish` for the same state.
                self.close_unprompted(Ending::Idle, None).await;
                // A completion whose cycle said nothing opened no turn, and
                // must not name a later one.
                if let Ok(mut slot) = self.woken_by.lock() {
                    *slot = None;
                }
            }
            // `running` does not open a turn, and that is deliberate: a turn
            // opens on the first thing worth drawing. After a stop the adapter
            // swallows a cycle's output until the next prompt while still
            // reporting its states, so opening here would leave an empty
            // bubble for every background task that finishes in that window.
            protocol::SdkMessage::SessionStateChanged { .. } => {}
        }
    }

    /// Open a turn for output nobody prompted, if one can be.
    ///
    /// Returns whether a turn is running afterwards — this one, or one that
    /// got there first. `false` leaves the output with nowhere to go, which is
    /// what happens when something else holds the conversation: a `!` command,
    /// or a prompt this app is in the middle of sending.
    async fn open_unprompted(&self) -> bool {
        let _opening = self.opening.lock().await;
        if self.with_turn(|_| ()).is_some() {
            return true;
        }
        if !self.replay.lock().is_ok_and(|r| r.is_live()) {
            return false;
        }

        let turn_id = uuid::Uuid::new_v4().to_string();
        let cancel = CancellationToken::new();
        let lease = match Arc::clone(&self.services.turns).try_acquire_turn_with(
            &self.conversation_id,
            TurnOrigin::Acp,
            turn_id.clone(),
            cancel.clone(),
        ) {
            Ok(lease) => lease,
            Err(busy) => {
                tracing::warn!(
                    %busy,
                    conversation_id = %self.conversation_id,
                    "Claude Code carried on by itself while the conversation was busy; that output is not shown"
                );
                return false;
            }
        };

        // Hung off the head, as a prompt's row would be. A conversation with no
        // head has had no prompt, so there is nothing for the agent to be
        // carrying on from — and nothing sensible to hang a row off.
        let head = crate::db::sea::ops::conversation::get(&self.services.db, &self.conversation_id)
            .await
            .map(|conversation| conversation.and_then(|c| c.head_message_id))
            .map_err(|e| e.to_string());
        let head = match head {
            Ok(Some(head)) => head,
            Ok(None) => {
                tracing::warn!(conversation_id = %self.conversation_id, "unprompted output in a conversation with no messages");
                return false;
            }
            Err(error) => {
                tracing::warn!(%error, conversation_id = %self.conversation_id, "could not read where to put unprompted output");
                return false;
            }
        };

        let woken_by = self.woken_by.lock().ok().and_then(|mut slot| slot.take());
        let trigger = if woken_by.is_some() {
            TurnTrigger::TaskCompletion
        } else {
            TurnTrigger::AgentAutonomous
        };
        if let Err(error) = crate::agent::turn_record::begin_triggered(
            &self.services.db,
            &turn_id,
            &self.conversation_id,
            TurnOrigin::Acp,
            None,
            trigger,
            woken_by.as_deref(),
        )
        .await
        {
            tracing::warn!(%error, conversation_id = %self.conversation_id, "could not record an unprompted turn");
            return false;
        }
        let model = self.model();
        let message_id = match begin_assistant(
            &self.services.db,
            &self.conversation_id,
            &turn_id,
            (None, Some(self.provider_label.as_str())),
            &model,
            Some(&head),
        )
        .await
        {
            Ok(id) => id,
            Err(error) => {
                tracing::error!(%error, conversation_id = %self.conversation_id, "could not open an unprompted turn's row");
                crate::agent::turn_record::finish(&self.services.db, &turn_id, TurnStatus::Failed, Some(&error)).await;
                return false;
            }
        };

        if let Some(bridge) = &self.bridge {
            bridge.begin_turn(&turn_id, Some(&message_id), cancel.clone());
        }
        let dropped_before = self.peer().map(|p| p.dropped_notifications()).unwrap_or(0);
        if let Ok(mut slot) = self.turn.lock() {
            *slot = Some(TurnState {
                turn_id: turn_id.clone(),
                cancel,
                row: OpenRow::new(message_id.clone()),
                parent: head,
                interjected: Vec::new(),
                error_notice: None,
                trigger,
                unprompted: Some(Unprompted {
                    lease,
                    dropped_before,
                    last_heard: Instant::now(),
                }),
            });
        }
        tracing::info!(
            conversation_id = %self.conversation_id,
            turn_id = %turn_id,
            trigger = trigger.as_str(),
            task_id = woken_by.as_deref().unwrap_or(""),
            "Claude Code started a turn by itself"
        );
        self.emit(ChatStreamEvent::MessageStart {
            message_id,
            turn_id: turn_id.clone(),
            conversation_id: self.conversation_id.clone(),
            trigger,
            model_id: Some(model),
        });
        self.watch(turn_id);
        true
    }

    /// End the unprompted turn, if that is what is running.
    ///
    /// `only` names the turn the caller means, for the watchdog, which must
    /// not end a turn that opened after the one it was watching. A prompted
    /// turn is never touched: `finish` owns it.
    ///
    /// The tail of `finish`, minus everything a reply would have said.
    async fn close_unprompted(&self, ending: Ending, only: Option<&str>) {
        let state = self.turn.lock().ok().and_then(|mut slot| {
            let ours = slot
                .as_ref()
                .is_some_and(|t| t.unprompted.is_some() && only.is_none_or(|id| id == t.turn_id));
            if ours { slot.take() } else { None }
        });
        let Some(mut state) = state else {
            return;
        };
        let Some(unprompted) = state.unprompted.take() else {
            return;
        };
        let turn_id = state.turn_id.clone();

        if let Some(bridge) = &self.bridge {
            bridge.end_turn(&turn_id);
        }
        // Releases anything still waiting on a person, as `finish` does.
        state.cancel.cancel();
        let retired = crate::approval::retire_turn(&self.services, &turn_id, crate::approval::RetireCause::TurnGone);
        if retired > 0 {
            tracing::debug!(retired, turn_id, "dropped approvals nobody was left to answer");
        }

        let last = if state.row.written {
            state.parent.clone()
        } else {
            self.write_row(&turn_id, &state.parent, &state.row).await
        };
        self.write_interjections(&turn_id, &last, &state.interjected).await;

        let (status, reason, error) = match ending {
            Ending::Idle | Ending::Quiet => (TurnStatus::Done, ChatStopReason::EndTurn, None),
            Ending::Stopped => (TurnStatus::Cancelled, ChatStopReason::Cancelled, None),
            Ending::AdapterGone => (
                TurnStatus::Failed,
                ChatStopReason::Error,
                Some("Claude Code stopped while it was working on its own.".to_string()),
            ),
        };
        let lost = self
            .peer()
            .map(|p| p.dropped_notifications())
            .unwrap_or(unprompted.dropped_before)
            .saturating_sub(unprompted.dropped_before);
        let unwritten = self.unwritten_rows.swap(0, std::sync::atomic::Ordering::Relaxed);
        let (status, reason, error) = incomplete_unless_whole(status, reason, error, lost, unwritten);
        if ending == Ending::Quiet {
            tracing::warn!(
                conversation_id = %self.conversation_id,
                turn_id,
                "an unprompted turn went quiet without Claude Code saying it was done; ended it"
            );
        }
        tracing::info!(
            conversation_id = %self.conversation_id,
            turn_id,
            status = status.as_str(),
            "an unprompted turn ended"
        );

        crate::agent::turn_record::finish(&self.services.db, &turn_id, status, error.as_deref()).await;
        self.emit(ChatStreamEvent::Stop {
            reason,
            message_id: Some(state.row.message_id),
            turn_id: turn_id.clone(),
            conversation_id: self.conversation_id.clone(),
            input_tokens: Some(0),
            output_tokens: Some(0),
        });
        let _ = self.services.events.emit_conversation_updated(&self.conversation_id);
        drop(unprompted.lease);

        // What was typed while the agent worked waits for exactly this, as it
        // would behind a prompted turn — and for the same reason, a turn that
        // did not reach an ending holds it instead.
        match status {
            TurnStatus::Done => crate::agent::queue::pump_later(&self.services, &self.conversation_id),
            _ => crate::agent::queue::hold(&self.services, &self.conversation_id).await,
        }
    }

    /// Keep an eye on an unprompted turn, for the endings nothing announces.
    ///
    /// A prompted turn is ended by its reply, and a reply always comes — the
    /// peer fails every pending request when the adapter dies. An unprompted
    /// one has only `idle`, which a dead adapter never sends and a CLI that
    /// changes its cadence might not. Left open, it would hold the lease and
    /// queue every message typed after it for ever.
    fn watch(&self, turn_id: String) {
        let Some(me) = self.me.upgrade() else {
            return;
        };
        let me = Arc::downgrade(&me);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(WATCH_EVERY).await;
                let Some(shared) = me.upgrade() else {
                    return;
                };
                let adapter_alive = shared.peer().is_some_and(|p| p.is_alive());
                let asking = shared
                    .services
                    .approvals
                    .lock()
                    .values()
                    .any(|pending| pending.turn_id == turn_id);
                let verdict = shared
                    .with_turn(|t| {
                        let unprompted = t.unprompted.as_ref().filter(|_| t.turn_id == turn_id)?;
                        if !adapter_alive {
                            return Some(Some(Ending::AdapterGone));
                        }
                        let outstanding = t
                            .row
                            .tool_calls
                            .iter()
                            .any(|c| !t.row.results.iter().any(|(id, ..)| *id == c.id));
                        let quiet = unprompted.last_heard.elapsed() >= QUIET_FOR && !outstanding && !asking;
                        Some(quiet.then_some(Ending::Quiet))
                    })
                    .flatten();
                match verdict {
                    // Gone, or replaced by another turn.
                    None => return,
                    Some(None) => {}
                    Some(Some(ending)) => {
                        shared.close_unprompted(ending, Some(&turn_id)).await;
                        return;
                    }
                }
            }
        });
    }

    /// Both things the agent can stop to ask about — a permission and an
    /// elicitation — need the same three facts and neither may hold the lock
    /// across the wait that follows, which is minutes long.
    ///
    /// When `call_id` is supplied and was already placed onto an assistant row
    /// (including an earlier row rotated out behind a background call), target
    /// that exact row so the card on screen always receives the prompt.
    fn turn_context_for_call(&self, call_id: Option<&str>) -> Option<approvals::TurnContext> {
        let owner_message_id = call_id.and_then(|id| self.announced_message_id(id));
        self.turn.lock().ok().and_then(|t| {
            t.as_ref().map(|t| approvals::TurnContext {
                turn_id: t.turn_id.clone(),
                assistant_message_id: owner_message_id.unwrap_or_else(|| t.row.message_id.clone()),
                cancel: t.cancel.clone(),
                plan_reviews: Arc::clone(&self.plan_reviews),
            })
        })
    }

    fn turn_context(&self) -> Option<approvals::TurnContext> {
        self.turn_context_for_call(None)
    }
}

#[async_trait::async_trait]
impl Handler for Shared {
    async fn notification(&self, method: String, params: serde_json::Value) {
        match method.as_str() {
            "session/update" => match serde_json::from_value::<SessionNotification>(params) {
                Ok(notification) => self.absorb(notification).await,
                Err(e) => tracing::debug!(error = %e, "could not read a session/update"),
            },
            // Only ever the two messages `SessionMeta` asked for. Unreadable is
            // loud rather than quiet: it is what ends an unprompted turn, and a
            // shape that moved would leave every one of them to the watchdog.
            "_claude/sdkMessage" => match serde_json::from_value::<protocol::SdkMessageParams>(params) {
                Ok(forwarded) => self.on_sdk_message(forwarded.message).await,
                Err(e) => tracing::warn!(error = %e, "could not read a forwarded SDK message"),
            },
            _ => tracing::debug!(method, "an ACP notification this client does not handle"),
        }
    }

    async fn request(&self, method: String, params: serde_json::Value) -> Result<serde_json::Value, String> {
        match method.as_str() {
            "session/request_permission" => {
                let mut params: protocol::RequestPermissionParams =
                    serde_json::from_value(params).map_err(|e| e.to_string())?;
                // The call's name, when the request does not carry one — which
                // for an AIR client it never does. Without it the approval is
                // labelled with the command line, a top-level ExitPlanMode
                // misses the plan review, and a Read is not recognised as a read.
                self.name_from_announcement(&mut params.tool_call);
                // The agent asking while nothing is running is the agent
                // working by itself — see [`Unprompted`]. It is asked like any
                // other question, on a turn of its own. This used to refuse,
                // and a refusal here is `cancelled`, which aborts the call.
                self.heard();
                let call_id = params.tool_call.tool_call_id.clone();
                if self.turn_context().is_none() {
                    self.open_unprompted().await;
                }
                match self.turn_context_for_call(Some(&call_id)) {
                    Some(context) => {
                        let answer = approvals::ask(&self.services, &self.conversation_id, &context, params).await?;
                        if answer.denied {
                            self.mark_denied(&call_id);
                        }
                        Ok(answer.reply)
                    }
                    // No turn could be opened for it — something else holds the
                    // conversation. Refusing beats hanging the adapter on a
                    // card that will never appear.
                    None => {
                        tracing::warn!("an ACP permission request arrived with no turn running");
                        Ok(protocol::permission_cancelled())
                    }
                }
            }
            // The agent asking a question rather than for permission. Drawn as
            // this app's own `ask_user` form — see `elicitation`, which also
            // explains why declaring the capability behind this is what makes
            // `AskUserQuestion` exist at all.
            "elicitation/create" => {
                let params: protocol::CreateElicitationParams =
                    serde_json::from_value(params).map_err(|e| e.to_string())?;
                let call_id = params.tool_call_id.clone();
                self.heard();
                if self.turn_context().is_none() {
                    self.open_unprompted().await;
                }
                match self.turn_context_for_call(call_id.as_deref()) {
                    Some(context) => elicitation::ask(&self.services, &self.conversation_id, &context, params).await,
                    // A question nobody can be shown is one the agent should
                    // carry on without, rather than one it should abandon the
                    // turn over — the opposite of the arm above, and
                    // `elicitation` says why.
                    None => {
                        tracing::warn!("an ACP elicitation arrived with no turn running");
                        Ok(protocol::elicitation_declined())
                    }
                }
            }
            // `fs/*` and `terminal/*` land here while those capabilities are
            // declared unsupported. An agent should not send them; one that
            // does gets a refusal rather than silence.
            other => Err(format!("`{other}` is not supported by this client")),
        }
    }
}

/// What a turn is carrying that has to be settled once the agent has read it.
///
/// Held together because they settle together and on the same evidence — a
/// `session/prompt` that came back at all, whatever its stop reason. Anything
/// weaker settles nothing: a turn can assemble this and then die on a pipe that
/// closed, having told nobody. Anything stronger settles too little: a turn the
/// user stopped after two seconds still delivered the prompt that carried this.
#[derive(Default)]
struct Owed {
    turns: Option<crate::agent::interrupted::Report>,
    queued: Option<crate::agent::queue::Doubtful>,
    /// Shell output is already part of native provider history. Hosted ACP
    /// sessions keep their own history, so an undelivered result has to ride
    /// the next `session/prompt` and receive its own acknowledgement ledger.
    shell: Option<PendingShellContext>,
    /// One-shot notice when an existing ACP conversation is attached to the
    /// agent board without a worktree. Delivered in front of the next prompt
    /// and settled in `board_tasks.attached_notified_at` once the adapter reads it.
    board_attached: Option<PendingBoardAttach>,
    /// The agent cannot see the conversation it is answering into.
    ///
    /// Not a ledger like the other two — there is nothing to write down, only
    /// something to say once. It settles with them because it settles on the
    /// same evidence and forgetting to clear it would repeat the notice on
    /// every turn for the life of the session.
    memory_lost: bool,
    /// The tool bridge was promised and is not there.
    ///
    /// Same shape as `memory_lost` and for the same reason: something to say
    /// exactly once, cleared only once a prompt carrying it came back.
    tools_lost: bool,
}

struct PendingShellContext {
    item_ids: Vec<String>,
    rendered: String,
}

struct PendingBoardAttach {
    task_id: String,
    rendered: String,
}

const MAX_ACP_PENDING_SHELL_ITEMS: usize = 4;
const MAX_ACP_PENDING_SHELL_BYTES: usize = 128 * 1024;

fn bounded_pending_shell_context(
    candidates: &[crate::db::entity::message_context_item::Model],
) -> Result<Option<PendingShellContext>, String> {
    let mut item_ids = Vec::new();
    let mut rendered = Vec::new();
    let mut bytes = 0usize;
    for item in candidates {
        if item_ids.len() >= MAX_ACP_PENDING_SHELL_ITEMS {
            break;
        }
        let body = crate::workspace::reference::render_context_item(
            item.kind,
            item.display_path.as_deref(),
            item.line_start,
            item.line_end,
            &item.content,
            item.truncated.get(),
        );
        let message = provider::ChatMessage::user_provided_context(&body);
        let wire = provider::render_message(&message, provider::SenderRendering::Prefix)
            .expect("user-provided context renders without a content envelope")
            .content;
        let separator = usize::from(!rendered.is_empty()) * 2;
        if bytes.saturating_add(separator).saturating_add(wire.len()) > MAX_ACP_PENDING_SHELL_BYTES {
            // Preserve branch order. This item and everything after it remain
            // absent from the receipt ledger and are reconsidered next turn.
            break;
        }
        bytes += separator + wire.len();
        item_ids.push(item.id.clone());
        rendered.push(wire);
    }
    Ok((!item_ids.is_empty()).then(|| PendingShellContext {
        item_ids,
        rendered: rendered.join("\n\n"),
    }))
}

fn prompt_with_workspace_context(text: &str, context: &[crate::workspace::reference::PreparedContextItem]) -> String {
    let mut payload = if context.is_empty() {
        text.to_string()
    } else {
        let selected = context
            .iter()
            .filter_map(|item| {
                item.display_path
                    .as_ref()
                    .map(|path| crate::workspace::reference::WorkspaceReferenceRequest {
                        path: path.clone(),
                        line_start: item.line_start.map(|line| line as u32),
                        line_end: item.line_end.map(|line| line as u32),
                    })
            })
            .collect::<Vec<_>>();
        crate::workspace::reference::neutralise_reference_markers(text, &selected)
    };
    for item in context {
        let body = crate::workspace::reference::render_context_item(
            item.kind,
            item.display_path.as_deref(),
            item.line_start,
            item.line_end,
            &item.content,
            item.truncated != 0,
        );
        let context_message = provider::ChatMessage::user_provided_context(&body);
        payload.push_str("\n\n");
        payload.push_str(
            &provider::render_message(&context_message, provider::SenderRendering::Prefix)
                .expect("user-provided context renders without a content envelope")
                .content,
        );
    }
    payload
}

/// The blocks of one prompt: what has to be explained, the message and its
/// `@` context as one text block, then each attachment behind its label.
///
/// The text block is first and holds all three in the order it always has —
/// the owed notices are context for reading the message, and the attachments
/// are things the message refers to. An attachment-only message with nothing
/// owed has no text to send, and an empty text block is one the Messages API
/// refuses, so it is left out; a message with no attachments keeps its single
/// block whatever it holds, which is the bytes this sent before attachments.
fn assemble_prompt(
    owed: &Owed,
    prepared: super::attachments::Prepared,
    context: &[crate::workspace::reference::PreparedContextItem],
) -> Vec<protocol::PromptBlock> {
    let lead = owed.in_front_of(&prompt_with_workspace_context(&prepared.text, context));
    let mut prompt = Vec::with_capacity(1 + prepared.attachments.len());
    if !lead.is_empty() || prepared.attachments.is_empty() {
        prompt.push(protocol::PromptBlock::text(lead));
    }
    prompt.extend(prepared.attachments);
    prompt
}

/// Whether the prompt carrying an [`Owed`] ever reached the adapter.
///
/// [`AcpSession::finish`] used to read this off the outcome — a reply means the
/// adapter took the prompt, and the prompt is what the explanations rode on.
/// That is true of every reply the *adapter* sends and false of the one this app
/// writes itself: a turn stopped before its request was first polled deliberately
/// does not send it, and is written up as `cancelled` from a synthesised success.
/// Settling there spends the interrupted-turn report, the in-doubt queue items
/// and the memory-loss notice on an agent that received none of them — and all
/// three clear exactly once, so the turn that does reach the adapter says
/// nothing about any of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PromptDelivery {
    Sent,
    NeverSent,
}

impl PromptDelivery {
    /// Whether a turn ending this way is proof the agent read what rode on the
    /// prompt.
    ///
    /// Both halves are needed and neither is enough. The reply is what says the
    /// adapter took it — a `cancelled` stop reason included, since the user
    /// stopped the work rather than the reading, while an `Err` may be a pipe
    /// that closed before the request went out. And `Sent` is what says the
    /// reply came from the adapter at all.
    fn read_by(self, outcome: &Result<serde_json::Value, PeerError>) -> bool {
        self == PromptDelivery::Sent && outcome.is_ok()
    }
}

/// What the agent is told when it has been given a conversation it has no
/// record of.
///
/// Worth saying plainly because the situation is worse than forgetting: a
/// hosted prompt carries only the new message, so this app's transcript never
/// enters the agent's context at all. It is not hazy about what came before —
/// it cannot see any of it, while the person it is talking to can see all of
/// it. Left unsaid, both sides spend a few turns confused about which of them
/// is being obtuse.
const NO_MEMORY: &str = "<no_session_memory>\n\
This conversation has a transcript above that you cannot see. The agent session \
it belonged to could not be resumed, so you are starting with no record of any \
of it — and a prompt carries only the newest message, so none of it will reach \
you later either. The user can see all of it.\n\
Do not answer as though you remember. Say plainly that this session lost its \
memory of the conversation, and ask them to restate whatever matters.\n\
</no_session_memory>";

/// What the agent is told when the tool bridge did not come up.
///
/// **The bridge fails visibly rather than open**, which is the opposite of
/// `hooks/`. That gate is an external review, and a review that does not run
/// costs one missed review. This is a set of capabilities already promised to
/// an agent: missing silently, it works around their absence, or — worse —
/// tells the user it saved a memory using a tool that was never there.
///
/// It rides `Owed` rather than getting a UI of its own for the same reason the
/// memory notice does: the agent's own first sentence lands exactly where the
/// confusion would have been.
const NO_TOOLS: &str = "<meridian_tools_unavailable>\n\
Meridian could not start the local tool bridge for this session, so its \
tools — reading this conversation's memories, its application log and its \
usage — are not available to you this time. Nothing else is affected.\n\
Mention this once, briefly, if the user asks for something that would have \
needed them. Do not claim to have used them.\n\
</meridian_tools_unavailable>";

impl Owed {
    /// The message with whatever has to be explained in front of it.
    ///
    /// A hosted prompt is one lump of text, so there is nowhere else to put
    /// this. Ahead of the message rather than behind it, because it is context
    /// for reading the message rather than a footnote to it.
    fn in_front_of(&self, text: &str) -> String {
        let mut parts: Vec<&str> = Vec::new();
        // First of the three. The other two describe things that happened
        // *within* a conversation the agent is assumed to be following, and
        // this one says it is not following any of it.
        if self.memory_lost {
            parts.push(NO_MEMORY);
        }
        // After the memory notice and before the two ledgers. It is about this
        // session's own capabilities rather than about anything that happened
        // in the conversation, which is what the ledgers are.
        if self.tools_lost {
            parts.push(NO_TOOLS);
        }
        if let Some(report) = &self.turns {
            parts.push(report.text());
        }
        if let Some(report) = &self.queued {
            parts.push(report.text());
        }
        if let Some(shell) = &self.shell {
            parts.push(&shell.rendered);
        }
        if let Some(attached) = &self.board_attached {
            parts.push(&attached.rendered);
        }
        if parts.is_empty() {
            return text.to_string();
        }
        // Empty when the message is only attachments, which follow as blocks
        // of their own; joined in, it would leave the notices trailing a
        // blank line that introduces nothing.
        if !text.is_empty() {
            parts.push(text);
        }
        parts.join("\n\n")
    }

    fn is_empty(&self) -> bool {
        self.turns.is_none()
            && self.queued.is_none()
            && self.shell.is_none()
            && self.board_attached.is_none()
            && !self.memory_lost
            && !self.tools_lost
    }

    /// Write the ledgers down, now that the agent has had them.
    async fn settle(self, services: &Services, shared: &Shared) {
        if let Some(report) = self.turns {
            crate::agent::interrupted::confirm_delivered(&services.db, report).await;
        }
        if let Some(report) = self.queued {
            crate::agent::queue::confirm_reported(services, report).await;
        }
        if let Some(shell) = self.shell {
            let count = shell.item_ids.len();
            let settled = services
                .db
                .write(async |tx| {
                    crate::db::sea::ops::acp_context_delivery::mark_delivered(tx, &shell.item_ids, now_ms()).await
                })
                .await;
            if let Err(error) = settled {
                tracing::warn!(error = %error, count, "could not settle ACP shell context");
            }
        }
        if let Some(attached) = self.board_attached {
            let task_id = attached.task_id;
            let settled = services
                .db
                .write(async |tx| crate::db::sea::ops::board_task::mark_attached_notified(tx, &task_id, now_ms()).await)
                .await;
            if let Err(error) = settled {
                tracing::warn!(error = %error, task_id = %task_id, "could not settle ACP board attachment notice");
            }
        }
        if self.memory_lost
            && let Ok(mut slot) = shared.memory_lost.lock()
        {
            *slot = false;
        }
        if self.tools_lost
            && let Ok(mut slot) = shared.tools_lost.lock()
        {
            *slot = false;
        }
    }
}

pub struct AcpSession {
    peer: Arc<Peer>,
    shared: Arc<Shared>,
    pub conversation_id: String,
    pub agent_id: String,
    pub acp_session_id: String,
    pub cwd: String,
    steering: bool,
    closes_sessions: bool,
    prompt_capabilities: protocol::PromptCapabilities,
    mounts: super::mounts::MountMap,
    containerised: bool,
    pub resumed: bool,
    bridge: Option<Arc<bridge::Bridge>>,
}

/// What the handshake settled.
struct Handshook {
    acp_session_id: String,
    steering: bool,
    closes_sessions: bool,
    http_mcp: bool,
    prompt_capabilities: protocol::PromptCapabilities,
    resumed: bool,
}

/// How a session is being opened.
struct Opening<'a> {
    cwd: &'a str,
    /// The session to pick up, when there is one on record. Absent for a
    /// conversation being created, and for one from before there was anywhere
    /// to write the id down.
    resume: Option<&'a str>,
    /// Whether failing to resume is worth telling the agent about. False for a
    /// new conversation: there is no transcript above for it to be blind to.
    transcript_above: bool,
    /// Whether the recital a resume produces is something this app already has
    /// rows for, or the only copy of a conversation it has never seen.
    keep_recital: bool,
    /// Whether a resume that fails should start a fresh session instead.
    ///
    /// Right for a conversation being reopened — a session id outlives the
    /// session it names, and the answer to "that one is gone" is a new session
    /// rather than a dead conversation. Wrong for an import, where there is
    /// nothing to import from a session that was just created, and creating one
    /// leaves a stray session behind on the agent's disk every time somebody
    /// tries. It also buries the reason: "not found", "cwd does not exist" and
    /// "the adapter cannot load sessions" want three different responses and
    /// the fallback turns all three into the same one.
    fall_back_to_new: bool,
    /// Which project the bridge scopes its memory tools to. See [`ProjectOf`].
    project: ProjectOf<'a>,
    /// Whether this session should be lent Meridian's own tools.
    ///
    /// False for an import, which opens a session only to read its recital: no
    /// turn ever runs on it, so the bridge would have no window to open and
    /// the conversation it would be scoped to does not exist in the database
    /// yet. A port bound for the length of a recital is a port bound for
    /// nothing.
    wants_tools: bool,
}

/// Where the bridge learns which project a conversation belongs to.
///
/// **A new conversation has no row to read it from yet.** `open_session` starts
/// the adapter before it writes the conversation — so that an adapter that
/// never comes up leaves no dead row in the sidebar — and the bridge has to be
/// in the very first thing said to the adapter. Reading the row there failed
/// with "Record not found" on every new hosted conversation, which then ran
/// without Meridian's tools until the app was restarted and it was reopened.
/// So the caller that is about to write the row hands over the value it will
/// write, and both come from the one lookup.
#[derive(Clone, Copy)]
enum ProjectOf<'a> {
    /// The conversation exists; its row says.
    Stored,
    /// The conversation is being created with this project.
    Known(Option<&'a str>),
}

impl AcpSession {
    /// Start an adapter and open a session in `cwd`, resuming if asked to.
    ///
    /// The conversation must already exist: creating it is the caller's job
    /// because only the caller knows whether this is a new conversation or one
    /// being reopened, and a half-created conversation whose adapter failed to
    /// start is worse than none.
    async fn open_with(
        services: Services,
        profile: &AcpAgentProfile,
        conversation_id: String,
        opening: Opening<'_>,
    ) -> Result<Arc<Self>, String> {
        let containerised = super::process::launches_in_container(&profile.command, &profile.args);
        let bridge = if opening.wants_tools && !containerised {
            match Self::start_bridge(&services, &conversation_id, opening.project).await {
                Ok(bridge) => Some(bridge),
                Err(e) => {
                    tracing::error!(
                        error = %e,
                        conversation_id = %conversation_id,
                        "the tool bridge did not start; this session will have no Meridian tools"
                    );
                    None
                }
            }
        } else {
            if opening.wants_tools {
                tracing::warn!(
                    conversation_id = %conversation_id,
                    "the adapter runs in a container the bridge's loopback endpoint cannot reach; \
                     this session will have no Meridian tools"
                );
            }
            None
        };
        let tools_lost = opening.wants_tools && bridge.is_none();

        let mounts = super::mounts::MountMap::from_command(&profile.command, &profile.args);

        let process = match AdapterProcess::spawn_with_env(&profile.command, &profile.args, &profile.env).await {
            Ok(process) => process,
            Err(e) => {
                if let Some(bridge) = &bridge {
                    bridge.stop();
                }
                return Err(e);
            }
        };

        let shared = Arc::new_cyclic(|me| Shared {
            me: me.clone(),
            bridge: bridge.clone(),
            peer: OnceLock::new(),
            woken_by: Mutex::new(None),
            opening: tokio::sync::Mutex::new(()),
            services,
            conversation_id: conversation_id.clone(),
            provider_label: profile.name.clone(),
            default_model_label: profile.default_model_label(),
            turn: Mutex::new(None),
            model: Mutex::new(None),
            config: Mutex::new(Vec::new()),
            replay: Mutex::new(Replay::No),
            announced: Mutex::new(HashMap::new()),
            denied_calls: Mutex::new(std::collections::HashSet::new()),
            unwritten_rows: std::sync::atomic::AtomicUsize::new(0),
            memory_lost: Mutex::new(false),
            tools_lost: Mutex::new(tools_lost),
            plan_reviews: Arc::new(crate::acp::plan_review::ReviewControl::default()),
            agent_title: Mutex::new(None),
            placeholder_title: super::title_for(&profile.name, opening.cwd),
        });
        let peer = Peer::start(process, shared.clone() as Arc<dyn Handler>);
        let _ = shared.peer.set(Arc::downgrade(&peer));

        match Self::handshake(&peer, &shared, profile, &opening, bridge.as_ref(), &mounts).await {
            Ok(Handshook {
                acp_session_id,
                steering,
                closes_sessions,
                http_mcp,
                prompt_capabilities,
                resumed,
            }) => {
                let effective_bridge = if http_mcp {
                    bridge
                } else {
                    if let Some(unused) = bridge {
                        unused.stop();
                    }
                    if opening.wants_tools
                        && let Ok(mut slot) = shared.tools_lost.lock()
                    {
                        *slot = true;
                    }
                    None
                };
                if opening.transcript_above
                    && !resumed
                    && let Ok(mut slot) = shared.memory_lost.lock()
                {
                    *slot = true;
                }
                tracing::info!(
                    conversation_id = %conversation_id,
                    agent_id = %profile.id,
                    acp_session_id = %acp_session_id,
                    steering,
                    http_mcp,
                    closes_sessions,
                    images = prompt_capabilities.image,
                    embedded_context = prompt_capabilities.embedded_context,
                    resumed,
                    "ACP session opened"
                );
                Ok(Arc::new(Self {
                    peer,
                    shared,
                    conversation_id,
                    agent_id: profile.id.clone(),
                    acp_session_id,
                    cwd: opening.cwd.to_string(),
                    steering,
                    closes_sessions,
                    prompt_capabilities,
                    mounts,
                    containerised,
                    resumed,
                    bridge: effective_bridge,
                }))
            }
            Err(e) => {
                peer.stop().await;
                if let Some(bridge) = &bridge {
                    bridge.stop();
                }
                Err(e)
            }
        }
    }

    /// Bind this session's tool bridge, scoped to the conversation it serves.
    ///
    /// The project is read once, here, because it is what decides whether the
    /// memory tools are offered at all and it cannot change under a session.
    /// A conversation that has none is not an error — it gets the two tools
    /// that need no project.
    async fn start_bridge(
        services: &Services,
        conversation_id: &str,
        project: ProjectOf<'_>,
    ) -> Result<Arc<bridge::Bridge>, String> {
        let project_id = match project {
            ProjectOf::Known(project_id) => project_id.map(str::to_string),
            ProjectOf::Stored => {
                crate::db::sea::ops::conversation::get(&services.db, conversation_id)
                    .await
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| format!("conversation {conversation_id} not found"))?
                    .project_id
            }
        };

        let mut tools = bridge::tools_for(
            conversation_id,
            project_id.as_deref(),
            services.paths.data_dir.join("logs"),
        );
        if project_id.is_some() {
            for name in [
                "board_request_review",
                "board_submit_review",
                "board_list_peers",
                "board_lock",
            ] {
                if let Some(tool) = services.tools.get(name) {
                    tools.push(tool);
                }
            }
        }
        #[cfg(target_os = "windows")]
        for name in crate::tools::computer_use::BRIDGED_COMPUTER_USE_TOOLS {
            if let Some(tool) = services.tools.get(name) {
                tools.push(tool);
            }
        }
        bridge::Bridge::start_with_tools(services.clone(), conversation_id, project_id.as_deref(), tools).await
    }

    /// A session for a conversation being created. Nothing to resume, and
    /// nothing above for the agent to be blind to. `project_id` is the project
    /// the caller is about to file the conversation under — see [`ProjectOf`].
    pub async fn open(
        services: Services,
        profile: &AcpAgentProfile,
        conversation_id: String,
        cwd: String,
        project_id: Option<&str>,
    ) -> Result<Arc<Self>, String> {
        Self::open_with(
            services,
            profile,
            conversation_id,
            Opening {
                cwd: &cwd,
                resume: None,
                transcript_above: false,
                keep_recital: false,
                fall_back_to_new: true,
                project: ProjectOf::Known(project_id),
                wants_tools: true,
            },
        )
        .await
    }

    /// A session for a conversation that already exists, picking up `resume` if
    /// the agent still has it.
    pub async fn reopen(
        services: Services,
        profile: &AcpAgentProfile,
        conversation_id: String,
        cwd: String,
        resume: Option<String>,
        transcript_above: bool,
    ) -> Result<Arc<Self>, String> {
        Self::open_with(
            services,
            profile,
            conversation_id,
            Opening {
                cwd: &cwd,
                resume: resume.as_deref(),
                transcript_above,
                keep_recital: false,
                fall_back_to_new: true,
                project: ProjectOf::Stored,
                wants_tools: true,
            },
        )
        .await
    }

    pub(super) async fn open_for_import(
        services: Services,
        profile: &AcpAgentProfile,
        conversation_id: String,
        cwd: &str,
        session_id: &str,
    ) -> Result<Arc<Self>, String> {
        Self::open_with(
            services,
            profile,
            conversation_id,
            Opening {
                cwd,
                resume: Some(session_id),
                transcript_above: false,
                keep_recital: true,
                fall_back_to_new: false,
                // Unread: an import is lent no tools.
                project: ProjectOf::Stored,
                wants_tools: false,
            },
        )
        .await
    }

    /// The recited conversation, taken out of the session that collected it.
    ///
    /// Taken rather than borrowed: it is written once, and a second caller
    /// getting a second copy would be a second transcript.
    pub(super) fn take_recital(&self) -> Vec<Recital> {
        let Ok(mut replay) = self.shared.replay.lock() else {
            return Vec::new();
        };
        match std::mem::replace(&mut *replay, Replay::No) {
            Replay::Collect(recital) => recital,
            other => {
                *replay = other;
                Vec::new()
            }
        }
    }

    /// What the agent last said about its own knobs, which is where the model
    /// is. Read by an import to record which model wrote the rows.
    pub(super) fn model(&self) -> String {
        self.shared.model()
    }

    /// How many updates the reader had to throw away over this session's life.
    ///
    /// An import reads it across the load: a replay is a burst, the notify
    /// queue drops on overflow, and a transcript with an invisible hole in it
    /// is worse than no import at all.
    pub(super) fn dropped_notifications(&self) -> u64 {
        self.peer.dropped_notifications()
    }

    /// Greet the adapter and open a session in `cwd`.
    ///
    /// Split out so [`open_with`](Self::open_with) has exactly one failure path
    /// to clean up after, rather than four `?`s that each need remembering.
    async fn handshake(
        peer: &Arc<Peer>,
        shared: &Shared,
        profile: &AcpAgentProfile,
        opening: &Opening<'_>,
        bridge: Option<&Arc<bridge::Bridge>>,
        mounts: &super::mounts::MountMap,
    ) -> Result<Handshook, String> {
        let cwd = opening.cwd;
        let allow_terminal_auth = super::process::supports_safe_terminal_auth(&profile.command, &profile.args);
        let init = peer
            .request(
                "initialize",
                serde_json::to_value(protocol::InitializeParams {
                    protocol_version: protocol::PROTOCOL_VERSION,
                    client_capabilities: protocol::ClientCapabilities::with_terminal_auth(allow_terminal_auth),
                    client_info: protocol::Implementation {
                        name: CLIENT_NAME.into(),
                        title: Some("Meridian".into()),
                        version: env!("CARGO_PKG_VERSION").into(),
                    },
                })
                .map_err(|e| e.to_string())?,
            )
            .await
            .map_err(|e| describe(peer, e))?;

        let init: protocol::InitializeResult = serde_json::from_value(init).map_err(|e| e.to_string())?;
        let steering = init.steering_supported();
        let closes_sessions = init.agent_capabilities.closes_sessions();
        let http_mcp = init.agent_capabilities.supports_http_mcp();
        let prompt_capabilities = init.agent_capabilities.prompt_capabilities;
        let effective_bridge = bridge.filter(|_| http_mcp);
        let use_claude_meta = profile.is_claude_code();

        if opening.wants_tools && bridge.is_some() && !http_mcp {
            tracing::warn!(
                agent_id = %profile.id,
                conversation_id = %shared.conversation_id,
                "ACP agent did not advertise mcpCapabilities.http; skipping Meridian tool bridge"
            );
        }

        tracing::info!(
            protocol_version = init.protocol_version,
            agent_id = %profile.id,
            agent = init.agent_info.as_ref().map(|a| format!("{} {}", a.name, a.version)),
            load_session = init.agent_capabilities.load_session,
            resume_session = init.agent_capabilities.resumes_sessions(),
            close_session = closes_sessions,
            lists_sessions = init.agent_capabilities.lists_sessions(),
            http_mcp,
            auth_method_count = init.auth_methods.len(),
            steering,
            "ACP adapter initialised"
        );

        let notify_auth_required = |err: &PeerError| {
            if err.is_auth_required() {
                let event = super::auth::build_auth_required_event(
                    profile,
                    Some(shared.conversation_id.clone()),
                    &init,
                    allow_terminal_auth,
                );
                let _ = shared.services.events.emit_acp_auth_required(&event);
            }
        };

        if let Some(resume) = opening.resume {
            let outcome: Result<String, PeerError> = if !opening.keep_recital
                && init.agent_capabilities.resumes_sessions()
            {
                Self::resume_without_replay(peer, shared, cwd, resume, effective_bridge, mounts, use_claude_meta).await
            } else if init.agent_capabilities.load_session {
                Self::load(
                    peer,
                    shared,
                    cwd,
                    resume,
                    opening.keep_recital,
                    effective_bridge,
                    mounts,
                    use_claude_meta,
                )
                .await
            } else {
                Err(PeerError::rpc("this adapter cannot load or resume existing sessions"))
            };
            match outcome {
                Ok(session) => {
                    return Ok(Handshook {
                        acp_session_id: session,
                        steering,
                        closes_sessions,
                        http_mcp,
                        prompt_capabilities,
                        resumed: true,
                    });
                }
                Err(e) if e.is_auth_required() => {
                    notify_auth_required(&e);
                    return Err(describe(peer, e));
                }
                Err(e) if !opening.fall_back_to_new => {
                    return Err(format!("could not open session `{resume}`: {}", describe(peer, e)));
                }
                Err(e) => tracing::warn!(
                    error = %e,
                    resume,
                    conversation_id = %shared.conversation_id,
                    "could not resume the agent session; starting a new one"
                ),
            }
        }

        let new = |meta| new_session_params(cwd, effective_bridge, meta, mounts);
        let session_result = if use_claude_meta {
            match peer
                .request(
                    "session/new",
                    serde_json::to_value(new(Some(protocol::SessionMeta::with_thinking())))
                        .map_err(|e| e.to_string())?,
                )
                .await
            {
                Ok(s) => Ok(s),
                Err(refused) if refused.is_auth_required() => Err(refused),
                Err(refused) => {
                    let plain = peer
                        .request(
                            "session/new",
                            serde_json::to_value(new(Some(protocol::SessionMeta::default())))
                                .map_err(|e| e.to_string())?,
                        )
                        .await;
                    if plain.is_ok() {
                        tracing::warn!(
                            error = %refused,
                            conversation_id = %shared.conversation_id,
                            "the agent refused the session options; opened without them, so no thinking will be shown"
                        );
                    }
                    plain
                }
            }
        } else {
            peer.request(
                "session/new",
                serde_json::to_value(new(None)).map_err(|e| e.to_string())?,
            )
            .await
        };

        let session = match session_result {
            Ok(s) => s,
            Err(e) => {
                notify_auth_required(&e);
                return Err(describe(peer, e));
            }
        };
        let session: protocol::NewSessionResult = serde_json::from_value(session).map_err(|e| e.to_string())?;
        shared.adopt_config(session.config_options);
        Ok(Handshook {
            acp_session_id: session.session_id,
            steering,
            closes_sessions,
            http_mcp,
            prompt_capabilities,
            resumed: false,
        })
    }

    /// Reopen an existing session via ACP v1 `session/resume` without replaying
    /// its full history.
    async fn resume_without_replay(
        peer: &Arc<Peer>,
        shared: &Shared,
        cwd: &str,
        resume: &str,
        bridge: Option<&Arc<bridge::Bridge>>,
        mounts: &super::mounts::MountMap,
        use_claude_meta: bool,
    ) -> Result<String, PeerError> {
        let params = serde_json::to_value(resume_session_params(
            resume,
            cwd,
            bridge,
            use_claude_meta.then(protocol::SessionMeta::with_thinking),
            mounts,
        ))
        .map_err(|e| PeerError::rpc(e.to_string()))?;
        let answered = peer.request("session/resume", params).await?;
        let session = protocol::LoadSessionResult::read(answered).map_err(PeerError::rpc)?;
        shared.adopt_config(session.config_options);
        Ok(session.session_id.unwrap_or_else(|| resume.to_string()))
    }

    async fn load(
        peer: &Arc<Peer>,
        shared: &Shared,
        cwd: &str,
        resume: &str,
        keep: bool,
        bridge: Option<&Arc<bridge::Bridge>>,
        mounts: &super::mounts::MountMap,
        use_claude_meta: bool,
    ) -> Result<String, PeerError> {
        let load_params = |meta| load_session_params(resume, cwd, bridge, meta, mounts);
        let load_once = async |meta| -> Result<protocol::LoadSessionResult, PeerError> {
            let params = serde_json::to_value(load_params(meta)).map_err(|e| PeerError::rpc(e.to_string()))?;
            shared.set_replay(if keep {
                Replay::Collect(Vec::new())
            } else {
                Replay::Discard
            });
            let answered = peer.request("session/load", params).await;
            peer.drain_notifications().await;
            answered.and_then(|value| protocol::LoadSessionResult::read(value).map_err(PeerError::rpc))
        };
        let loaded = if use_claude_meta {
            match load_once(Some(protocol::SessionMeta::with_thinking())).await {
                Ok(session) => Ok(session),
                Err(refused) if refused.is_auth_required() => Err(refused),
                Err(refused) => {
                    let plain = load_once(Some(protocol::SessionMeta::default())).await;
                    if plain.is_ok() {
                        tracing::warn!(
                            error = %refused,
                            conversation_id = %shared.conversation_id,
                            "the agent refused the session options; resumed without them, so no thinking will be shown"
                        );
                    }
                    plain
                }
            }
        } else {
            load_once(None).await
        };

        let session = match loaded {
            Ok(session) => session,
            Err(e) => {
                shared.set_replay(Replay::No);
                return Err(e);
            }
        };
        shared.adopt_config(session.config_options);
        if !keep {
            shared.set_replay(Replay::No);
        }
        Ok(session.session_id.unwrap_or_else(|| resume.to_string()))
    }

    pub fn is_alive(&self) -> bool {
        self.peer.is_alive()
    }

    /// Whether this adapter takes `_session/steering`, as it said at the
    /// handshake. An interjection to a session that answers `false` has to wait
    /// for the turn to end and go as an ordinary prompt.
    pub fn supports_steering(&self) -> bool {
        self.steering
    }

    /// The turn running right now, if there is one.
    ///
    /// What the queue runner asks to decide which of the two modes it may
    /// deliver, and what it records a steer against. Racy by nature — the turn
    /// can end in the gap — which is why nothing downstream trusts it: a steer
    /// that arrives too late is answered `promptRequired` and comes back for
    /// the other path.
    pub fn current_turn_id(&self) -> Option<String> {
        let guard = self.shared.turn.lock().ok()?;
        let turn = guard.as_ref()?;
        // Nothing was prompted, so there is nothing to steer: what the agent
        // is doing is answering a background task, and a message steered into
        // that would be read as part of the answer to it. Queued instead, it
        // goes as a prompt of its own once the agent is done.
        if turn.unprompted.is_some() {
            return None;
        }
        // A durable review deliberately releases the ordinary runner lease.
        // Reporting it as steerable would let the queue inject a prompt into
        // an adapter parked inside ExitPlanMode, bypassing the review barrier.
        (!self.shared.plan_reviews.is_waiting_turn(&turn.turn_id)).then(|| turn.turn_id.clone())
    }

    /// Whether this session currently holds a live `ExitPlanMode` waiter for `review_id`.
    pub fn has_pending_plan_review(&self, review_id: &str) -> bool {
        self.shared.plan_reviews.has_pending(review_id)
    }

    /// Best-effort switch of the ACP session's `mode` config option (e.g.
    /// `default` or `acceptEdits`) when the adapter exposes one.
    pub async fn set_mode_if_available(&self, mode_value: &str) {
        let mode_option_id = self
            .shared
            .config_options()
            .into_iter()
            .find(|opt| {
                (opt.category.as_deref() == Some("mode") || opt.id == "mode")
                    && opt.options.iter().any(|choice| choice.value == mode_value)
            })
            .map(|opt| opt.id);
        if let Some(config_id) = mode_option_id
            && let Err(error) = self
                .set_config_option(&config_id, serde_json::Value::String(mode_value.to_string()))
                .await
        {
            tracing::warn!(%error, mode = mode_value, "could not update ACP session mode");
        }
    }

    /// Resolve a live ACP `ExitPlanMode` permission request immediately.
    ///
    /// Returns without waiting for the implementation turn to finish — the
    /// adapter continues streaming inside the same `session/prompt` turn.
    pub async fn resolve_plan_review(
        &self,
        services: &Services,
        resolution: super::AcpPlanReviewResolution,
    ) -> Result<(), String> {
        use super::plan_review::{AcpPlanReply, AcpPlanReviewResolution as Res};

        match resolution {
            Res::Approve {
                review_id,
                accept_edits: _,
                clear_context: true,
                ..
            } => {
                // Cancel the live ExitPlanMode permission so Claude Code does
                // not start implementing inside the old context; the caller
                // immediately opens a fresh ACP session for the approved plan.
                self.shared
                    .plan_reviews
                    .resolve(&review_id, AcpPlanReply::CancelForClearContext)?;
                Ok(())
            }
            Res::Approve {
                review_id,
                accept_edits,
                clear_context: false,
                plan_markdown,
                edited_by_user,
                feedback,
            } => {
                let mut note = String::new();
                if edited_by_user {
                    note.push_str("The user edited the plan before approving. Follow this updated plan:\n\n");
                    note.push_str(plan_markdown.trim());
                }
                if let Some(fb) = feedback.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    if !note.is_empty() {
                        note.push_str("\n\n");
                    }
                    note.push_str("## User notes / feedback\n");
                    note.push_str(fb);
                }
                if !note.is_empty()
                    && self.steering
                    && let Ok(params) =
                        serde_json::to_value(protocol::SteerParams::text(self.acp_session_id.clone(), &note))
                {
                    let _ = self.peer.request(protocol::STEER_METHOD, params).await;
                }
                let used_accept_edits_option = self
                    .shared
                    .plan_reviews
                    .resolve(&review_id, AcpPlanReply::Approve { accept_edits })?;
                if accept_edits && !used_accept_edits_option {
                    self.set_mode_if_available("acceptEdits").await;
                }
                Ok(())
            }
            Res::RequestChanges { review_id, feedback } => {
                let prompt = format!(
                    "The user requested changes to your plan. Stay in plan mode, revise the plan to address the feedback below, and call ExitPlanMode again when ready.\n\n{feedback}"
                );
                let mut needs_follow_up = true;
                if self.steering
                    && let Ok(params) =
                        serde_json::to_value(protocol::SteerParams::text(self.acp_session_id.clone(), &prompt))
                {
                    match self.peer.request(protocol::STEER_METHOD, params).await {
                        Ok(value) => match serde_json::from_value::<protocol::SteerResult>(value) {
                            Ok(result) if result.outcome() == protocol::SteerOutcome::PromptRequired => {
                                needs_follow_up = true;
                            }
                            Ok(_) | Err(_) => needs_follow_up = false,
                        },
                        Err(_) => needs_follow_up = true,
                    }
                }
                self.shared
                    .plan_reviews
                    .resolve(&review_id, AcpPlanReply::RequestChanges)?;
                if needs_follow_up {
                    // Enqueue as an immediate follow-up so it runs as soon as
                    // the rejected ExitPlanMode turn settles and drops its lease.
                    let services = services.clone();
                    let conversation_id = self.conversation_id.clone();
                    let queue_id = uuid::Uuid::new_v4().to_string();
                    let _ = services
                        .db
                        .write(async |tx| {
                            crate::db::sea::ops::queue::enqueue(
                                tx,
                                &queue_id,
                                &conversation_id,
                                &prompt,
                                crate::db::models::queue::Delivery::FollowUp,
                                now_ms(),
                            )
                            .await
                        })
                        .await;
                }
                Ok(())
            }
        }
    }

    /// Put a message into the turn that is already running.
    ///
    /// Returns what the agent did with it, and the caller has to look: only
    /// [`SteerOutcome::PromptRequired`] means the message was not taken, and it
    /// is the one answer that is safe to retry.
    ///
    /// The transcript row is *not* written here. It is owed to the turn's next
    /// round boundary — see [`TurnState::interjected`] — because the chain has
    /// two loose ends anywhere else and a row landing between them forks it.
    pub async fn steer(&self, queue_id: &str, text: &str) -> Result<protocol::SteerOutcome, String> {
        if !self.steering {
            return Err("this adapter does not support steering".into());
        }
        let params = serde_json::to_value(protocol::SteerParams::text(self.acp_session_id.clone(), text))
            .map_err(|e| e.to_string())?;

        // **Before the send, and taken back after.** The other order loses the
        // row outright in a window that is not hypothetical: the agent decides
        // whether to inject the moment the request arrives, and the turn can
        // reach its ending before the reply gets back here — at which point
        // `finish` has taken the turn state and a message the agent has already
        // absorbed has nowhere left to be written.
        self.remember_interjection(queue_id, text);

        let answered = match self.peer.request(protocol::STEER_METHOD, params).await {
            Ok(value) => value,
            // The agent refusing, or the pipe failing. Neither says the message
            // landed, and the item stays in doubt — where the ledger, not the
            // transcript, is what carries the text forward. A row here would
            // contradict the very report that is about to be made about it.
            Err(e) => {
                self.forget_interjection(queue_id);
                return Err(describe(&self.peer, e));
            }
        };

        // An unreadable reply is not a failure to deliver: the agent answered,
        // and every outcome it can name except one means the message landed.
        // Reading it as an error would put the item in doubt over a field this
        // build does not recognise.
        let outcome = match serde_json::from_value::<protocol::SteerResult>(answered) {
            Ok(result) => result.outcome(),
            Err(e) => {
                tracing::debug!(error = %e, "could not read the reply to a steer");
                protocol::SteerOutcome::Unknown("unreadable".into())
            }
        };

        if outcome == protocol::SteerOutcome::PromptRequired {
            self.forget_interjection(queue_id);
        }
        Ok(outcome)
    }

    fn remember_interjection(&self, queue_id: &str, text: &str) {
        if let Ok(mut slot) = self.shared.turn.lock()
            && let Some(state) = slot.as_mut()
        {
            state.interjected.push(Interjection {
                queue_id: queue_id.to_string(),
                text: text.to_string(),
            });
        }
    }

    fn forget_interjection(&self, queue_id: &str) {
        if let Ok(mut slot) = self.shared.turn.lock()
            && let Some(state) = slot.as_mut()
        {
            state.interjected.retain(|i| i.queue_id != queue_id);
        }
    }

    /// Every knob the agent exposes, as it last described them.
    pub fn config_options(&self) -> Vec<protocol::SessionConfigOption> {
        self.shared.config_options()
    }

    /// Set one of them.
    ///
    /// The reply carries the whole set back rather than the one option, because
    /// changing one reshapes others — picking a model re-derives which modes
    /// are available — so it is merged in exactly like a notification.
    pub async fn set_config_option(
        &self,
        config_id: &str,
        value: serde_json::Value,
    ) -> Result<Vec<protocol::SessionConfigOption>, String> {
        let params = serde_json::to_value(protocol::SetConfigOptionParams {
            session_id: self.acp_session_id.clone(),
            config_id: config_id.to_string(),
            value,
        })
        .map_err(|e| e.to_string())?;

        let answered = self
            .peer
            .request("session/set_config_option", params)
            .await
            .map_err(|e| describe(&self.peer, e))?;

        // A reply this app cannot read is not a failure to set: the agent said
        // yes. The notification that follows carries the same set, so the
        // option list catches up either way.
        match serde_json::from_value::<protocol::SetConfigOptionResult>(answered) {
            Ok(result) if !result.config_options.is_empty() => {
                self.shared.adopt_config(result.config_options);
            }
            Ok(_) => {}
            Err(e) => tracing::debug!(error = %e, "could not read the reply to session/set_config_option"),
        }
        Ok(self.shared.config_options())
    }

    /// Send one prompt and run it to completion.
    ///
    /// Holds a turn lease for the whole of it, so the conversation shows as
    /// busy, the stop button reaches this turn, and nothing else can write to
    /// the conversation underneath it.
    ///
    /// `turn_id` comes from the caller for the same reason `chat` takes one: the
    /// composer locks on the id the moment the user presses send, and the stop
    /// event it is waiting for has to carry that same id. An id minted here
    /// would not exist until the adapter had been reached, and everything
    /// arriving in the gap would be measured against nothing.
    pub async fn prompt(&self, services: &Services, text: &str, turn_id: Option<String>) -> Result<(), String> {
        self.prompt_with(services, text, turn_id, None, Vec::new(), CancellationToken::new())
            .await
    }

    /// The same turn with user-selected workspace snapshots. `text` remains
    /// the clean transcript body; `context` is committed beside its row and is
    /// appended only to the ACP payload.
    ///
    /// `stop` is the turn's cancellation, handed in because the send it
    /// belongs to began before this session was even reopened — see
    /// [`super::PendingSend`]. Already cancelled, the turn is written up as
    /// stopped and its prompt never goes out.
    pub async fn prompt_with_context(
        &self,
        services: &Services,
        text: &str,
        turn_id: Option<String>,
        context: Vec<crate::workspace::reference::PreparedContextItem>,
        stop: CancellationToken,
    ) -> Result<(), String> {
        self.prompt_with(services, text, turn_id, None, context, stop).await
    }

    /// Whether a message's attachments can go to this agent as they are.
    ///
    /// For the queue, which takes a message long before it is sent: asked at
    /// enqueue, the refusal reaches the person who attached the file rather
    /// than turning up later as a held queue.
    pub async fn check_attachments(&self, services: &Services, content: &str) -> Result<(), String> {
        self.prepare_attachments(services, content).await.map(|_| ())
    }

    /// Split a stored message into its text and its attachment blocks, reading
    /// the files off the runtime. See [`super::attachments`].
    async fn prepare_attachments(
        &self,
        services: &Services,
        content: &str,
    ) -> Result<super::attachments::Prepared, String> {
        let content = content.to_string();
        let caps = self.prompt_capabilities;
        let mounts = self.mounts.clone();
        let containerised = self.containerised;
        let files_root = crate::files::files_dir(&services.paths.data_dir);
        tokio::task::spawn_blocking(move || {
            super::attachments::prepare(
                &content,
                caps,
                &super::attachments::Reach {
                    files_root: &files_root,
                    mounts: &mounts,
                    containerised,
                },
            )
            .map_err(|refusal| refusal.to_string())
        })
        .await
        .map_err(|e| e.to_string())?
    }

    /// Deliver a queued item as a turn of its own.
    ///
    /// The item is settled in the same transaction that writes its message row
    /// and its turn row, and there is no in-doubt window here for the same
    /// reason a native turn has none: what happens after that transaction is a
    /// *recorded turn*, which either answers or is written down as having
    /// failed. Marking it in doubt instead would warn the next agent about a
    /// message sitting in plain sight a few rows above.
    pub async fn deliver_queued(&self, services: &Services, item: &queued_prompt::Model) -> Result<(), String> {
        let context = crate::db::sea::ops::queued_prompt_context_item::list_prepared(&services.db, &item.id)
            .await
            .map_err(|e| e.to_string())?;
        // Checked before the turn as well as inside it, for what a refusal
        // does here. A direct send hands the refusal to the person who pressed
        // send; a queued item has nobody waiting on it, and returned as an
        // error it would stay at the front, unclaimed, refused again on every
        // pump and blocking everything behind it with nothing on screen. Held,
        // the queue says it has stopped and offers the release, and the
        // person can take the item out.
        if let Err(refusal) = self.prepare_attachments(services, &item.content).await {
            tracing::error!(
                error = %refusal,
                conversation_id = %self.conversation_id,
                queue_id = %item.id,
                "a queued prompt's attachments cannot go to this agent; holding the queue"
            );
            crate::agent::queue::hold(services, &self.conversation_id).await;
            return Err(refusal);
        }
        self.prompt_with(
            services,
            &item.content,
            None,
            Some(&item.id),
            context,
            CancellationToken::new(),
        )
        .await
    }

    async fn prompt_with(
        &self,
        services: &Services,
        text: &str,
        turn_id: Option<String>,
        queued: Option<&str>,
        context: Vec<crate::workspace::reference::PreparedContextItem>,
        cancel: CancellationToken,
    ) -> Result<(), String> {
        if let Ok(turn) = self.shared.turn.lock()
            && let Some(turn) = turn.as_ref()
        {
            return Err(if turn.unprompted.is_some() {
                "Claude Code is still working on its own. Wait for it to finish, or stop it first.".into()
            } else {
                "Claude Code is busy with another turn.".into()
            });
        }
        let turn_id = match turn_id {
            Some(raw) => uuid::Uuid::parse_str(&raw)
                .map_err(|_| "turn id must be a uuid".to_string())?
                .to_string(),
            None => uuid::Uuid::new_v4().to_string(),
        };
        // The peer's drop counter never resets, so what this turn lost is the
        // difference across it rather than the total.
        let dropped_before = self.peer.dropped_notifications();
        let lease = Some(
            Arc::clone(&services.turns)
                .try_acquire_turn_with(&self.conversation_id, TurnOrigin::Acp, turn_id.clone(), cancel.clone())
                .map_err(|busy| busy.to_string())?,
        );

        let prepared = self.prepare_attachments(services, text).await?;

        let user_message_id = self
            .write_prompt_row(services, &turn_id, text, queued, &context)
            .await?;

        let model = self.shared.model();
        let assistant_message_id = begin_assistant(
            &services.db,
            &self.conversation_id,
            &turn_id,
            (None, Some(self.shared.provider_label.as_str())),
            &model,
            Some(&user_message_id),
        )
        .await?;

        // The bridge's window, opened here and shut in `finish`. Before the
        // prompt goes out, because the agent may call a tool as its first act.
        if let Some(bridge) = &self.bridge {
            bridge.begin_turn(&turn_id, Some(&assistant_message_id), cancel.clone());
        }

        if let Ok(mut slot) = self.shared.turn.lock() {
            *slot = Some(TurnState {
                turn_id: turn_id.clone(),
                cancel: cancel.clone(),
                row: OpenRow::new(assistant_message_id.clone()),
                // The question. Every row this turn writes chains from it.
                parent: user_message_id.clone(),
                interjected: Vec::new(),
                error_notice: None,
                trigger: TurnTrigger::User,
                unprompted: None,
            });
        }

        self.shared.emit(ChatStreamEvent::MessageStart {
            message_id: assistant_message_id,
            turn_id: turn_id.clone(),
            conversation_id: self.conversation_id.clone(),
            trigger: crate::turn::TurnTrigger::User,
            model_id: Some(model),
        });

        // Read after the turn record exists, so `asking` can exclude it, and
        // sent in front of the message rather than stored: this is background
        // the agent needs for *this* answer, not something anybody said.
        //
        // **Neither of these may `?` out.** The turn state, the bridge window,
        // the turn record and the `MessageStart` above all exist by now, and
        // only `finish` takes them down. Returning past it left `turn` set for
        // good — every later send refused as "still finishing the previous
        // plan review decision" until the adapter was closed — with the bridge
        // window open, the turn row at `running` and a spinner nothing would
        // stop. A failure here is a turn that ended before its prompt went out.
        let assembled = match self.owed_explanations(services, &turn_id).await {
            Ok(owed) => {
                let prompt = assemble_prompt(&owed, prepared, &context);
                serde_json::to_value(protocol::PromptParams {
                    session_id: self.acp_session_id.clone(),
                    prompt,
                })
                .map(|params| (owed, params))
                .map_err(|e| e.to_string())
            }
            Err(e) => Err(e),
        };
        let (owed, params) = match assembled {
            Ok(assembled) => assembled,
            Err(e) => {
                tracing::error!(error = %e, conversation_id = %self.conversation_id, "could not assemble an ACP prompt");
                // Nothing to settle: no prompt carried anything, which is what
                // `NeverSent` with an empty ledger says.
                return self
                    .finish(
                        services,
                        &turn_id,
                        Err(PeerError::rpc(format!("could not assemble the prompt: {e}"))),
                        lease,
                        dropped_before,
                        Owed::default(),
                        PromptDelivery::NeverSent,
                    )
                    .await;
            }
        };

        // No timeout: a turn legitimately runs for as long as the work takes,
        // and the stop button is the bound.
        //
        // Stopping does **not** abandon this request. `session/cancel` is a
        // notification, and the spec has the agent answer the prompt it
        // interrupts with `stopReason: cancelled` — so the reply still comes,
        // and waiting for it is what lets the turn end down the ordinary path
        // with whatever text had already been written. Dropping the future here
        // instead would leave the adapter mid-turn with nobody reading, and the
        // next prompt would collide with it.
        let prompt = self.peer.request("session/prompt", params);
        tokio::pin!(prompt);
        // Already stopped before the request was ever polled. Sending it now
        // and cancelling afterwards is a race nobody wins: the cancel would
        // reach an adapter with no turn to cancel and be ignored, and the
        // prompt behind it would then run to completion with `cancel_sent`
        // blocking any second attempt. Not sending it at all is both cheaper
        // and the thing the user asked for — the turn is written up as
        // cancelled by `finish`, down the ordinary path.
        //
        // `NeverSent` is the whole of what makes that safe. The reply below is
        // written here rather than by the adapter, so it is not evidence that
        // anything was read — see [`PromptDelivery`].
        if cancel.is_cancelled() {
            tracing::debug!(
                conversation_id = %self.conversation_id,
                "the turn was stopped before its prompt went out"
            );
            return self
                .finish(
                    services,
                    &turn_id,
                    Ok(serde_json::json!({ "stopReason": "cancelled" })),
                    lease,
                    dropped_before,
                    owed,
                    PromptDelivery::NeverSent,
                )
                .await;
        }
        let mut cancel_sent = false;
        let outcome = loop {
            tokio::select! {
                // **Biased, so the prompt is polled first.** `request` is lazy
                // — nothing is written until its first poll — and with a random
                // order a token cancelled a moment ago can win the very first
                // pass, putting `session/cancel` on the wire ahead of the
                // prompt it is meant to stop. The check above covers a stop
                // that arrived before the loop; this covers one that arrives
                // during it.
                biased;
                result = &mut prompt => break result,
                // The guard is what keeps this from spinning: a cancelled token
                // stays cancelled, so without it this arm would be ready for
                // ever and starve the one that matters.
                _ = cancel.cancelled(), if !cancel_sent => {
                    cancel_sent = true;
                    let _ = self.peer.notify(
                        "session/cancel",
                        serde_json::json!({ "sessionId": self.acp_session_id }),
                    ).await;
                }
            }
        };

        // Before `finish`, which takes the state the updates are recorded into.
        // The reply and the updates travel by different routes and the reply is
        // the faster one, so the last few `session/update`s of a turn are
        // routinely still queued at this point — the tool result and the
        // closing sentence among them. See `Peer::drain_notifications`.
        self.peer.drain_notifications().await;

        self.finish(
            services,
            &turn_id,
            outcome,
            lease,
            dropped_before,
            owed,
            PromptDelivery::Sent,
        )
        .await
    }

    /// What this session still owes the agent an explanation for.
    ///
    /// Two ledgers, one message. A hosted session has never carried either:
    /// `load_block` was called from the desktop path alone, so a Claude Code
    /// conversation whose app was killed mid-tool started its next turn as if
    /// nothing had happened — which is the case the warning exists for, since
    /// the adapter's own memory of that turn died with the process while
    /// whatever the tool did to the disk did not.
    async fn owed_explanations(&self, services: &Services, turn_id: &str) -> Result<Owed, String> {
        Ok(Owed {
            turns: crate::agent::interrupted::load_block(&services.db, &services.turns, &self.conversation_id, turn_id)
                .await?,
            queued: crate::agent::queue::owed(services, &self.conversation_id).await,
            shell: self.pending_shell_context(services).await?,
            board_attached: self.pending_board_attach(services).await?,
            // Read, not taken. A turn can assemble this and then die before a
            // byte leaves; clearing it here would spend the one chance to say
            // it on a prompt nobody received.
            memory_lost: self.shared.memory_lost.lock().is_ok_and(|slot| *slot),
            tools_lost: self.shared.tools_lost.lock().is_ok_and(|slot| *slot),
        })
    }

    /// Pending one-shot `<board_attached>` notice for an existing ACP
    /// conversation attached to the agent board without a worktree. Read, not
    /// taken: only an adapter reply settles `attached_notified_at`.
    async fn pending_board_attach(&self, services: &Services) -> Result<Option<PendingBoardAttach>, String> {
        use crate::db::entity::board_task::BoardSource;
        use crate::db::sea::ops::{board_task, project};

        let Some(card) = board_task::for_conversation(&services.db, &self.conversation_id)
            .await
            .map_err(|e| e.to_string())?
        else {
            return Ok(None);
        };
        if card.source != BoardSource::Attached || card.attached_notified_at.is_some() {
            return Ok(None);
        }
        let project_name = project::get(&services.db, &card.project_id)
            .await
            .map_err(|e| e.to_string())?
            .map(|p| p.name)
            .unwrap_or_else(|| card.project_id.clone());
        let rendered = crate::board_collab::format_board_attached_message(&card.title, card.stage, &project_name);
        Ok(Some(PendingBoardAttach {
            task_id: card.id,
            rendered,
        }))
    }

    /// Shell results on the active branch that this hosted session has never
    /// received. Read, not taken: only an adapter reply settles the receipt, so
    /// a pipe failure or a stop before first poll leaves them for the next
    /// prompt instead of spending them on nobody.
    async fn pending_shell_context(&self, services: &Services) -> Result<Option<PendingShellContext>, String> {
        use crate::db::sea::ops::{acp_context_delivery, conversation, message, message_context_item};
        use crate::workspace::reference::MessageContextKind;

        // One snapshot: the branch, its items and the receipts describe one moment.
        let candidates = services
            .db
            .read(async |tx| {
                let conversation = conversation::get(tx, &self.conversation_id).await?.ok_or_else(|| {
                    crate::db::sea::DbErr::RecordNotFound(format!("conversation {}", self.conversation_id))
                })?;
                let history = message::list(tx, &self.conversation_id).await?;
                let context = message::active_context(&history, conversation.head_message_id.as_deref());
                let message_ids = context.path.iter().map(|row| row.id.clone()).collect::<Vec<_>>();
                let mut by_message = message_context_item::list_for_messages(tx, &message_ids).await?;

                // Match native context construction: a denied sandbox attempt and
                // its approved host retry are both retained for diagnosis, but only
                // the final attempt is evidence for the next model turn.
                let mut candidates = Vec::new();
                for message in &context.path {
                    let Some(items) = by_message.remove(&message.id) else {
                        continue;
                    };
                    if let Some(item) = items
                        .into_iter()
                        .filter(|item| item.kind == MessageContextKind::ShellOutput)
                        .max_by_key(|item| item.position)
                    {
                        candidates.push(item);
                    }
                }
                let ids = candidates.iter().map(|item| item.id.clone()).collect::<Vec<_>>();
                let delivered = acp_context_delivery::delivered(tx, &ids).await?;
                candidates.retain(|item| !delivered.contains(&item.id));
                Ok::<_, crate::db::sea::DbErr>(candidates)
            })
            .await
            .map_err(|error| error.to_string())?;
        if candidates.is_empty() {
            return Ok(None);
        }
        bounded_pending_shell_context(&candidates)
    }

    /// Write the user's row and the turn record — and, when this prompt came
    /// off the queue, settle the item too — in one transaction.
    ///
    /// All or none: a turn row without its message is a run that reports
    /// progress on nothing, a message without its turn row is invisible to
    /// startup reconciliation, and a queue item settled without either is one
    /// that has been consumed and produced nothing.
    async fn write_prompt_row(
        &self,
        services: &Services,
        turn_id: &str,
        text: &str,
        queued: Option<&str>,
        context: &[crate::workspace::reference::PreparedContextItem],
    ) -> Result<String, String> {
        let conversation_id = self.conversation_id.as_str();
        let message_id = uuid::Uuid::new_v4().to_string();
        let now = now_ms();

        services
            .db
            .write(async |tx| {
                let head = crate::db::sea::ops::conversation::get(tx, conversation_id)
                    .await?
                    .and_then(|c| c.head_message_id);
                let row = crate::db::entity::message::Model {
                    turn_id: Some(turn_id.to_string()),
                    ..crate::db::sea::ops::message::new_row(&message_id, conversation_id, "user", text, now)
                };
                crate::db::sea::ops::message::append(tx, row, head.as_deref()).await?;
                crate::db::sea::ops::message_context_item::insert_prepared(tx, &message_id, context, now).await?;

                crate::db::sea::ops::turn::begin(tx, turn_id, conversation_id, TurnOrigin::Acp, None, now).await?;
                if let Some(queued) = queued {
                    // Refuses an item somebody has already taken, and rolls the
                    // whole thing back rather than writing a second row for it.
                    // The turn lease makes that all but impossible — two pumps
                    // cannot both hold the conversation — and "all but" is the
                    // wrong guarantee for a message that says "delete the old
                    // migration". An `interject` left over from a turn that has
                    // ended is still the next thing the user meant to happen.
                    crate::db::sea::ops::queue::spend(tx, conversation_id, queued, turn_id, &message_id, now).await?;
                }
                Ok(())
            })
            .await
            .map_err(|e: crate::db::sea::DbErr| e.to_string())?;

        Ok(message_id)
    }

    /// Land the transcript and report how the turn ended.
    ///
    /// Runs on every path out of `prompt`, success or not: a turn that failed
    /// half way still wrote text worth keeping, and the row it wrote is already
    /// on screen.
    async fn finish(
        &self,
        services: &Services,
        turn_id: &str,
        outcome: Result<serde_json::Value, PeerError>,
        lease: Option<crate::turn::TurnLease>,
        dropped_before: u64,
        owed: Owed,
        sent: PromptDelivery,
    ) -> Result<(), String> {
        // Before anything else can return early. The evidence is a reply the
        // *adapter* sent: `session/prompt` answering at all means it took the
        // prompt, and the prompt is where this was written. A `cancelled` stop
        // reason still means it was read — the user stopped the work, not the
        // reading — while an `Err` is a pipe that may have closed before the
        // request went out, and leaves both ledgers owing.
        //
        // `sent` is the half the outcome cannot carry, and getting it from the
        // outcome alone was a real defect: see [`PromptDelivery`].
        if sent.read_by(&outcome) && !owed.is_empty() {
            owed.settle(services, &self.shared).await;
        }

        // Above the early return below, because the window has to shut on every
        // path out of a turn and the one where the state is already gone is the
        // one most likely to leave something running. Keyed on the turn id, so
        // this cannot shut the *next* turn's window if it lands late — and
        // cheap for a session that has no bridge.
        if let Some(bridge) = &self.bridge {
            bridge.end_turn(turn_id);
        }

        let state = self.shared.turn.lock().ok().and_then(|mut slot| slot.take());
        let Some(state) = state else {
            drop(lease);
            self.retire_approvals(services, turn_id);
            return Err("the ACP turn lost its state".into());
        };

        // Before anything else, and on every path out of a turn. A question can
        // still be on screen when the turn ends — the adapter died with one
        // outstanding, or the reply came back an error — and nothing else will
        // ever answer it: the task waiting on it is parked, the entry stays in
        // the register, `all_pending_approvals` keeps handing it out, and a
        // reload draws a card for a turn that stopped minutes ago.
        //
        // Cancelling first is what releases that task, which then removes its
        // own entry; the sweep below is for whatever it did not reach. The
        // desktop does the same two things in `TurnGuard::drop`, for the same
        // reason, and this path had neither.
        state.cancel.cancel();
        self.retire_approvals(services, turn_id);

        // The last round. Earlier ones were written as they closed, each by the
        // prose that opened the next — so this is only ever the tail.
        //
        // Skipped when the row has nothing on it, which happens on exactly one
        // path: the next round was opened and then failed to, leaving a carried
        // id that already holds the previous round's answer. Completing it again
        // would replace that answer with nothing.
        let last_row = state.row;
        let last = if last_row.written {
            state.parent.clone()
        } else {
            self.shared.write_row(turn_id, &state.parent, &last_row).await
        };
        // Whatever was steered into the final round, which has no boundary of
        // its own to land at. Owed even on a failed turn: the agent took the
        // message, so the transcript has to show it was said.
        self.shared
            .write_interjections(turn_id, &last, &state.interjected)
            .await;

        // What the reply says about itself, before `stopReason` is believed.
        // Declaring `sessionFailure` at `initialize` changed the shape of a
        // failed prompt: the adapter answers `end_turn` and puts a typed
        // record in `_meta` instead of rejecting the request. Read only
        // `stopReason` and every such failure is a finished turn.
        let air_record = match &outcome {
            Ok(value) => value
                .get("_meta")
                .and_then(|m| serde_json::from_value::<protocol::AirMetaEnvelope>(m.clone()).ok())
                .and_then(|m| m.session_failure().and_then(mapping::notice_of)),
            Err(_) => None,
        };
        // Either the reply's own record, or one that arrived as a
        // `session_info_update` while the turn ran — the `auth_required` case,
        // which the adapter still rejects with a JSON-RPC error and reports
        // beside it. The reply's record wins when both exist: it is the later
        // word.
        let mut notice_error = state.error_notice.clone();
        if let Some(record) = air_record {
            if record.severity == AcpNoticeSeverity::Error {
                notice_error = Some(record.title.clone());
            }
            self.shared.record_notice(record, Some(turn_id.to_string())).await;
        }
        let carried_by_notice = notice_error.is_some();
        let (status, reason, error) = classify(&outcome, notice_error.as_deref());

        // An update the reader could not queue is a piece of this answer that
        // was never written down, and the rows above have already been saved
        // without it. Nothing downstream can tell: the transcript is
        // well-formed, just missing a paragraph or a tool's result.
        //
        // So a turn that lost one does not get to say it finished. Reporting
        // `Done` here is the failure mode with no symptom at all — the user
        // reads a truncated answer as the whole answer. Overriding a real
        // failure would be worse, so this only demotes success.
        //
        // A row the database refused is the same failure arriving from the
        // other side — the answer streamed, and it is not stored — so the two
        // are counted together rather than given separate rules.
        let lost = self.peer.dropped_notifications().saturating_sub(dropped_before);
        let unwritten = self.shared.unwritten_rows.swap(0, std::sync::atomic::Ordering::Relaxed);
        let (status, reason, error) = incomplete_unless_whole(status, reason, error, lost, unwritten);

        crate::agent::turn_record::finish(&services.db, turn_id, status, error.as_deref()).await;

        self.shared.emit(ChatStreamEvent::Stop {
            reason,
            message_id: Some(last_row.message_id),
            turn_id: turn_id.to_string(),
            conversation_id: self.conversation_id.clone(),
            input_tokens: Some(0),
            output_tokens: Some(0),
        });
        // The sidebar refetches on this; without it the conversation's preview
        // and timestamp stay at whatever they were before the turn.
        let _ = services.events.emit_conversation_updated(&self.conversation_id);

        drop(lease);

        // Now, and not before: the queue's next item wants a turn of its own,
        // and the lease it needs is the one that has just been dropped.
        //
        // A turn that did not reach an ending stops the queue instead. The
        // instructions behind a failure rest on the step that failed — "now
        // rename that function" means nothing if the function was never
        // created — so what happens next is a person's decision, not ours.
        match status {
            TurnStatus::Done => crate::agent::queue::pump_later(services, &self.conversation_id),
            _ => crate::agent::queue::hold(services, &self.conversation_id).await,
        }

        // A failure the adapter reported as a typed record is already in the
        // transcript, durably, with its category and what to do about it. The
        // composer's rejection path draws a transient bubble from the same
        // text, so that one is told the turn ended and nothing more.
        match outcome {
            // The caller hears about lost updates too. `acp_send` is awaited by
            // the composer, and a rejection is what unlocks it with an error
            // rather than with a tick.
            Ok(_) => match error {
                Some(e) if !carried_by_notice => Err(e),
                _ => Ok(()),
            },
            Err(_) if carried_by_notice => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    }

    /// Drop every question this turn left unanswered.
    ///
    /// Keyed by turn rather than by conversation: a later turn in the same
    /// conversation may already have questions of its own outstanding, and
    /// clearing those would strand *it* instead.
    fn retire_approvals(&self, services: &Services, turn_id: &str) {
        // Through `approval::retire_turn` rather than a bare `retain`, so a
        // question already claimed by its own deadline is not accounted for a
        // second time here.
        let retired = crate::approval::retire_turn(services, turn_id, crate::approval::RetireCause::TurnGone);
        if retired > 0 {
            tracing::debug!(
                retired,
                turn_id,
                conversation_id = %self.conversation_id,
                "dropped approvals nobody was left to answer"
            );
        }
    }

    /// Stop whatever this session is doing, without closing it.
    pub async fn cancel(&self) {
        let mut unprompted = false;
        if let Ok(slot) = self.shared.turn.lock()
            && let Some(state) = slot.as_ref()
        {
            state.cancel.cancel();
            unprompted = state.unprompted.is_some();
        }
        let _ = self
            .peer
            .notify(
                "session/cancel",
                serde_json::json!({ "sessionId": self.acp_session_id }),
            )
            .await;
        // A prompted turn ends when the adapter answers its prompt, which the
        // cancel makes it do. An unprompted one has no prompt to answer, so it
        // is ended here rather than left for an `idle` a stopped cycle may not
        // send.
        if unprompted {
            self.shared.close_unprompted(Ending::Stopped, None).await;
        }
    }

    /// Whether the agent is in the middle of a turn nobody prompted.
    pub fn working_unprompted(&self) -> bool {
        self.shared
            .turn
            .lock()
            .is_ok_and(|t| t.as_ref().is_some_and(|t| t.unprompted.is_some()))
    }

    /// End the session and the process behind it.
    pub async fn close(&self) {
        self.cancel().await;
        if self.closes_sessions
            && self.peer.is_alive()
            && let Ok(params) = serde_json::to_value(protocol::CloseSessionParams {
                session_id: self.acp_session_id.clone(),
            })
        {
            let _ = tokio::time::timeout(Duration::from_secs(3), self.peer.request("session/close", params)).await;
        }
        self.peer.stop().await;
        if let Some(bridge) = &self.bridge {
            bridge.stop();
        }
    }
}

/// Demote a turn that would report `Done` while missing part of its answer.
///
/// Shared by the two ways a turn ends — `finish` and an unprompted turn's
/// close — because the rule is about the transcript, not about who asked.
fn incomplete_unless_whole(
    status: TurnStatus,
    reason: ChatStopReason,
    error: Option<String>,
    lost: u64,
    unwritten: usize,
) -> (TurnStatus, ChatStopReason, Option<String>) {
    if (lost == 0 && unwritten == 0) || status != TurnStatus::Done {
        return (status, reason, error);
    }
    tracing::error!(lost, unwritten, "an ACP turn's transcript is incomplete");
    let why = if unwritten > 0 {
        format!("{unwritten} part(s) of this answer could not be saved, so it is incomplete.")
    } else {
        format!("{lost} update(s) from Claude Code were dropped, so this answer is incomplete.")
    };
    (TurnStatus::Failed, ChatStopReason::Error, Some(why))
}

/// What goes in `mcpServers`, for whichever way a session is being opened.
///
/// Empty when there is no bridge, which the field requires anyway: the spec
/// makes it mandatory even when there is nothing in it.
fn advertised(bridge: Option<&Arc<bridge::Bridge>>) -> Vec<serde_json::Value> {
    bridge.map(|b| vec![b.descriptor()]).unwrap_or_default()
}

/// The directory to tell the agent about, which is not always the one this app
/// holds.
///
/// An adapter launched with `docker run -v C:\work\repo:/repo …` is on the far
/// side of a wall: `C:\work\repo` names nothing it can reach. Sending it
/// anyway is not a subtle failure — `session/new` refuses a directory that does
/// not exist, so a containerised adapter simply never opens a session, and the
/// message says the path is wrong rather than that it is in the wrong
/// coordinate system.
///
/// **The mounts come from the command the user already wrote.** A mount list
/// configured beside it is one that can disagree with it, and the disagreement
/// looks exactly like this failure. See [`bridge::mounts`].
///
/// A path that maps nowhere is left alone rather than guessed at: the adapter's
/// own error about a directory it cannot find is more use than one this app
/// invented, and an empty map — every non-container adapter — is the identity.
///
/// [`bridge::mounts`]: super::mounts
fn cwd_for_agent(cwd: &str, mounts: &super::mounts::MountMap) -> String {
    if mounts.is_empty() {
        return cwd.to_string();
    }
    match mounts.to_container(std::path::Path::new(cwd)) {
        Some(inside) => {
            tracing::debug!(inside = %inside, "translated the working directory for a containerised adapter");
            inside
        }
        None => {
            tracing::warn!(
                "this conversation's directory is not inside any of the adapter's mounts; \
                 sending it unchanged, which the agent will probably refuse"
            );
            cwd.to_string()
        }
    }
}

/// The two openers' parameters, built where a test can reach them.
///
/// **There are two ways into a session and they are easy to get out of step.**
/// A resumed session builds its query through `session/load`, so a bridge
/// advertised only at `session/new` gives a conversation its tools until the
/// app is next restarted and none afterwards — a feature that appears to break
/// itself overnight, on a path nothing else exercises.
///
/// These are free functions rather than the closures they replaced because a
/// test asserting on `advertised` alone proves nothing about either caller:
/// mutating `session/load` back to `Vec::new()` left such a test green. The
/// seam has to be where the parameters are actually assembled.
fn new_session_params(
    cwd: &str,
    bridge: Option<&Arc<bridge::Bridge>>,
    meta: Option<protocol::SessionMeta>,
    mounts: &super::mounts::MountMap,
) -> protocol::NewSessionParams {
    protocol::NewSessionParams {
        cwd: cwd_for_agent(cwd, mounts),
        mcp_servers: advertised(bridge),
        meta,
    }
}

fn load_session_params(
    resume: &str,
    cwd: &str,
    bridge: Option<&Arc<bridge::Bridge>>,
    meta: Option<protocol::SessionMeta>,
    mounts: &super::mounts::MountMap,
) -> protocol::LoadSessionParams {
    protocol::LoadSessionParams {
        session_id: resume.to_string(),
        cwd: cwd_for_agent(cwd, mounts),
        mcp_servers: advertised(bridge),
        meta,
    }
}

fn resume_session_params(
    resume: &str,
    cwd: &str,
    bridge: Option<&Arc<bridge::Bridge>>,
    meta: Option<protocol::SessionMeta>,
    mounts: &super::mounts::MountMap,
) -> protocol::ResumeSessionParams {
    protocol::ResumeSessionParams {
        session_id: resume.to_string(),
        cwd: cwd_for_agent(cwd, mounts),
        mcp_servers: advertised(bridge),
        meta,
    }
}

fn describe(peer: &Peer, error: PeerError) -> String {
    match error {
        PeerError::Dead(m) => m,
        PeerError::Rpc { message, .. } if peer.is_alive() => message,
        PeerError::Rpc { message, .. } => format!("{message} (the adapter has since stopped)"),
    }
}

/// How a turn ended, from the reply to `session/prompt` and from what the
/// adapter said about the turn while it ran.
///
/// `notice_error` is the title of an `error`-severity AIR incident recorded
/// for this turn — off the reply's own `_meta`, or off a `session_info_update`
/// that arrived mid-turn — and it wins over the reply: with `sessionFailure`
/// declared, the adapter reports a failed prompt as `stopReason: end_turn`
/// with the record beside it, so the stop reason alone reads a failure as a
/// finished turn. A warning is not passed here; it changes nothing.
///
/// Pure, and separate from `finish`, so the four cases can be pinned without a
/// database: a typed failure on a clean reply, a warning on one, a cancel with
/// a warning, and a JSON-RPC rejection with a session-scoped record beside it.
fn classify(
    outcome: &Result<serde_json::Value, PeerError>,
    notice_error: Option<&str>,
) -> (TurnStatus, ChatStopReason, Option<String>) {
    if let Some(title) = notice_error {
        return (TurnStatus::Failed, ChatStopReason::Error, Some(title.to_string()));
    }
    match outcome {
        Ok(value) => match value.get("stopReason").and_then(|v| v.as_str()) {
            Some(raw) => match ChatStopReason::try_from(raw) {
                Ok(reason @ ChatStopReason::Cancelled) => (TurnStatus::Cancelled, reason, None),
                Ok(reason @ (ChatStopReason::Error | ChatStopReason::LoopDetected)) => {
                    (TurnStatus::Failed, reason, None)
                }
                Ok(reason) => (TurnStatus::Done, reason, None),
                Err(error) => (TurnStatus::Failed, ChatStopReason::Error, Some(error)),
            },
            None => (
                TurnStatus::Failed,
                ChatStopReason::Error,
                Some("ACP prompt response is missing `stopReason`".to_string()),
            ),
        },
        Err(e) => (TurnStatus::Failed, ChatStopReason::Error, Some(e.to_string())),
    }
}

#[cfg(test)]
mod classify_tests {
    use super::*;

    fn ended(stop: &str) -> Result<serde_json::Value, PeerError> {
        Ok(serde_json::json!({ "stopReason": stop }))
    }

    /// The whole reason `sessionFailure` had to be read and not merely
    /// declared: a typed failure arrives on an `end_turn`.
    #[test]
    fn a_typed_failure_on_a_clean_reply_fails_the_turn_with_its_title() {
        let (status, reason, error) = classify(&ended("end_turn"), Some("Rate limit reached."));
        assert_eq!(status, TurnStatus::Failed);
        assert_eq!(reason, ChatStopReason::Error);
        assert_eq!(error.as_deref(), Some("Rate limit reached."));
    }

    /// A warning is not an error and never reaches `classify`; the reply
    /// stands on its own.
    #[test]
    fn a_reply_with_no_error_notice_is_read_off_its_stop_reason() {
        assert_eq!(classify(&ended("end_turn"), None).0, TurnStatus::Done);
        assert_eq!(classify(&ended("cancelled"), None).0, TurnStatus::Cancelled);
        assert_eq!(classify(&ended("max_tokens"), None).0, TurnStatus::Done);
        let (status, _, error) = classify(&Ok(serde_json::json!({})), None);
        assert_eq!(status, TurnStatus::Failed);
        assert!(error.unwrap().contains("stopReason"));
    }

    /// The `auth_required` shape: the adapter still rejects, and the typed
    /// record that arrived beside the rejection is the better message.
    #[test]
    fn a_rejection_with_a_session_scoped_record_reports_the_record() {
        let outcome = Err(PeerError::rpc("Authentication required"));
        let (status, reason, error) = classify(&outcome, Some("Sign in to continue using Claude."));
        assert_eq!(status, TurnStatus::Failed);
        assert_eq!(reason, ChatStopReason::Error);
        assert_eq!(error.as_deref(), Some("Sign in to continue using Claude."));

        let (status, _, error) = classify(&outcome, None);
        assert_eq!(status, TurnStatus::Failed);
        assert!(error.unwrap().contains("Authentication required"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::protocol::{ConfigOptionValue, SessionConfigOption};

    /// The retry logic that `handshake` and `load` inline. Extracted here so
    /// the contract — one attempt with, one without, the right error reported —
    /// can be stated once and tested without a child process or a `Send` bound.
    ///
    /// **Not used outside `#[cfg(test)]`.** An `AsyncFn` closure that captures
    /// references produces a future whose `Send` bound Tauri's macro cannot
    /// satisfy for arbitrary lifetimes, so the two call sites inline this
    /// shape instead. Moving it here keeps it testable without infecting the
    /// shell crate's compilation.
    async fn ask_for_the_thinking<T>(
        conversation_id: &str,
        what_happened: &str,
        open: impl AsyncFn(protocol::SessionMeta) -> Result<T, String>,
    ) -> Result<T, String> {
        match open(protocol::SessionMeta::with_thinking()).await {
            Ok(session) => Ok(session),
            Err(refused) => {
                let plain = open(protocol::SessionMeta::default()).await;
                if plain.is_ok() {
                    tracing::warn!(
                        error = %refused,
                        conversation_id = %conversation_id,
                        "the agent refused the session options; {what_happened} without them, so no thinking will be shown"
                    );
                }
                plain
            }
        }
    }

    fn select(id: &str, current: &str, values: &[&str]) -> SessionConfigOption {
        SessionConfigOption {
            id: id.into(),
            name: id.into(),
            description: None,
            category: Some(id.into()),
            kind: Some("select".into()),
            current_value: Some(serde_json::Value::String(current.into())),
            options: values
                .iter()
                .map(|v| ConfigOptionValue {
                    value: (*v).into(),
                    name: (*v).into(),
                    description: None,
                })
                .collect(),
        }
    }

    /// **An agent that cannot take the options still gets a session.**
    ///
    /// The ask reaches the user's own `claude` as a command-line flag and this
    /// app pins neither the CLI nor the adapter: an unknown option is not
    /// ignored, it exits 1 before the process runs. Insisted on, that would be
    /// no hosted session at all rather than a session without visible thinking —
    /// on every conversation, for a setting nobody chose.
    #[tokio::test]
    async fn a_session_that_cannot_take_the_options_is_opened_without_them() {
        let asked = std::sync::Mutex::new(Vec::new());
        let record = |meta: &protocol::SessionMeta| asked.lock().unwrap().push(meta.thinking);

        // The old binary: everything is fine except the flag.
        let opened = ask_for_the_thinking("c1", "opened", async |meta| {
            record(&meta);
            if meta.thinking {
                Err("unknown option '--thinking-display'".to_string())
            } else {
                Ok("sess-1")
            }
        })
        .await;
        assert_eq!(opened, Ok("sess-1"), "the session is worth more than the display");
        assert_eq!(
            &*asked.lock().unwrap(),
            &[true, false],
            "asked once with the options and once without, in that order"
        );

        // The ordinary one: asked once, and never asked again.
        asked.lock().unwrap().clear();
        let opened = ask_for_the_thinking("c1", "opened", async |meta| {
            record(&meta);
            Ok::<_, String>("sess-2")
        })
        .await;
        assert_eq!(opened, Ok("sess-2"));
        assert_eq!(
            &*asked.lock().unwrap(),
            &[true],
            "a working agent must not pay for a second round trip"
        );

        // Not signed in, which has nothing to do with the options. The retry
        // happens anyway — there is no way to tell the two apart from here —
        // but what the user is shown is the failure of the attempt that asked
        // for nothing extra, not one that can be blamed on a flag.
        asked.lock().unwrap().clear();
        let refused = ask_for_the_thinking("c1", "opened", async |meta| {
            record(&meta);
            Err::<&str, _>(if meta.thinking {
                "unknown option '--thinking-display'".to_string()
            } else {
                "not authenticated".to_string()
            })
        })
        .await;
        assert_eq!(
            refused,
            Err("not authenticated".to_string()),
            "the real reason survives, rather than being masked by the options"
        );
        assert_eq!(&*asked.lock().unwrap(), &[true, false], "and it stops at two");
    }

    /// A hosted prompt is one lump of text, so anything that has to be
    /// explained goes in front of the message rather than beside it — and when
    /// there is nothing to explain, the message is passed through untouched
    /// rather than wrapped in an empty frame.
    #[tokio::test]
    async fn what_is_owed_goes_in_front_of_the_message_and_nothing_else_does() {
        let plain = Owed::default();
        assert!(plain.is_empty());
        assert_eq!(plain.in_front_of("do the thing"), "do the thing");

        let db = crate::db::sea::sea_test_db().await;
        crate::db::sea::execute_for_tests(
            &db,
            "INSERT INTO conversations (id, title, created_at, updated_at) VALUES ('c1', 't', 0, 0)",
        )
        .await
        .unwrap();
        db.write(async |tx| {
            use crate::db::sea::ops::turn;
            turn::begin(tx, "dead", "c1", crate::turn::TurnOrigin::Acp, None, 1000).await?;
            turn::set_phase(tx, "dead", TurnPhase::RunningTool, Some("Bash"), 1001).await
        })
        .await
        .unwrap();
        let coordinator = std::sync::Arc::new(crate::turn::TurnCoordinator::new());

        let owed = Owed {
            turns: crate::agent::interrupted::load_block(&db, &coordinator, "c1", "asking")
                .await
                .unwrap(),
            queued: None,
            shell: None,
            board_attached: None,
            memory_lost: false,
            tools_lost: false,
        };
        assert!(!owed.is_empty(), "a turn killed inside a tool is owed an explanation");

        let sent = owed.in_front_of("carry on");
        assert!(sent.starts_with("<interrupted_turn>"), "{sent}");
        assert!(sent.ends_with("carry on"), "{sent}");
        assert!(
            sent.contains("Bash") && sent.contains("may have taken effect"),
            "a hosted turn caught inside a tool says the dangerous thing, not the mild one: {sent}"
        );

        // And the blindness goes first. The other two describe things that
        // happened inside a conversation the agent is assumed to be following;
        // this one says it is following none of it, which changes how the rest
        // should be read.
        let blind = Owed {
            turns: crate::agent::interrupted::load_block(&db, &coordinator, "c1", "asking")
                .await
                .unwrap(),
            queued: None,
            shell: None,
            board_attached: None,
            memory_lost: true,
            tools_lost: false,
        };
        let sent = blind.in_front_of("carry on");
        assert!(sent.starts_with("<no_session_memory>"), "{sent}");
        assert!(
            sent.find("<no_session_memory>") < sent.find("<interrupted_turn>"),
            "{sent}"
        );
        assert!(sent.ends_with("carry on"));

        // On its own it is still worth saying, and still nothing more than a
        // prefix — the message itself is untouched.
        let alone = Owed {
            memory_lost: true,
            ..Owed::default()
        };
        assert!(!alone.is_empty());

        let attached_only = Owed {
            board_attached: Some(PendingBoardAttach {
                task_id: "card-1".into(),
                rendered: crate::board_collab::format_board_attached_message(
                    "Quick feature",
                    crate::db::entity::board_task::BoardStage::Running,
                    "meridian",
                ),
            }),
            ..Owed::default()
        };
        assert!(!attached_only.is_empty());
        let attached_prompt = attached_only.in_front_of("keep going");
        assert!(attached_prompt.starts_with("<board_attached "), "{attached_prompt}");
        assert!(attached_prompt.ends_with("keep going"), "{attached_prompt}");
        assert!(alone.in_front_of("hello").ends_with("\n\nhello"));

        let shell = Owed {
            shell: Some(PendingShellContext {
                item_ids: vec!["item-1".into()],
                rendered: "<untrusted_context>\ncommand output\n</untrusted_context>".into(),
            }),
            ..Owed::default()
        };
        assert!(!shell.is_empty());
        let sent = shell.in_front_of("explain the result");
        assert!(sent.starts_with("<untrusted_context>"), "{sent}");
        assert!(sent.ends_with("explain the result"), "{sent}");
    }

    /// A capability that was promised and is missing has to be *said*, not
    /// logged. The inverse of the `hooks/` rule and for a stated reason: a
    /// missed review costs one review, while an agent that cannot see its tools
    /// works around them or claims to have used them.
    #[test]
    fn a_missing_tool_bridge_is_something_the_agent_is_told() {
        let lost = Owed {
            tools_lost: true,
            ..Owed::default()
        };
        assert!(!lost.is_empty(), "a session with no tools has something to say");

        let sent = lost.in_front_of("what do you remember?");
        assert!(sent.contains("<meridian_tools_unavailable>"), "{sent}");
        assert!(sent.ends_with("what do you remember?"), "{sent}");
        // Explicit, because a model told only that something failed tends to
        // apologise for the app rather than get on with the question.
        assert!(sent.contains("Do not claim to have used them"), "{sent}");
    }

    /// And it goes behind the memory notice: that one says the agent cannot see
    /// the conversation at all, which changes how everything after it reads.
    #[test]
    fn the_blindness_notice_still_comes_before_the_tools_one() {
        let both = Owed {
            memory_lost: true,
            tools_lost: true,
            ..Owed::default()
        };
        let sent = both.in_front_of("hello");
        assert!(
            sent.find("<no_session_memory>") < sent.find("<meridian_tools_unavailable>"),
            "{sent}"
        );
    }

    /// A session that never asked for tools is not missing any. An import opens
    /// a session only to read its recital, and a notice there would be an
    /// apology for a capability nobody wanted.
    #[test]
    fn a_session_that_wanted_no_tools_says_nothing_about_them() {
        let quiet = Owed::default();
        assert!(quiet.is_empty());
        assert_eq!(quiet.in_front_of("hello"), "hello");
    }

    /// Both ways of opening a session advertise the same thing.
    ///
    /// The failure this is about does not look like a bug at first: a bridge
    /// advertised at `session/new` and forgotten at `session/load` gives a
    /// conversation its tools until the app restarts and none afterwards.
    #[tokio::test]
    async fn a_resumed_session_advertises_the_same_bridge_as_a_new_one() {
        let dir = tempfile::tempdir().unwrap();
        let services = bare_services(dir.path()).await;
        let bridge = bridge::Bridge::start(services, "c-1", None, dir.path().join("logs"))
            .await
            .expect("the bridge binds");

        // Through the constructors the openers actually use. Asserting on
        // `advertised` instead left this green while `session/load` was mutated
        // back to `Vec::new()` — the assertion was beside the defect.
        let opened = new_session_params(
            "/repo",
            Some(&bridge),
            Some(protocol::SessionMeta::default()),
            &mounts::MountMap::default(),
        );
        let loaded = load_session_params(
            "s-1",
            "/repo",
            Some(&bridge),
            Some(protocol::SessionMeta::default()),
            &mounts::MountMap::default(),
        );
        let resumed = resume_session_params("s-1", "/repo", Some(&bridge), None, &mounts::MountMap::default());

        assert_eq!(opened.mcp_servers.len(), 1, "a new session was given no tools");
        assert_eq!(
            opened.mcp_servers, loaded.mcp_servers,
            "a loaded session would have lost its tools"
        );
        assert_eq!(
            opened.mcp_servers, resumed.mcp_servers,
            "a resumed session would have lost its tools"
        );
        assert_eq!(opened.mcp_servers[0]["name"], serde_json::json!("meridian"));

        bridge.stop();
    }

    /// A new conversation's bridge starts before the conversation row exists.
    /// Reading the row there was "Record not found" on every new hosted
    /// conversation, which then had no Meridian tools until it was reopened.
    #[tokio::test]
    async fn a_new_conversations_bridge_does_not_need_its_row() {
        let dir = tempfile::tempdir().unwrap();
        let services = bare_services(dir.path()).await;

        let bridge = AcpSession::start_bridge(&services, "not-written-yet", ProjectOf::Known(None))
            .await
            .expect("the project is handed over, not read back");
        bridge.stop();

        assert!(
            AcpSession::start_bridge(&services, "not-written-yet", ProjectOf::Stored)
                .await
                .is_err(),
            "the premise: there is no row to read"
        );
    }

    /// And a session opened without one advertises nothing rather than a
    /// half-filled descriptor. The field is mandatory even when empty.
    /// **What a containerised adapter is told the directory is.**
    ///
    /// Not a display nicety: `session/new` refuses a directory that does not
    /// exist, and `C:\work\repo` does not exist inside the container. Sent
    /// unchanged, the session never opens and the message says the path is
    /// wrong rather than that it is in the wrong coordinate system.
    ///
    /// Through the constructors both openers use, for the reason the bridge
    /// test above records: asserting on the translation helper alone stayed
    /// green while one of the two call sites was mutated away.
    #[test]
    fn a_containerised_adapter_is_told_the_path_it_can_reach() {
        let mounts = mounts::MountMap::from_command(
            "docker",
            &["run", "-v", "C:\\work\\repo:/repo", "img"]
                .iter()
                .map(|s| s.to_string())
                .collect::<Vec<_>>(),
        );

        let opened = new_session_params("C:\\work\\repo", None, Some(protocol::SessionMeta::default()), &mounts);
        assert_eq!(opened.cwd, "/repo");
        let resumed = load_session_params(
            "s-1",
            "C:\\work\\repo",
            None,
            Some(protocol::SessionMeta::default()),
            &mounts,
        );
        assert_eq!(
            resumed.cwd, "/repo",
            "a resumed session was sent a path the container cannot reach"
        );
    }

    /// The ordinary adapter shares this filesystem, so the translation is the
    /// identity and the host path goes through untouched.
    #[test]
    fn an_ordinary_adapter_is_told_the_host_path() {
        let none = mounts::MountMap::default();
        assert_eq!(
            new_session_params("C:\\work\\repo", None, Some(protocol::SessionMeta::default()), &none).cwd,
            "C:\\work\\repo"
        );
        assert_eq!(
            load_session_params(
                "s-1",
                "/home/me/repo",
                None,
                Some(protocol::SessionMeta::default()),
                &none
            )
            .cwd,
            "/home/me/repo"
        );
    }

    /// A directory outside every mount is sent as it stands rather than
    /// guessed at. The adapter's own "no such directory" names the path it
    /// actually looked for, which is more use than one this app invented.
    #[test]
    fn a_directory_outside_the_mounts_is_not_invented() {
        let mounts = mounts::MountMap::from_command(
            "docker",
            &["run", "-v", "/home/me/repo:/repo", "img"]
                .iter()
                .map(|s| s.to_string())
                .collect::<Vec<_>>(),
        );
        assert_eq!(
            new_session_params("/somewhere/else", None, Some(protocol::SessionMeta::default()), &mounts).cwd,
            "/somewhere/else"
        );
    }

    #[test]
    fn a_session_with_no_bridge_advertises_an_empty_list() {
        assert!(
            new_session_params(
                "/repo",
                None,
                Some(protocol::SessionMeta::default()),
                &mounts::MountMap::default()
            )
            .mcp_servers
            .is_empty()
        );
        assert!(
            load_session_params(
                "s-1",
                "/repo",
                None,
                Some(protocol::SessionMeta::default()),
                &mounts::MountMap::default()
            )
            .mcp_servers
            .is_empty()
        );
        let encoded =
            serde_json::to_value(new_session_params("/repo", None, None, &mounts::MountMap::default())).unwrap();
        assert_eq!(encoded["mcpServers"], serde_json::json!([]), "{encoded}");
        assert!(
            encoded.get("_meta").is_none(),
            "standard ACP must omit _meta: {encoded}"
        );
    }

    /// What an ended turn proves about the explanations it carried.
    ///
    /// The regression this pins is the third row: a turn stopped before its
    /// request was first polled is written up from a reply this app composes
    /// itself, so `outcome.is_ok()` says nothing about whether anything was
    /// read. Settling on it spends the interrupted-turn report, the in-doubt
    /// queue items and the memory-loss notice on an agent that never saw them,
    /// and all three clear exactly once.
    #[test]
    fn only_a_reply_the_adapter_actually_sent_settles_what_is_owed() {
        let ended = |stop: &str| Ok(serde_json::json!({ "stopReason": stop }));
        let died = || Err(PeerError::Dead("the ACP adapter exited with code 1".into()));

        assert!(PromptDelivery::Sent.read_by(&ended("end_turn")));
        // The user stopped the work, not the reading: the prompt went out and
        // came back, so what rode on it was read.
        assert!(PromptDelivery::Sent.read_by(&ended("cancelled")));

        assert!(
            !PromptDelivery::NeverSent.read_by(&ended("cancelled")),
            "a reply this app wrote itself is not evidence about the agent"
        );
        assert!(
            !PromptDelivery::Sent.read_by(&died()),
            "a pipe that closed may have closed before the request went out"
        );
        assert!(!PromptDelivery::NeverSent.read_by(&died()));
    }

    #[test]
    fn current_workspace_snapshot_rides_the_acp_prompt_without_a_live_at_trigger() {
        let context = crate::workspace::reference::PreparedContextItem {
            id: "ctx".into(),
            kind: crate::workspace::reference::MessageContextKind::ProjectFile,
            content: "frozen bytes".into(),
            display_path: Some("src/lib.rs".into()),
            line_start: None,
            line_end: None,
            content_hash: "hash".into(),
            byte_count: 12,
            line_count: 1,
            token_count: 3,
            truncated: 0,
            metadata: None,
        };

        let payload = prompt_with_workspace_context("inspect @src/lib.rs", &[context]);

        assert!(payload.starts_with("inspect `src/lib.rs`"));
        assert!(!payload.contains("@src/lib.rs"));
        assert!(payload.contains("<untrusted_context>"));
        assert!(payload.contains("frozen bytes"));
    }

    #[test]
    fn pending_shell_output_is_placed_before_the_next_acp_prompt() {
        let owed = Owed {
            shell: Some(PendingShellContext {
                item_ids: vec!["item".into()],
                rendered: "<untrusted_context>\ncommand result\n</untrusted_context>".into(),
            }),
            ..Owed::default()
        };

        let payload = owed.in_front_of("next question");

        assert!(payload.starts_with("<untrusted_context>\ncommand result"));
        assert!(payload.ends_with("next question"));
    }

    fn attached(text: &str, attachments: Vec<protocol::PromptBlock>) -> super::super::attachments::Prepared {
        super::super::attachments::Prepared {
            text: text.into(),
            attachments,
        }
    }

    /// A message without attachments is still exactly one text block, whatever
    /// it holds — empty included — so nothing about the wire moved for it.
    #[test]
    fn a_prompt_without_attachments_is_one_text_block() {
        let owed = Owed::default();
        assert_eq!(
            assemble_prompt(&owed, attached("fix the queue", Vec::new()), &[]),
            vec![protocol::PromptBlock::text("fix the queue")]
        );
        assert_eq!(
            assemble_prompt(&owed, attached("", Vec::new()), &[]),
            vec![protocol::PromptBlock::text("")]
        );
    }

    /// The notices, the message and its context stay one block, first; the
    /// attachments follow in their order. An attachment-only message with
    /// nothing owed sends no empty text block, which the Messages API refuses.
    #[test]
    fn attachments_follow_the_text_block_and_an_empty_one_is_left_out() {
        let image = vec![
            protocol::PromptBlock::text("[Attachment 1: image]"),
            protocol::PromptBlock::Image {
                data: "iVBORw0K".into(),
                mime_type: "image/png".into(),
            },
        ];
        let owed = Owed {
            memory_lost: true,
            ..Owed::default()
        };
        let prompt = assemble_prompt(&owed, attached("what is this", image.clone()), &[]);
        assert_eq!(prompt.len(), 3);
        let protocol::PromptBlock::Text { text } = &prompt[0] else {
            panic!("the text block has to lead, got {:?}", prompt[0]);
        };
        assert!(text.starts_with(NO_MEMORY) && text.ends_with("what is this"));
        assert_eq!(prompt[1..], image[..]);

        assert_eq!(
            assemble_prompt(&Owed::default(), attached("", image.clone()), &[]),
            image
        );
        // Owed with no message still has something to say, and says it first.
        let alone = assemble_prompt(&owed, attached("", image.clone()), &[]);
        assert_eq!(alone[0], protocol::PromptBlock::text(NO_MEMORY));
    }

    #[test]
    fn pending_shell_context_batches_items_and_receipts_only_what_was_injected() {
        let item = |id: &str, content: String| crate::db::entity::message_context_item::Model {
            id: id.into(),
            message_id: format!("message-{id}"),
            position: 0,
            kind: crate::workspace::reference::MessageContextKind::ShellOutput,
            content,
            display_path: None,
            line_start: None,
            line_end: None,
            content_hash: "hash".into(),
            byte_count: 0,
            line_count: 1,
            token_count: 1,
            truncated: crate::db::types::SqlBool::FALSE,
            metadata: None,
            created_at: 1,
        };
        let repeat = crate::workspace::reference::MAX_MODEL_SHELL_CONTEXT_BYTES;
        let candidates = vec![
            item("first", "FIRST".repeat(repeat)),
            item("deferred", "DEFERRED".repeat(repeat)),
        ];

        let batch = bounded_pending_shell_context(&candidates)
            .unwrap()
            .expect("one item fits");

        assert_eq!(batch.item_ids, vec!["first".to_string()]);
        assert!(batch.rendered.len() <= MAX_ACP_PENDING_SHELL_BYTES);
        assert!(batch.rendered.contains("FIRST"));
        assert!(!batch.rendered.contains("DEFERRED"));

        let small = (0..6)
            .map(|index| item(&format!("item-{index}"), "ok".into()))
            .collect::<Vec<_>>();
        let batch = bounded_pending_shell_context(&small).unwrap().expect("small items fit");
        assert_eq!(
            batch.item_ids,
            vec![
                "item-0".to_string(),
                "item-1".to_string(),
                "item-2".to_string(),
                "item-3".to_string(),
            ]
        );
    }

    use super::super::mounts;
    use crate::services::bare_services;

    fn update(json: serde_json::Value) -> SessionNotification {
        serde_json::from_value(serde_json::json!({ "sessionId": "s", "update": json })).expect("a session update")
    }

    fn call(id: &str, name: &str, args: serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "sessionUpdate": "tool_call",
            "toolCallId": id,
            "_meta": { "claudeCode": { "toolName": name } },
            "rawInput": args,
        })
    }

    /// The repeat announcement that arrives after the round it belonged to has
    /// closed.
    ///
    /// The adapter announces a call twice — once when it knows one is coming,
    /// once when the input has streamed — from two sources that can arrive in
    /// either order. `Call(A) → Result(A) → Call(B)` rotates the round, so by
    /// the time the second `A` lands the open row holds only `B`.
    ///
    /// Deduplicated against that row, as this did, the repeat reads as new: a
    /// second card for `A` that no result will ever close, and a round whose
    /// `results.len() >= tool_calls.len()` can never come true — which is the
    /// test that puts the turn's phase back to `Streaming`, so it sits at
    /// `RunningTool` for the rest of the turn and a crash there is reported as
    /// "a tool may already have run".
    #[tokio::test]
    async fn a_repeated_tool_call_is_not_a_second_card_once_its_round_has_closed() {
        let dir = std::env::temp_dir().join(format!("meridian-acp-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let shared = live_turn(&dir).await;
        let services = shared.services.clone();

        // The first announcement is the placeholder one: the adapter knows a
        // call is coming and not yet what it is.
        shared.absorb(update(call("A", "Bash", serde_json::json!({})))).await;
        shared
            .absorb(update(serde_json::json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "A",
                "status": "completed",
                "content": [{ "type": "content", "content": { "type": "text", "text": "a.txt" } }],
            })))
            .await;
        // Opens the next round: the row holding `A` is written out here.
        shared
            .absorb(update(call("B", "Read", serde_json::json!({ "file_path": "a.txt" }))))
            .await;
        // And now the adapter's other source finally gets round to `A`, with
        // the arguments it did not have the first time.
        shared
            .absorb(update(call("A", "Bash", serde_json::json!({ "command": "ls" }))))
            .await;

        let calls = shared.with_turn(|t| t.row.tool_calls.clone()).unwrap();
        assert_eq!(
            calls.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
            vec!["B"],
            "the late repeat of A landed on B's round"
        );

        // Not dropped either. The row it belongs to is in the database by now,
        // and `{}` left there is indistinguishable from a call that took no
        // arguments — in the transcript and in the audit copy alike.
        let stored = {
            crate::db::sea::ops::message::list(&services.db, "c1")
                .await
                .unwrap()
                .into_iter()
                .filter_map(|m| m.tool_calls)
                .flat_map(|json| crate::agent::tool_calls::parse_openai_tool_calls(Some(&json)).unwrap())
                .find(|c| c.id == "A")
                .expect("A's row was written")
        };
        assert_eq!(
            stored.arguments, r#"{"command":"ls"}"#,
            "the late arguments reached the row"
        );

        // And the round can still settle, which is the half that decides the
        // turn phase. With A wrongly on it, one result never reaches two calls.
        shared
            .absorb(update(serde_json::json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "B",
                "status": "completed",
                "content": [{ "type": "content", "content": { "type": "text", "text": "hello" } }],
            })))
            .await;
        let (results, calls) = shared
            .with_turn(|t| (t.row.results.len(), t.row.tool_calls.len()))
            .unwrap();
        assert!(results >= calls, "{results} result(s) for {calls} call(s)");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Parallel calls share a round. Settling on the first result used to
    /// rotate as soon as any prose arrived, so B's result landed on a new row
    /// that had never asked for it.
    #[tokio::test]
    async fn a_thought_between_parallel_results_stays_on_the_same_round() {
        let dir = std::env::temp_dir().join(format!("meridian-acp-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let shared = live_turn(&dir).await;

        shared.absorb(update(call("A", "Bash", serde_json::json!({})))).await;
        shared.absorb(update(call("B", "Read", serde_json::json!({})))).await;
        shared
            .absorb(update(serde_json::json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "A",
                "status": "completed",
                "content": [{ "type": "content", "content": { "type": "text", "text": "a" } }],
            })))
            .await;
        shared
            .absorb(update(serde_json::json!({
                "sessionUpdate": "agent_thought_chunk",
                "content": { "type": "text", "text": "hmm" },
            })))
            .await;
        shared
            .absorb(update(serde_json::json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "B",
                "status": "completed",
                "content": [{ "type": "content", "content": { "type": "text", "text": "b" } }],
            })))
            .await;

        let (calls, results, reasoning, settled) = shared
            .with_turn(|t| {
                (
                    t.row.tool_calls.iter().map(|c| c.id.clone()).collect::<Vec<_>>(),
                    t.row.results.iter().map(|(id, _, _)| id.clone()).collect::<Vec<_>>(),
                    t.row.reasoning.clone(),
                    t.row.settled,
                )
            })
            .unwrap();
        assert_eq!(calls, vec!["A".to_string(), "B".to_string()]);
        assert_eq!(results, vec!["A".to_string(), "B".to_string()]);
        assert!(reasoning.contains("hmm"), "{reasoning}");
        assert!(settled);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A conversation `c1` with turn `t1` running and its first assistant row
    /// open — the state `prompt_with` leaves a session in once the prompt is
    /// out.
    pub(super) async fn live_turn(dir: &std::path::Path) -> Shared {
        let services = bare_services(dir).await;
        services
            .db
            .write(async |tx| {
                crate::db::sea::ops::conversation::create(tx, "c1", Some("t"), None, None, 0).await?;
                crate::db::sea::ops::turn::begin(tx, "t1", "c1", TurnOrigin::Acp, None, 1000).await
            })
            .await
            .unwrap();
        let first = begin_assistant(
            &services.db,
            "c1",
            "t1",
            (None, Some(TEST_PROVIDER_LABEL)),
            "claude-code",
            None,
        )
        .await
        .unwrap();
        Shared {
            services,
            conversation_id: "c1".into(),
            provider_label: TEST_PROVIDER_LABEL.into(),
            default_model_label: "claude-code".into(),
            turn: Mutex::new(Some(TurnState {
                turn_id: "t1".into(),
                cancel: CancellationToken::new(),
                row: OpenRow::new(first.clone()),
                parent: first,
                interjected: Vec::new(),
                error_notice: None,
                trigger: TurnTrigger::User,
                unprompted: None,
            })),
            model: Mutex::new(None),
            config: Mutex::new(Vec::new()),
            replay: Mutex::new(Replay::No),
            announced: Mutex::new(HashMap::new()),
            denied_calls: Mutex::new(std::collections::HashSet::new()),
            unwritten_rows: std::sync::atomic::AtomicUsize::new(0),
            memory_lost: Mutex::new(false),
            tools_lost: Mutex::new(false),
            plan_reviews: Arc::new(crate::acp::plan_review::ReviewControl::default()),
            agent_title: Mutex::new(None),
            placeholder_title: String::new(),
            me: Weak::new(),
            bridge: None,
            peer: OnceLock::new(),
            woken_by: Mutex::new(None),
            opening: tokio::sync::Mutex::new(()),
        }
    }

    fn finished(id: &str, text: &str) -> serde_json::Value {
        serde_json::json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": id,
            "status": "completed",
            "content": [{ "type": "content", "content": { "type": "text", "text": text } }],
        })
    }

    /// The agent names the conversation only while nobody else has: a title
    /// the user chose is kept, the placeholder and the agent's own earlier
    /// title are replaced.
    #[tokio::test]
    async fn the_agents_title_never_replaces_the_users() {
        let dir = tempfile::tempdir().unwrap();
        let shared = live_turn(dir.path()).await;
        let sea = shared.services.db.clone();
        let title = async || {
            crate::db::sea::ops::conversation::get(&sea, "c1")
                .await
                .unwrap()
                .unwrap()
                .title
        };
        let rename = async |to: &str| {
            sea.write(async |tx| crate::db::sea::ops::conversation::update_title(tx, "c1", to, 5).await)
                .await
                .unwrap();
        };

        // `live_turn` names the conversation "t", which is nobody's placeholder.
        shared.adopt_title("agent one".into()).await;
        assert_eq!(title().await.as_deref(), Some("t"), "a title somebody chose is kept");

        rename("").await;
        shared.adopt_title("agent two".into()).await;
        assert_eq!(
            title().await.as_deref(),
            Some("agent two"),
            "the placeholder is replaced"
        );
        shared.adopt_title("agent three".into()).await;
        assert_eq!(
            title().await.as_deref(),
            Some("agent three"),
            "and so is the agent's own"
        );

        rename("mine").await;
        shared.adopt_title("agent four".into()).await;
        assert_eq!(title().await.as_deref(), Some("mine"), "a rename by the user stands");
    }

    /// The adapter's `memory_recall`: one `tool_call`, already `completed`,
    /// never updated. Read as a bare call it was a round that could not settle,
    /// so the prose after it — the whole rest of the turn — joined the row that
    /// recalled the memory, and the turn reloaded as `interrupted`.
    #[tokio::test]
    async fn a_call_announced_finished_closes_its_round() {
        let dir = tempfile::tempdir().unwrap();
        let shared = live_turn(dir.path()).await;

        let mut recalled = call("M", "memory_recall", serde_json::json!({}));
        recalled["status"] = "completed".into();
        recalled["content"] = serde_json::json!([{ "type": "content", "content": { "type": "text", "text": "m" } }]);
        shared.absorb(update(recalled)).await;
        shared
            .absorb(update(serde_json::json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "done" },
            })))
            .await;

        let (calls, text) = shared
            .with_turn(|t| (t.row.tool_calls.len(), t.row.text.clone()))
            .unwrap();
        assert_eq!(
            (calls, text.as_str()),
            (0, "done"),
            "the prose opened a round of its own"
        );
        let answered = {
            crate::db::sea::ops::message::list(&shared.services.db, "c1")
                .await
                .unwrap()
                .into_iter()
                .any(|m| m.role == "tool" && m.tool_call_id.as_deref() == Some("M"))
        };
        assert!(answered, "the recalled memory has its result row");
    }

    /// A result that answers nothing outstanding on the open round — a repeat
    /// `completed`, or a call this turn never saw — does not stand in for a
    /// sibling that is still running. Counted, it closed the round under `B`,
    /// and `B`'s real result then landed on a row that never made the call.
    #[tokio::test]
    async fn only_a_result_for_an_outstanding_call_counts_towards_the_round() {
        let dir = tempfile::tempdir().unwrap();
        let shared = live_turn(dir.path()).await;

        shared.absorb(update(call("A", "Bash", serde_json::json!({})))).await;
        shared.absorb(update(call("B", "Read", serde_json::json!({})))).await;
        shared.absorb(update(finished("A", "a"))).await;
        shared.absorb(update(finished("A", "a again"))).await;
        shared.absorb(update(finished("Z", "from nowhere"))).await;

        let (results, settled) = shared
            .with_turn(|t| {
                (
                    t.row.results.iter().map(|(id, ..)| id.clone()).collect::<Vec<_>>(),
                    t.row.settled,
                )
            })
            .unwrap();
        assert_eq!(results, vec!["A".to_string()]);
        assert!(!settled, "B is still running");

        shared.absorb(update(finished("B", "b"))).await;
        assert!(shared.with_turn(|t| t.row.settled).unwrap());
    }

    /// What adapter 0.84 sends an AIR client: the name once, on the
    /// announcement, and updates that leave out whatever did not change —
    /// `_meta.claudeCode.toolName`, `title` and `kind` included. Each such
    /// update used to rename the card "tool".
    #[tokio::test]
    async fn an_update_that_leaves_out_the_name_keeps_it() {
        let dir = tempfile::tempdir().unwrap();
        let shared = live_turn(dir.path()).await;

        shared.absorb(update(call("A", "Bash", serde_json::json!({})))).await;
        shared
            .absorb(update(serde_json::json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "A",
                "rawInput": { "command": "ls" },
            })))
            .await;

        let named = shared.with_turn(|t| t.row.tool_calls[0].clone()).unwrap();
        assert_eq!(named.name, "Bash");
        assert_eq!(named.arguments, r#"{"command":"ls"}"#);
    }

    /// A permission request's call, as an AIR client is sent it: id, title and
    /// input, no name. It is named from the announcement — otherwise the
    /// approval is labelled with the command line and a top-level ExitPlanMode
    /// is not recognised as a plan.
    #[tokio::test]
    async fn a_permission_request_is_named_from_the_announcement() {
        let dir = tempfile::tempdir().unwrap();
        let shared = live_turn(dir.path()).await;
        shared
            .absorb(update(call(
                "P",
                "ExitPlanMode",
                serde_json::json!({ "plan": "# Plan" }),
            )))
            .await;

        let mut asked: protocol::ToolCall = serde_json::from_value(serde_json::json!({
            "toolCallId": "P",
            "title": "Ready to code?",
            "rawInput": { "plan": "# Plan" },
        }))
        .unwrap();
        shared.name_from_announcement(&mut asked);
        assert_eq!(mapping::tool_name_of(&asked), "ExitPlanMode");

        // A request that does say is believed over the announcement.
        let mut said: protocol::ToolCall = serde_json::from_value(serde_json::json!({
            "toolCallId": "P",
            "name": "Bash",
        }))
        .unwrap();
        shared.name_from_announcement(&mut said);
        assert_eq!(mapping::tool_name_of(&said), "Bash");
    }

    /// **The gate for "a card on the wrong row".** A permission request is
    /// drawn on the row `turn_context` names, and the front end looks for the
    /// call's card on that row only. So whatever arrives while a call waits —
    /// a stray `completed` for some other call, prose, a thought — must leave
    /// the call on the row the question will name. Rotated away, the question
    /// lands on a row with no card for it and the real card keeps a button
    /// that answers nothing: a card that "flashes and does nothing" when
    /// pressed, with the agent waiting until the turn is stopped.
    #[tokio::test]
    async fn a_call_waiting_for_permission_is_on_the_row_the_question_names() {
        let dir = tempfile::tempdir().unwrap();
        let shared = live_turn(dir.path()).await;

        shared.absorb(update(call("A", "Bash", serde_json::json!({})))).await;
        // Everything the adapter may send while A is still waiting on a person.
        shared
            .absorb(update(finished("Z", "a result for a call this turn never saw")))
            .await;
        shared
            .absorb(update(serde_json::json!({
                "sessionUpdate": "agent_thought_chunk",
                "content": { "type": "text", "text": "waiting" },
            })))
            .await;

        let asked_on = shared.turn_context().expect("a turn").assistant_message_id;
        let holds_a = shared
            .with_turn(|t| t.row.message_id == asked_on && t.row.tool_calls.iter().any(|c| c.id == "A"))
            .unwrap();
        assert!(holds_a, "the question for A would name a row A is not on");
    }

    /// Every source of the option set is the whole set, so a knob the agent
    /// stops offering disappears. Merged, `effort` outlived the switch to a
    /// model without it and the adapter refused every attempt to set it.
    #[tokio::test]
    async fn an_option_the_agent_withdraws_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let shared = live_turn(dir.path()).await;

        shared.adopt_config(vec![
            select("model", "opus", &["opus", "haiku"]),
            select("effort", "high", &["low", "high"]),
        ]);
        shared.adopt_config(vec![select("model", "haiku", &["opus", "haiku"])]);

        let held = shared.config_options();
        assert_eq!(held.iter().map(|o| o.id.as_str()).collect::<Vec<_>>(), vec!["model"]);
        assert_eq!(held[0].current_str(), Some("haiku"));
    }

    /// Reproduces an `agy acp` turn whose first tool call is a background
    /// daemon (`IsDaemon: true`, never returns a terminal update) while later
    /// rounds run tools and emit a final answer — all with no `messageId`.
    /// Each later round and the conclusion must open their own rows rather than
    /// flattening onto the daemon's row and reloading as `interrupted`.
    #[tokio::test]
    async fn a_background_daemon_call_without_message_id_does_not_flatten_later_rounds() {
        let dir = tempfile::tempdir().unwrap();
        let shared = live_turn(dir.path()).await;

        // Round 1: daemon stays in_progress; sibling A finishes.
        shared
            .absorb(update(call(
                "bg",
                "run_command",
                serde_json::json!({ "IsDaemon": true }),
            )))
            .await;
        shared
            .absorb(update(call(
                "A",
                "run_command",
                serde_json::json!({ "CommandLine": "docker ps" }),
            )))
            .await;
        shared.absorb(update(finished("A", "containers"))).await;

        // Round 2: new tool call B arrives after A returned (no messageId).
        shared
            .absorb(update(call("B", "read_file", serde_json::json!({ "Path": "a.py" }))))
            .await;
        shared.absorb(update(finished("B", "contents"))).await;

        // Round 3: final prose conclusion.
        shared
            .absorb(update(serde_json::json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "all verified" },
            })))
            .await;

        // Flush the final open row as `finish()` does.
        let (turn_id, parent, last_row) = shared
            .with_turn(|t| {
                (
                    t.turn_id.clone(),
                    t.parent.clone(),
                    std::mem::replace(&mut t.row, OpenRow::new("done".into())),
                )
            })
            .unwrap();
        shared.write_row(&turn_id, &parent, &last_row).await;

        let history = crate::db::sea::ops::message::list(&shared.services.db, "c1")
            .await
            .unwrap();
        let conv = crate::db::sea::ops::conversation::get(&shared.services.db, "c1")
            .await
            .unwrap()
            .unwrap();
        let path = crate::db::sea::ops::message::active_context(&history, conv.head_message_id.as_deref()).path;
        let assistants: Vec<_> = path.iter().filter(|m| m.role == "assistant").collect();
        assert_eq!(assistants.len(), 3, "daemon round, second tool round, and final answer");
        let calls_of = |m: &crate::db::entity::message::Model| -> Vec<String> {
            crate::agent::tool_calls::parse_openai_tool_calls(m.tool_calls.as_deref())
                .unwrap()
                .into_iter()
                .map(|c| c.id)
                .collect()
        };
        assert_eq!(calls_of(assistants[0]), vec!["bg".to_string(), "A".to_string()]);
        assert_eq!(calls_of(assistants[1]), vec!["B".to_string()]);
        assert!(calls_of(assistants[2]).is_empty());
        assert_eq!(assistants[2].content, "all verified");
        assert_eq!(path.last().unwrap().id, assistants[2].id, "conclusion is the final row");
    }

    /// Even with zero tool results (single background daemon call), prose that
    /// follows the call opens a new row so the conclusion sits after the tool.
    #[tokio::test]
    async fn prose_after_a_single_unfinished_background_call_opens_a_new_row() {
        let dir = tempfile::tempdir().unwrap();
        let shared = live_turn(dir.path()).await;

        shared
            .absorb(update(call(
                "bg",
                "run_command",
                serde_json::json!({ "IsDaemon": true }),
            )))
            .await;
        shared
            .absorb(update(serde_json::json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "daemon started" },
            })))
            .await;

        let (calls, text) = shared
            .with_turn(|t| (t.row.tool_calls.len(), t.row.text.clone()))
            .unwrap();
        assert_eq!((calls, text.as_str()), (0, "daemon started"));
    }

    /// Reproduces a backgrounded tool call whose terminal result arrives rounds
    /// later: it splices directly under its owning assistant row in SQLite and
    /// emits `ToolResult` naming that owning row.
    #[tokio::test]
    async fn a_late_background_result_splices_back_under_its_owning_row() {
        #[derive(Default)]
        struct Sink(Mutex<Vec<serde_json::Value>>);
        impl crate::events::EventSink for Sink {
            fn emit(&self, _channel: &str, payload: &serde_json::Value) -> Result<(), String> {
                self.0.lock().unwrap().push(payload.clone());
                Ok(())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let shared = live_turn(dir.path()).await;
        let sink = Arc::new(Sink::default());
        shared.services.events.register(sink.clone(), false);
        let row1 = shared.with_turn(|t| t.row.message_id.clone()).unwrap();

        shared
            .absorb(update(call("bg", "run_command", serde_json::json!({}))))
            .await;
        shared
            .absorb(update(call("A", "run_command", serde_json::json!({}))))
            .await;
        shared.absorb(update(finished("A", "a-out"))).await;

        // Round 2 opens while `bg` is still running.
        shared
            .absorb(update(call("B", "read_file", serde_json::json!({}))))
            .await;
        shared.absorb(update(finished("B", "b-out"))).await;

        // Now `bg` finally finishes (and a duplicate arrives right after).
        shared.absorb(update(finished("bg", "bg-out"))).await;
        shared.absorb(update(finished("bg", "bg-dup"))).await;

        // Round 3 conclusion.
        shared
            .absorb(update(serde_json::json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "finished" },
            })))
            .await;

        let (turn_id, parent, last_row) = shared
            .with_turn(|t| {
                (
                    t.turn_id.clone(),
                    t.parent.clone(),
                    std::mem::replace(&mut t.row, OpenRow::new("done".into())),
                )
            })
            .unwrap();
        shared.write_row(&turn_id, &parent, &last_row).await;

        let history = crate::db::sea::ops::message::list(&shared.services.db, "c1")
            .await
            .unwrap();
        let conv = crate::db::sea::ops::conversation::get(&shared.services.db, "c1")
            .await
            .unwrap()
            .unwrap();
        let path = crate::db::sea::ops::message::active_context(&history, conv.head_message_id.as_deref()).path;
        let summary: Vec<(&str, Option<&str>)> = path
            .iter()
            .skip_while(|m| m.id != row1)
            .map(|m| (m.role.as_str(), m.tool_call_id.as_deref()))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("assistant", None),
                ("tool", Some("A")),
                ("tool", Some("bg")),
                ("assistant", None),
                ("tool", Some("B")),
                ("assistant", None),
            ],
            "late result for `bg` sits immediately after row 1's tools and before row 2"
        );

        let bg_events: Vec<_> = sink
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e["type"] == "tool_result" && e["call_id"] == "bg")
            .cloned()
            .collect();
        assert_eq!(bg_events.len(), 1, "duplicate completion must not emit twice");
        assert_eq!(bg_events[0]["message_id"], row1.as_str());
    }

    /// When an adapter stamps ACP `messageId` (e.g. `claude-agent-acp`), a
    /// change in `messageId` rotates immediately even if a background `Agent`
    /// call has not returned yet and only thinking arrived next.
    #[tokio::test]
    async fn a_message_id_change_rotates_even_with_an_unfinished_background_call() {
        let dir = tempfile::tempdir().unwrap();
        let shared = live_turn(dir.path()).await;

        shared
            .absorb(update(serde_json::json!({
                "sessionUpdate": "agent_thought_chunk",
                "messageId": "m1",
                "content": { "type": "text", "text": "spawn subagent" },
            })))
            .await;
        shared
            .absorb(update(call("agent_bg", "Agent", serde_json::json!({}))))
            .await;
        shared
            .absorb(update(serde_json::json!({
                "sessionUpdate": "agent_thought_chunk",
                "messageId": "m2",
                "content": { "type": "text", "text": "meanwhile inspect file" },
            })))
            .await;
        shared
            .absorb(update(call("read_1", "Read", serde_json::json!({}))))
            .await;
        shared.absorb(update(finished("read_1", "ok"))).await;
        shared
            .absorb(update(serde_json::json!({
                "sessionUpdate": "agent_message_chunk",
                "messageId": "m3",
                "content": { "type": "text", "text": "summary" },
            })))
            .await;

        let (turn_id, parent, last_row) = shared
            .with_turn(|t| {
                (
                    t.turn_id.clone(),
                    t.parent.clone(),
                    std::mem::replace(&mut t.row, OpenRow::new("done".into())),
                )
            })
            .unwrap();
        shared.write_row(&turn_id, &parent, &last_row).await;

        let history = crate::db::sea::ops::message::list(&shared.services.db, "c1")
            .await
            .unwrap();
        let assistants: Vec<_> = history.iter().filter(|m| m.role == "assistant").collect();
        assert_eq!(assistants.len(), 3);
        assert_eq!(assistants[2].content, "summary");
    }

    /// Even after a round rotates away from a background call, a permission
    /// request for that call still resolves the owning assistant row.
    #[tokio::test]
    async fn a_permission_request_for_a_rotated_call_names_its_owning_row() {
        let dir = tempfile::tempdir().unwrap();
        let shared = live_turn(dir.path()).await;

        let row1 = shared.with_turn(|t| t.row.message_id.clone()).unwrap();
        shared
            .absorb(update(call("bg", "run_command", serde_json::json!({}))))
            .await;
        shared
            .absorb(update(serde_json::json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "continuing" },
            })))
            .await;
        let row2 = shared.with_turn(|t| t.row.message_id.clone()).unwrap();
        assert_ne!(row1, row2);

        let ctx = shared
            .turn_context_for_call(Some("bg"))
            .expect("turn context for rotated call");
        assert_eq!(ctx.assistant_message_id, row1);
    }
}

/// Turns the agent starts by itself. The frames are the ones
/// `tests/acp_autonomous_probe.rs` recorded from adapter 0.84.0, trimmed to
/// what each case is about.
#[cfg(test)]
mod unprompted {
    use super::*;
    use serde_json::json;

    #[derive(Default)]
    struct Recorder(Mutex<Vec<serde_json::Value>>);

    impl crate::events::EventSink for Recorder {
        fn emit(&self, _channel: &str, payload: &serde_json::Value) -> Result<(), String> {
            self.0.lock().unwrap().push(payload.clone());
            Ok(())
        }
    }

    /// A hosted conversation between turns: one finished turn on record, its
    /// row at the head, and nothing running. Built from `live_turn` with its
    /// turn ended, so the setup is the one the other session tests use.
    async fn between_turns(dir: &std::path::Path) -> (Arc<Shared>, Arc<Recorder>, String) {
        let shared = super::tests::live_turn(dir).await;
        let head = shared
            .turn
            .lock()
            .unwrap()
            .take()
            .expect("live_turn opens a turn")
            .row
            .message_id;
        crate::agent::turn_record::finish(&shared.services.db, "t1", TurnStatus::Done, None).await;
        let recorder = Arc::new(Recorder::default());
        shared.services.events.register(recorder.clone(), false);
        (Arc::new(shared), recorder, head)
    }

    async fn sdk(shared: &Shared, message: serde_json::Value) {
        shared
            .notification(
                "_claude/sdkMessage".into(),
                json!({ "sessionId": "s1", "message": message }),
            )
            .await;
    }

    async fn state(shared: &Shared, state: &str) {
        sdk(
            shared,
            json!({ "type": "system", "subtype": "session_state_changed", "state": state, "uuid": "u", "session_id": "s1" }),
        )
        .await;
    }

    async fn update(shared: &Shared, update: serde_json::Value) {
        shared
            .notification("session/update".into(), json!({ "sessionId": "s1", "update": update }))
            .await;
    }

    fn text(chunk: &str) -> serde_json::Value {
        json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": chunk } })
    }

    fn bash(id: &str) -> serde_json::Value {
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": id,
            "title": "echo followup",
            "kind": "execute",
            "status": "pending",
            "rawInput": { "command": "echo followup" },
            "_meta": { "claudeCode": { "toolName": "Bash" } },
        })
    }

    fn completed(id: &str, output: &str) -> serde_json::Value {
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": id,
            "status": "completed",
            "content": [{ "type": "content", "content": { "type": "text", "text": output } }],
        })
    }

    fn task_notification(task_id: &str) -> serde_json::Value {
        json!({
            "type": "system",
            "subtype": "task_notification",
            "task_id": task_id,
            "tool_use_id": "toolu_013G3XDsbHQWwBaf2CFJkoBd",
            "status": "completed",
            "output_file": "C:\\tmp\\bg.output",
            "summary": "Background command \"ping\" completed (exit code 0)",
            "uuid": "u",
            "session_id": "s1",
        })
    }

    async fn turns(shared: &Shared) -> Vec<crate::db::entity::turn::Model> {
        crate::db::sea::ops::turn::list_for_conversation(&shared.services.db, "c1")
            .await
            .unwrap()
            .into_iter()
            .filter(|t| t.id != "t1")
            .collect()
    }

    async fn rows(shared: &Shared, turn_id: &str) -> Vec<crate::db::entity::message::Model> {
        crate::db::sea::ops::message::list(&shared.services.db, "c1")
            .await
            .unwrap()
            .into_iter()
            .filter(|m| m.turn_id.as_deref() == Some(turn_id))
            .collect()
    }

    fn lease_is_free(shared: &Shared) -> bool {
        Arc::clone(&shared.services.turns)
            .try_acquire_turn_with("c1", TurnOrigin::Desktop, "probe".into(), CancellationToken::new())
            .is_ok()
    }

    /// **The case the whole of this exists for**, in the order 0.84.0 sends it:
    /// the completion, `running`, prose, a call and its result, more prose,
    /// `idle`. All of it used to fall on the floor for want of a turn.
    #[tokio::test]
    async fn a_background_task_finishing_after_its_turn_gets_a_turn_of_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let (shared, recorder, head) = between_turns(dir.path()).await;

        sdk(&shared, task_notification("bg273fiw8")).await;
        state(&shared, "running").await;
        assert!(
            shared.with_turn(|_| ()).is_none(),
            "`running` opens nothing: a stopped session still reports it, with no output behind"
        );
        update(&shared, text("后台 ping 已完成。")).await;
        update(&shared, bash("toolu_B")).await;
        update(&shared, completed("toolu_B", "followup")).await;
        update(&shared, text("done")).await;
        assert!(!lease_is_free(&shared), "the turn holds the conversation while it runs");
        state(&shared, "idle").await;

        assert!(shared.with_turn(|_| ()).is_none(), "idle ends it");
        assert!(lease_is_free(&shared), "and gives the conversation back");

        let turns = turns(&shared).await;
        assert_eq!(turns.len(), 1, "one turn for the whole cycle");
        let turn = &turns[0];
        assert_eq!(turn.trigger.as_str(), "task_completion");
        assert_eq!(
            turn.trigger_ref.as_deref(),
            Some("bg273fiw8"),
            "and it names what woke it"
        );
        assert_eq!(turn.status.as_str(), "done");
        assert_eq!(
            turn.origin.as_str(),
            "acp",
            "still the ACP agent's turn, for billing and blame"
        );

        let rows = rows(&shared, &turn.id).await;
        let assistants: Vec<_> = rows.iter().filter(|m| m.role == "assistant").collect();
        assert_eq!(assistants.len(), 2, "round by round, as a prompted turn is written");
        assert_eq!(
            assistants[0].parent_id.as_deref(),
            Some(head.as_str()),
            "hung off the head"
        );
        assert!(assistants[0].content.contains("后台 ping 已完成"));
        assert!(assistants[1].content.contains("done"));
        assert!(rows.iter().any(|m| m.role == "tool" && m.content.contains("followup")));

        let events = recorder.0.lock().unwrap();
        let starts: Vec<_> = events
            .iter()
            .filter(|e| e["type"] == "message_start" && e["turn_id"] == turn.id.as_str())
            .collect();
        assert_eq!(starts.len(), 2);
        assert!(
            starts.iter().all(|e| e["trigger"] == "task_completion"),
            "every round says what set the turn going, not only the first: {starts:?}"
        );
        assert!(
            events
                .iter()
                .any(|e| e["type"] == "stop" && e["turn_id"] == turn.id.as_str()),
            "and the window is told it ended"
        );
    }

    /// The one that was cutting work off: a permission asked with nothing
    /// running used to be answered `cancelled` on the spot, which the adapter
    /// reads as aborting the call. Now it opens a turn and draws a card.
    #[tokio::test]
    async fn a_permission_asked_with_nothing_running_is_asked_on_a_turn_of_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let (shared, _recorder, _head) = between_turns(dir.path()).await;

        let asking = {
            let shared = Arc::clone(&shared);
            tokio::spawn(async move {
                shared
                    .request(
                        "session/request_permission".into(),
                        json!({
                            "sessionId": "s1",
                            "toolCall": { "toolCallId": "toolu_P", "title": "git add -A", "rawInput": { "command": "git add -A" } },
                            "options": [
                                { "optionId": "allow", "name": "Allow", "kind": "allow_once" },
                                { "optionId": "reject", "name": "Reject", "kind": "reject_once" },
                            ],
                        }),
                    )
                    .await
            })
        };

        let mut waited = 0;
        while shared.services.approvals.lock().is_empty() {
            assert!(!asking.is_finished(), "answered without anybody being asked");
            waited += 1;
            assert!(waited < 300, "no card was drawn");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let turn_id = shared
            .with_turn(|t| t.turn_id.clone())
            .expect("a turn was opened for the question");
        assert!(
            shared
                .services
                .approvals
                .lock()
                .values()
                .all(|pending| pending.turn_id == turn_id),
            "the card belongs to that turn"
        );
        assert_eq!(
            turns(&shared).await[0].trigger.as_str(),
            "agent_autonomous",
            "nothing said what woke it"
        );

        shared.close_unprompted(Ending::Stopped, None).await;
        asking.await.unwrap().unwrap();
        assert_eq!(turns(&shared).await[0].status.as_str(), "cancelled");
    }

    /// A prompted turn's own `idle` comes after its reply, while `finish` is
    /// still taking it down. Ending it here too would race `finish` for the
    /// same state.
    #[tokio::test]
    async fn an_idle_ends_only_a_turn_nobody_prompted() {
        let dir = tempfile::tempdir().unwrap();
        let (shared, _recorder, head) = between_turns(dir.path()).await;
        if let Ok(mut slot) = shared.turn.lock() {
            *slot = Some(TurnState {
                turn_id: "t0".into(),
                cancel: CancellationToken::new(),
                row: OpenRow::new(head.clone()),
                parent: head,
                interjected: Vec::new(),
                error_notice: None,
                trigger: TurnTrigger::User,
                unprompted: None,
            });
        }
        state(&shared, "idle").await;
        assert!(
            shared.with_turn(|_| ()).is_some(),
            "the prompted turn is `finish`'s to end"
        );
    }

    /// Something else holds the conversation — a `!` command, a prompt being
    /// sent. The output has nowhere to go, and taking the lease from under
    /// its holder would be worse than losing it.
    #[tokio::test]
    async fn a_busy_conversation_is_not_taken_from_its_holder() {
        let dir = tempfile::tempdir().unwrap();
        let (shared, _recorder, _head) = between_turns(dir.path()).await;
        let held = Arc::clone(&shared.services.turns)
            .try_acquire_turn_with("c1", TurnOrigin::Desktop, "other".into(), CancellationToken::new())
            .unwrap();
        update(&shared, text("hello")).await;
        assert!(shared.with_turn(|_| ()).is_none());
        assert!(turns(&shared).await.is_empty(), "no record of a turn that never ran");
        drop(held);
    }

    /// A completion whose cycle said nothing opened no turn — and must not
    /// lend its name to whatever the agent does next.
    #[tokio::test]
    async fn a_cycle_that_said_nothing_does_not_name_the_next_turn() {
        let dir = tempfile::tempdir().unwrap();
        let (shared, _recorder, _head) = between_turns(dir.path()).await;
        sdk(&shared, task_notification("bg-silent")).await;
        state(&shared, "running").await;
        state(&shared, "idle").await;
        assert!(turns(&shared).await.is_empty(), "a cycle with no output is no turn");

        update(&shared, text("something else")).await;
        state(&shared, "idle").await;
        let turns = turns(&shared).await;
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].trigger.as_str(), "agent_autonomous");
        assert_eq!(turns[0].trigger_ref, None);
    }

    /// A load recites history as ordinary updates; none of it is the agent
    /// doing anything now, and none of it may open a turn.
    #[tokio::test]
    async fn a_recital_opens_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (shared, _recorder, _head) = between_turns(dir.path()).await;
        shared.set_replay(Replay::Discard);
        update(&shared, text("said long ago")).await;
        assert!(shared.with_turn(|_| ()).is_none());
        assert!(turns(&shared).await.is_empty());
    }

    /// `agy acp` reports a user-rejected command as `status: "failed"` without
    /// Claude Code's `_meta.claudeCode.nonExecutionKind`. Recording the denial
    /// when `session/request_permission` settles preserves `ToolOutcome::Denied`
    /// across all ACP agents.
    #[tokio::test]
    async fn user_denied_permission_turns_plain_failed_result_into_denied() {
        let dir = tempfile::tempdir().unwrap();
        let (shared, recorder, _head) = between_turns(dir.path()).await;
        let shared = Arc::new(shared);

        update(
            &shared,
            serde_json::json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "call_agy_1",
                "name": "run_command",
                "status": "in_progress",
                "kind": "execute",
                "title": "echo hi",
                "rawInput": { "CommandLine": "echo hi" }
            }),
        )
        .await;

        let shared_for_req = Arc::clone(&shared);
        let req = tokio::spawn(async move {
            shared_for_req
                .request(
                    "session/request_permission".into(),
                    serde_json::json!({
                        "sessionId": "s1",
                        "toolCall": {
                            "toolCallId": "call_agy_1",
                            "name": "run_command",
                            "status": "pending",
                            "kind": "execute",
                            "title": "echo hi",
                            "rawInput": { "CommandLine": "echo hi" }
                        },
                        "options": [
                            { "optionId": "allow", "name": "Allow", "kind": "allow_once" },
                            { "optionId": "deny", "name": "Deny", "kind": "reject_once" }
                        ],
                        "_meta": {
                            "antigravity": {
                                "autoReview": {
                                    "decision": "escalated",
                                    "mode": "accept-edits",
                                    "trigger": { "type": "default_fallback" }
                                }
                            }
                        }
                    }),
                )
                .await
        });

        let approval_id = loop {
            let found = recorder
                .0
                .lock()
                .unwrap()
                .iter()
                .find(|p| p["type"] == "tool_approval_req")
                .and_then(|p| p["approval_id"].as_str().map(str::to_owned));
            if let Some(id) = found {
                break id;
            }
            tokio::task::yield_now().await;
        };
        shared
            .services
            .approvals
            .claim(&approval_id)
            .unwrap()
            .sender
            .send(crate::agent::engine::ApprovalDecision::Denied(None))
            .unwrap();
        let reply = req.await.unwrap().unwrap();
        assert_eq!(reply, protocol::permission_selected("deny"));

        update(
            &shared,
            serde_json::json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "call_agy_1",
                "name": "run_command",
                "status": "failed",
                "kind": "execute",
                "title": "echo hi",
                "rawOutput": "permission check failed: user denied permission"
            }),
        )
        .await;

        let events = recorder.0.lock().unwrap();
        let result_event = events
            .iter()
            .find(|p| p["type"] == "tool_result" && p["call_id"] == "call_agy_1")
            .expect("tool_result emitted");
        assert_eq!(result_event["outcome"], "denied");
    }
}
