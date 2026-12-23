//! Live bidirectional session & turn state machine for a remote hosted agent.
//!
//! Mirrors `acp/session.rs`'s key invariants:
//! - The event reader loop **never awaits** tool execution or human approvals
//!   inline: every pause (`TurnPaused`) spawns a worker task so heartbeats,
//!   cancel signals, and interleaved frames keep flowing.
//! - Each remote round maps to its own Meridian `assistant` row +
//!   `remote_message_links` entry, so later incremental reconciliation stays
//!   zero-duplicate.
//! - Every turn holds a `services.turns` lease (`TurnOrigin::RemoteAgent`),
//!   records external billing in `audit_messages`, and tears down cleanly on
//!   stop or disconnect.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::agent::engine::{self, ApprovalDecision};
use crate::db::entity::message;
use crate::db::models::message::{MessageUsage, StreamTiming};
use crate::db::models::turn::TurnPhase;
use crate::db::sea::ops::{
    conversation as conversation_ops, message as message_ops, remote_agent_session as session_ops, turn as turn_ops,
};
use crate::db::types::SqlBool;
use crate::events::{ChatStopReason, ChatStreamEvent, ToolOutcome};
use crate::services::Services;
use crate::turn::{TurnLease, TurnOrigin, TurnTrigger};
use crate::util::now_ms;

use super::adapter::{
    ExposedToolSpec, RemoteAgentAdapter, RemoteAgentConnection, RemoteAgentEvent, RemoteCloseReason, RemoteMessageRole,
    RemoteToolCall, RemoteToolConfirmationDecision, RemoteToolConfirmationState, RemoteTurnFinishReason,
};
use super::reconcile::serialize_tool_calls_json;
use super::workspace_tools::{WorkspaceToolExecution, ask_approval_card, execute_workspace_tool};

/// Live connection state visible to the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteSessionHealth {
    Connected,
    BusyElsewhere,
    Unauthorized,
    Disconnected(String),
}

struct ActiveTurn {
    turn_id: String,
    cancel: CancellationToken,
    lease: TurnLease,
    /// Pending user message row waiting for `MessageAppended` to supply its
    /// authoritative remote message ID.
    pending_user_request: Option<(String, String)>,
    /// Current streaming assistant round: `(remote_message_id, local_message_id, text, reasoning)`.
    open_round: Option<OpenRound>,
    /// Tool call IDs already announced via `ToolCall` event so late chunks
    /// emit `ToolCallRevised` rather than duplicating cards.
    announced_calls: HashSet<String>,
    /// Maps each announced `tool_call_id` to the local `assistant` message ID
    /// that owns its card, so `ChatStreamEvent::ToolResult` always targets the
    /// assistant bubble rather than the newly inserted `role = "tool"` row.
    tool_call_owners: HashMap<String, String>,
    /// Most recent local `assistant` message ID created in this turn (fallback
    /// if a server tool result arrives for an unannounced call ID).
    last_assistant_message_id: Option<String>,
    /// Latest completed assistant round awaiting pause dispatch.
    last_completed_round: Option<CompletedRound>,
    /// Last persisted message ID on the active path (parent cursor).
    parent_id: Option<String>,
    /// Total tokens reported across rounds in this turn.
    input_tokens: Option<i32>,
    output_tokens: Option<i32>,
    /// Most recent server error frame received during this turn (Foxline sends
    /// `error` followed by `completion_done(finish_reason="error")` without a
    /// message field, so we carry the error text across to `finish_turn`).
    last_error: Option<String>,
    /// Completed when the turn finishes (race-free oneshot for callers / tests).
    done_tx: oneshot::Sender<Result<(), String>>,
}

struct OpenRound {
    remote_message_id: String,
    local_message_id: String,
    text: String,
    reasoning: String,
    tool_calls: HashMap<String, (String, String)>,
}

struct CompletedRound {
    local_message_id: String,
    tool_calls: Vec<RemoteToolCall>,
}

struct SessionState {
    health: RemoteSessionHealth,
    active_turn: Option<ActiveTurn>,
    alive: bool,
}

/// Live session bound to one Meridian `conversation_id`.
pub struct RemoteAgentSession {
    conversation_id: String,
    adapter_kind: String,
    remote_session_id: String,
    model_label: String,
    cwd: String,
    max_tool_result_bytes: usize,
    exposed_tools: Vec<ExposedToolSpec>,
    connection: Arc<dyn RemoteAgentConnection>,
    services: Services,
    state: Arc<Mutex<SessionState>>,
}

impl RemoteAgentSession {
    #[allow(clippy::too_many_arguments)]
    pub fn spawn(
        services: Services,
        adapter: &dyn RemoteAgentAdapter,
        conversation_id: String,
        remote_session_id: String,
        remote_agent_name: String,
        cwd: String,
        exposed_tools: Vec<ExposedToolSpec>,
        connection: Box<dyn RemoteAgentConnection>,
        rx: mpsc::Receiver<RemoteAgentEvent>,
    ) -> Arc<Self> {
        let adapter_kind = adapter.descriptor().id;
        let model_label = format!("{adapter_kind}:{remote_agent_name}");
        let session = Arc::new(Self {
            conversation_id,
            adapter_kind,
            remote_session_id,
            model_label,
            cwd,
            max_tool_result_bytes: adapter.max_tool_result_bytes(),
            exposed_tools,
            connection: Arc::from(connection),
            services,
            state: Arc::new(Mutex::new(SessionState {
                health: RemoteSessionHealth::Connected,
                active_turn: None,
                alive: true,
            })),
        });

        let pump_session = session.clone();
        tokio::spawn(async move {
            pump_session.event_loop(rx).await;
        });

        session
    }

    pub fn conversation_id(&self) -> &str {
        &self.conversation_id
    }

    pub fn adapter_kind(&self) -> &str {
        &self.adapter_kind
    }

    pub fn remote_session_id(&self) -> &str {
        &self.remote_session_id
    }

    pub fn health(&self) -> RemoteSessionHealth {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).health.clone()
    }

    pub fn is_alive(&self) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).alive
    }

    /// Start a new turn: append local user row, send `append_message` +
    /// `request_completion(exposed_tools)`, and return a completion receiver.
    pub async fn send_prompt(
        self: &Arc<Self>,
        content: &str,
        turn_id: Option<String>,
    ) -> Result<oneshot::Receiver<Result<(), String>>, String> {
        if !self.is_alive() {
            return Err("Remote agent connection is closed.".into());
        }

        let turn_id = turn_id
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let cancel = CancellationToken::new();
        let lease = self
            .services
            .turns
            .try_acquire_turn_with(
                &self.conversation_id,
                TurnOrigin::RemoteAgent,
                turn_id.clone(),
                cancel.clone(),
            )
            .map_err(|busy| busy.to_string())?;

        let now = now_ms();
        let user_msg_id = uuid::Uuid::new_v4().to_string();
        let user_row = message::Model {
            id: user_msg_id.clone(),
            conversation_id: self.conversation_id.clone(),
            role: "user".into(),
            content: content.to_owned(),
            provider_id: None,
            model_id: None,
            input_tokens: None,
            output_tokens: None,
            tool_calls: None,
            tool_call_id: None,
            sort_order: 0,
            created_at: now,
            reasoning_content: None,
            rating: None,
            schema_version: 2,
            is_compact_summary: SqlBool::FALSE,
            sender_id: None,
            parent_id: None,
            compact_anchor_id: None,
            source: None,
            turn_id: Some(turn_id.clone()),
            tool_outcome: None,
            cache_read_tokens: None,
            cache_write_tokens: None,
            cache_write_1h_tokens: None,
            provider_name: None,
            provider_state: None,
            auto_review: None,
            server_tool_calls: None,
            tool_diffs: None,
            response_model_id: None,
            ttft_ms: None,
            generation_ms: None,
        };

        let conv_id = self.conversation_id.clone();
        let tid = turn_id.clone();
        self.services
            .db
            .write(async |tx| {
                let head = conversation_ops::get(tx, &conv_id)
                    .await?
                    .and_then(|c| c.head_message_id);
                turn_ops::begin(tx, &tid, &conv_id, TurnOrigin::RemoteAgent, None, now).await?;
                message_ops::append(tx, user_row, head.as_deref()).await?;
                Ok::<_, sea_orm::DbErr>(())
            })
            .await
            .map_err(|e| e.to_string())?;

        // Do NOT emit `ChatStreamEvent::UserMessage` here: the composer already
        // appended an optimistic user bubble for this send, and `UserMessage`
        // is reserved for runner-injected steering/interjections (matching
        // native chat and `acp/session.rs`).

        let append_req_id = uuid::Uuid::new_v4().to_string();
        let complete_req_id = uuid::Uuid::new_v4().to_string();
        let (done_tx, done_rx) = oneshot::channel();

        {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !guard.alive {
                return Err("Remote agent connection closed while starting turn.".into());
            }
            guard.active_turn = Some(ActiveTurn {
                turn_id: turn_id.clone(),
                cancel,
                lease,
                pending_user_request: Some((append_req_id.clone(), user_msg_id.clone())),
                open_round: None,
                announced_calls: HashSet::new(),
                tool_call_owners: HashMap::new(),
                last_assistant_message_id: None,
                last_completed_round: None,
                parent_id: Some(user_msg_id),
                input_tokens: None,
                output_tokens: None,
                last_error: None,
                done_tx,
            });
        }

        if let Err(error) = self.connection.send_user_message(&append_req_id, content).await {
            self.finish_turn(ChatStopReason::Error, Some(error.clone())).await;
            return Err(error);
        }
        if let Err(error) = self
            .connection
            .request_completion(&complete_req_id, &self.exposed_tools)
            .await
        {
            self.finish_turn(ChatStopReason::Error, Some(error.clone())).await;
            return Err(error);
        }

        Ok(done_rx)
    }

    /// Stop an active turn: cancel local tools/approvals and ask remote to stop.
    pub async fn stop_turn(&self) {
        let cancel_opt = {
            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .active_turn
                .as_ref()
                .map(|t| (t.cancel.clone(), t.turn_id.clone()))
        };
        if let Some((cancel, _)) = cancel_opt {
            cancel.cancel();
            let req_id = uuid::Uuid::new_v4().to_string();
            let _ = self.connection.stop_completion(&req_id).await;
        }
    }

    /// Close the underlying live connection and release any active turn.
    pub async fn close(&self) {
        self.stop_turn().await;
        let _ = self.connection.close().await;
        {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.alive = false;
            guard.health = RemoteSessionHealth::Disconnected("closed".into());
        }
        self.finish_turn(ChatStopReason::Cancelled, None).await;
    }

    async fn event_loop(self: Arc<Self>, mut rx: mpsc::Receiver<RemoteAgentEvent>) {
        while let Some(event) = rx.recv().await {
            self.handle_event(event).await;
        }
        {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.alive = false;
            if matches!(guard.health, RemoteSessionHealth::Connected) {
                guard.health = RemoteSessionHealth::Disconnected("stream ended".into());
            }
        }
        self.finish_turn(
            ChatStopReason::Error,
            Some("Remote agent stream closed unexpectedly.".into()),
        )
        .await;
    }

    async fn handle_event(self: &Arc<Self>, event: RemoteAgentEvent) {
        match event {
            RemoteAgentEvent::MessageAppended { request_id, record } => {
                self.on_message_appended(request_id.as_deref(), record).await;
            }
            RemoteAgentEvent::ThinkingDelta {
                remote_message_id,
                delta,
            } => {
                if delta.is_empty() {
                    return;
                }
                let Some(local_id) = self.ensure_open_round(&remote_message_id).await else {
                    return;
                };
                {
                    let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(turn) = guard.active_turn.as_mut()
                        && let Some(round) = turn.open_round.as_mut()
                        && round.local_message_id == local_id
                    {
                        round.reasoning.push_str(&delta);
                    }
                }
                let _ = self.services.events.emit_chat(ChatStreamEvent::Reasoning {
                    content: delta,
                    message_id: local_id,
                    conversation_id: self.conversation_id.clone(),
                });
            }
            RemoteAgentEvent::TextDelta {
                remote_message_id,
                delta,
            } => {
                if delta.is_empty() {
                    return;
                }
                let Some(local_id) = self.ensure_open_round(&remote_message_id).await else {
                    return;
                };
                {
                    let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(turn) = guard.active_turn.as_mut()
                        && let Some(round) = turn.open_round.as_mut()
                        && round.local_message_id == local_id
                    {
                        round.text.push_str(&delta);
                    }
                }
                let _ = self.services.events.emit_chat(ChatStreamEvent::Text {
                    content: delta,
                    message_id: local_id,
                    conversation_id: self.conversation_id.clone(),
                });
            }
            RemoteAgentEvent::ToolCallDelta {
                remote_message_id,
                call_id,
                name,
                arguments_delta,
                client_tool_ref,
                ..
            } => {
                let Some(local_id) = self.ensure_open_round(&remote_message_id).await else {
                    return;
                };
                let (display_name, accumulated_args, first_announcement) = {
                    let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    let Some(turn) = guard.active_turn.as_mut() else {
                        return;
                    };
                    let Some(round) = turn.open_round.as_mut() else {
                        return;
                    };
                    let entry = round
                        .tool_calls
                        .entry(call_id.clone())
                        .or_insert_with(|| (String::new(), String::new()));
                    if let Some(ref tref) = client_tool_ref {
                        entry.0 = tref.original_tool_name.clone();
                    } else if let Some(n) = name
                        && entry.0.is_empty()
                    {
                        entry.0 = n;
                    }
                    if let Some(delta) = arguments_delta {
                        entry.1.push_str(&delta);
                    }
                    turn.tool_call_owners.insert(call_id.clone(), local_id.clone());
                    let first = turn.announced_calls.insert(call_id.clone());
                    (entry.0.clone(), entry.1.clone(), first)
                };
                if display_name.is_empty() {
                    return;
                }
                let ev = if first_announcement {
                    ChatStreamEvent::ToolCall {
                        call_id,
                        tool_name: display_name,
                        arguments: accumulated_args,
                        message_id: local_id,
                        conversation_id: self.conversation_id.clone(),
                    }
                } else {
                    ChatStreamEvent::ToolCallRevised {
                        call_id,
                        tool_name: display_name,
                        arguments: accumulated_args,
                        message_id: local_id,
                        conversation_id: self.conversation_id.clone(),
                    }
                };
                let _ = self.services.events.emit_chat(ev);
            }
            RemoteAgentEvent::AssistantRoundComplete {
                remote_message_id,
                remote_sequence,
                content,
                reasoning,
                tool_calls,
                input_tokens,
                output_tokens,
            } => {
                self.on_assistant_round_complete(
                    remote_message_id,
                    remote_sequence,
                    content,
                    reasoning,
                    tool_calls,
                    input_tokens,
                    output_tokens,
                )
                .await;
            }
            RemoteAgentEvent::ServerToolResult {
                remote_message_id,
                remote_sequence,
                tool_call_id,
                content,
                is_error,
            } => {
                self.on_server_tool_result(
                    remote_message_id.as_deref(),
                    remote_sequence,
                    &tool_call_id,
                    &content,
                    is_error,
                )
                .await;
            }
            RemoteAgentEvent::TitleUpdated { title } => {
                if !title.trim().is_empty() {
                    let conv_id = self.conversation_id.clone();
                    let now = now_ms();
                    let _ = self
                        .services
                        .db
                        .write(async |tx| conversation_ops::update_title(tx, &conv_id, &title, now).await)
                        .await;
                    let _ = self.services.events.emit_conversation_updated(&self.conversation_id);
                }
            }
            RemoteAgentEvent::TurnPaused => {
                self.on_turn_paused();
            }
            RemoteAgentEvent::TurnFinished { reason, message } => {
                let stop_reason = match reason {
                    RemoteTurnFinishReason::Stop => ChatStopReason::EndTurn,
                    RemoteTurnFinishReason::Length => ChatStopReason::MaxTokens,
                    RemoteTurnFinishReason::Interrupted => ChatStopReason::Cancelled,
                    RemoteTurnFinishReason::Error => ChatStopReason::Error,
                };
                self.finish_turn(stop_reason, message).await;
            }
            RemoteAgentEvent::Error { code, message } => {
                tracing::warn!(
                    conversation_id = %self.conversation_id,
                    adapter_kind = %self.adapter_kind,
                    code = ?code,
                    error = %message,
                    "remote agent server reported error"
                );
                let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(turn) = guard.active_turn.as_mut() {
                    turn.last_error = Some(message);
                }
            }
            RemoteAgentEvent::ConnectionClosed { reason } => {
                let (health, stop_msg) = match reason {
                    RemoteCloseReason::Normal => (RemoteSessionHealth::Disconnected("closed".into()), None),
                    RemoteCloseReason::SessionBusy => (
                        RemoteSessionHealth::BusyElsewhere,
                        Some("This remote conversation is open in another client.".into()),
                    ),
                    RemoteCloseReason::Unauthorized => (
                        RemoteSessionHealth::Unauthorized,
                        Some("Remote authentication expired. Please sign in again.".into()),
                    ),
                    RemoteCloseReason::Forbidden(detail) => (
                        RemoteSessionHealth::Disconnected(detail.clone()),
                        Some(format!("Remote access forbidden: {detail}")),
                    ),
                    RemoteCloseReason::NotFound => (
                        RemoteSessionHealth::Disconnected("not_found".into()),
                        Some("Remote conversation not found.".into()),
                    ),
                    RemoteCloseReason::Kicked(detail) => (
                        RemoteSessionHealth::Disconnected(detail.clone()),
                        Some(format!("Disconnected by server: {detail}")),
                    ),
                    RemoteCloseReason::RateLimited => (
                        RemoteSessionHealth::Disconnected("rate_limited".into()),
                        Some("Remote server rate limit exceeded.".into()),
                    ),
                    RemoteCloseReason::Transport(detail) => (
                        RemoteSessionHealth::Disconnected(detail.clone()),
                        Some(format!("Remote connection lost: {detail}")),
                    ),
                };
                {
                    let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    guard.health = health;
                    guard.alive = false;
                }
                let stop_reason = if stop_msg.is_some() {
                    ChatStopReason::Error
                } else {
                    ChatStopReason::Cancelled
                };
                self.finish_turn(stop_reason, stop_msg).await;
            }
        }
    }

    async fn on_message_appended(&self, request_id: Option<&str>, record: super::adapter::RemoteMessageRecord) {
        let matched_local_id = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(turn) = guard.active_turn.as_mut()
                && record.role == RemoteMessageRole::User
                && let Some((ref pending_req, ref local_id)) = turn.pending_user_request
                && request_id.is_none_or(|r| r == pending_req)
            {
                let id = local_id.clone();
                turn.pending_user_request = None;
                Some(id)
            } else {
                None
            }
        };

        if let Some(local_id) = matched_local_id {
            let now = now_ms();
            let conv_id = self.conversation_id.clone();
            let _ = self
                .services
                .db
                .write(async |tx| {
                    session_ops::upsert_link(
                        tx,
                        &conv_id,
                        &record.remote_message_id,
                        Some(record.remote_sequence),
                        &local_id,
                        now,
                    )
                    .await?;
                    if let Some(sess) = session_ops::get(tx, &conv_id).await? {
                        let next_seq = Some(
                            sess.last_synced_sequence
                                .map_or(record.remote_sequence, |prev| prev.max(record.remote_sequence)),
                        );
                        session_ops::update_sync_watermark(
                            tx,
                            &conv_id,
                            next_seq,
                            sess.last_synced_message_count + 1,
                            now,
                        )
                        .await?;
                    }
                    Ok::<_, sea_orm::DbErr>(())
                })
                .await;
        }
    }

    async fn ensure_open_round(&self, remote_message_id: &str) -> Option<String> {
        let (turn_id, parent_id) = {
            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let turn = guard.active_turn.as_ref()?;
            if let Some(round) = turn.open_round.as_ref()
                && round.remote_message_id == remote_message_id
            {
                return Some(round.local_message_id.clone());
            }
            (turn.turn_id.clone(), turn.parent_id.clone())
        };

        let local_id = engine::begin_assistant(
            &self.services.db,
            &self.conversation_id,
            &turn_id,
            (None, Some(&self.adapter_kind)),
            &self.model_label,
            parent_id.as_deref(),
        )
        .await
        .ok()?;

        let _ = self.services.events.emit_chat(ChatStreamEvent::MessageStart {
            message_id: local_id.clone(),
            turn_id,
            conversation_id: self.conversation_id.clone(),
            trigger: TurnTrigger::User,
            model_id: Some(self.model_label.clone()),
        });

        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(turn) = guard.active_turn.as_mut() {
            turn.parent_id = Some(local_id.clone());
            turn.last_assistant_message_id = Some(local_id.clone());
            turn.open_round = Some(OpenRound {
                remote_message_id: remote_message_id.to_owned(),
                local_message_id: local_id.clone(),
                text: String::new(),
                reasoning: String::new(),
                tool_calls: HashMap::new(),
            });
        }
        Some(local_id)
    }

    #[allow(clippy::too_many_arguments)]
    async fn on_assistant_round_complete(
        &self,
        remote_message_id: String,
        remote_sequence: Option<i64>,
        content: String,
        reasoning: Option<String>,
        tool_calls: Vec<RemoteToolCall>,
        input_tokens: Option<i32>,
        output_tokens: Option<i32>,
    ) {
        let Some(local_id) = self.ensure_open_round(&remote_message_id).await else {
            return;
        };

        // Ensure every tool call in the authoritative completion frame has been announced.
        for tc in &tool_calls {
            let display_name = tc
                .client_tool_ref
                .as_ref()
                .map(|r| r.original_tool_name.clone())
                .unwrap_or_else(|| tc.name.clone());
            let first = {
                let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                guard.active_turn.as_mut().is_some_and(|t| {
                    t.tool_call_owners.insert(tc.id.clone(), local_id.clone());
                    t.announced_calls.insert(tc.id.clone())
                })
            };
            let ev = if first {
                ChatStreamEvent::ToolCall {
                    call_id: tc.id.clone(),
                    tool_name: display_name,
                    arguments: tc.arguments.clone(),
                    message_id: local_id.clone(),
                    conversation_id: self.conversation_id.clone(),
                }
            } else {
                ChatStreamEvent::ToolCallRevised {
                    call_id: tc.id.clone(),
                    tool_name: display_name,
                    arguments: tc.arguments.clone(),
                    message_id: local_id.clone(),
                    conversation_id: self.conversation_id.clone(),
                }
            };
            let _ = self.services.events.emit_chat(ev);
        }

        let tool_calls_json = serialize_tool_calls_json(&tool_calls);
        let usage = MessageUsage {
            input_tokens,
            output_tokens,
            ..MessageUsage::default()
        };
        let _ = engine::complete_assistant(
            &self.services.db,
            &local_id,
            &content,
            reasoning.as_deref(),
            tool_calls_json.as_deref(),
            None,
            usage,
            None,
            StreamTiming::default(),
        )
        .await;

        let now = now_ms();
        let conv_id = self.conversation_id.clone();
        let _ = self
            .services
            .db
            .write(async |tx| {
                session_ops::upsert_link(tx, &conv_id, &remote_message_id, remote_sequence, &local_id, now).await?;
                if let Some(sess) = session_ops::get(tx, &conv_id).await? {
                    let next_seq = match (sess.last_synced_sequence, remote_sequence) {
                        (Some(a), Some(b)) => Some(a.max(b)),
                        (a, b) => a.or(b),
                    };
                    session_ops::update_sync_watermark(tx, &conv_id, next_seq, sess.last_synced_message_count + 1, now)
                        .await?;
                }
                Ok::<_, sea_orm::DbErr>(())
            })
            .await;

        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(turn) = guard.active_turn.as_mut() {
            turn.open_round = None;
            if let Some(it) = input_tokens {
                turn.input_tokens = Some(turn.input_tokens.map_or(it, |prev| prev + it));
            }
            if let Some(ot) = output_tokens {
                turn.output_tokens = Some(turn.output_tokens.map_or(ot, |prev| prev + ot));
            }
            turn.last_completed_round = Some(CompletedRound {
                local_message_id: local_id,
                tool_calls,
            });
        }
    }

    async fn on_server_tool_result(
        &self,
        remote_message_id: Option<&str>,
        remote_sequence: Option<i64>,
        tool_call_id: &str,
        content: &str,
        is_error: bool,
    ) {
        let (turn_id, parent_id, owner_assistant_id) = {
            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(turn) = guard.active_turn.as_ref() else {
                return;
            };
            let owner = turn
                .tool_call_owners
                .get(tool_call_id)
                .cloned()
                .or_else(|| turn.open_round.as_ref().map(|r| r.local_message_id.clone()))
                .or_else(|| turn.last_assistant_message_id.clone());
            (turn.turn_id.clone(), turn.parent_id.clone(), owner)
        };
        let outcome = if is_error {
            ToolOutcome::Error
        } else {
            ToolOutcome::Success
        };
        let local_id = engine::append_tool_result(
            &self.services.db,
            &self.conversation_id,
            &turn_id,
            tool_call_id,
            content,
            2,
            outcome.as_str(),
            parent_id.as_deref(),
        )
        .await;

        if let Some(local_id) = local_id {
            if let Some(rid) = remote_message_id {
                let now = now_ms();
                let conv_id = self.conversation_id.clone();
                let _ = self
                    .services
                    .db
                    .write(async |tx| {
                        session_ops::upsert_link(tx, &conv_id, rid, remote_sequence, &local_id, now).await?;
                        if let Some(sess) = session_ops::get(tx, &conv_id).await? {
                            let next_seq = match (sess.last_synced_sequence, remote_sequence) {
                                (Some(a), Some(b)) => Some(a.max(b)),
                                (a, b) => a.or(b),
                            };
                            session_ops::update_sync_watermark(
                                tx,
                                &conv_id,
                                next_seq,
                                sess.last_synced_message_count + 1,
                                now,
                            )
                            .await?;
                        }
                        Ok::<_, sea_orm::DbErr>(())
                    })
                    .await;
            }
            {
                let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(turn) = guard.active_turn.as_mut() {
                    turn.parent_id = Some(local_id.clone());
                }
            }
            let _ = self.services.events.emit_chat(ChatStreamEvent::ToolResult {
                call_id: tool_call_id.to_owned(),
                result: content.to_owned(),
                media: Vec::new(),
                outcome,
                message_id: owner_assistant_id.unwrap_or(local_id),
                conversation_id: self.conversation_id.clone(),
            });
        }
    }

    /// Spawn non-blocking dispatch for paused client tools / server confirmations / user inputs.
    fn on_turn_paused(self: &Arc<Self>) {
        let (turn_id, cancel, round) = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(turn) = guard.active_turn.as_mut() else {
                return;
            };
            let Some(round) = turn.last_completed_round.take() else {
                return;
            };
            (turn.turn_id.clone(), turn.cancel.clone(), round)
        };

        let client_calls: Vec<RemoteToolCall> = round
            .tool_calls
            .iter()
            .filter(|tc| tc.client_tool_ref.is_some())
            .cloned()
            .collect();
        let confirm_calls: Vec<RemoteToolCall> = round
            .tool_calls
            .iter()
            .filter(|tc| tc.client_tool_ref.is_none() && tc.confirmation_state == RemoteToolConfirmationState::Pending)
            .cloned()
            .collect();
        let input_calls: Vec<RemoteToolCall> = round
            .tool_calls
            .iter()
            .filter(|tc| {
                tc.client_tool_ref.is_none() && tc.confirmation_state == RemoteToolConfirmationState::AwaitingInput
            })
            .cloned()
            .collect();

        if client_calls.is_empty() && confirm_calls.is_empty() && input_calls.is_empty() {
            return;
        }

        let session = self.clone();
        let assistant_message_id = round.local_message_id;
        tokio::spawn(async move {
            let mut needs_resume_completion = false;

            // 1. Handle server-side pending confirmations first (each goes through services.approvals).
            for tc in confirm_calls {
                if cancel.is_cancelled() {
                    return;
                }
                let decision = ask_approval_card(
                    &session.services,
                    &session.conversation_id,
                    &turn_id,
                    &assistant_message_id,
                    &tc.id,
                    &tc.name,
                    &tc.arguments,
                    &cancel,
                )
                .await;
                let wire = match decision {
                    Ok(ApprovalDecision::Approved) => RemoteToolConfirmationDecision {
                        tool_call_id: tc.id.clone(),
                        accept: true,
                        reason: None,
                        edited_arguments_json: None,
                    },
                    Ok(ApprovalDecision::Denied(reason)) => RemoteToolConfirmationDecision {
                        tool_call_id: tc.id.clone(),
                        accept: false,
                        reason,
                        edited_arguments_json: None,
                    },
                    Ok(ApprovalDecision::Response(text)) => RemoteToolConfirmationDecision {
                        tool_call_id: tc.id.clone(),
                        accept: true,
                        reason: Some(text),
                        edited_arguments_json: None,
                    },
                    Err(err) => RemoteToolConfirmationDecision {
                        tool_call_id: tc.id.clone(),
                        accept: false,
                        reason: Some(err),
                        edited_arguments_json: None,
                    },
                };
                let req_id = uuid::Uuid::new_v4().to_string();
                if let Err(error) = session.connection.send_tool_confirmation(&req_id, &wire).await {
                    tracing::error!(error = %error, "failed to send remote tool confirmation");
                    session.finish_turn(ChatStopReason::Error, Some(error)).await;
                    return;
                }
            }

            // 2. Handle server-side awaiting_input (e.g. ask_user).
            for tc in input_calls {
                if cancel.is_cancelled() {
                    return;
                }
                let decision = ask_approval_card(
                    &session.services,
                    &session.conversation_id,
                    &turn_id,
                    &assistant_message_id,
                    &tc.id,
                    "ask_user",
                    &tc.arguments,
                    &cancel,
                )
                .await;
                let (content, is_success, denied) = match decision {
                    Ok(ApprovalDecision::Response(answer)) => (answer, true, false),
                    Ok(ApprovalDecision::Approved) => ("Confirmed".into(), true, false),
                    Ok(ApprovalDecision::Denied(reason)) => {
                        (reason.unwrap_or_else(|| "User declined to answer.".into()), false, true)
                    }
                    Err(err) => (err, false, true),
                };
                let result = super::adapter::ClientToolExecutionResult {
                    tool_call_id: tc.id.clone(),
                    content,
                    is_success,
                    denied,
                };
                if let Err(error) = session
                    .persist_and_send_client_result(&turn_id, &assistant_message_id, &result)
                    .await
                {
                    session.finish_turn(ChatStopReason::Error, Some(error)).await;
                    return;
                }
                needs_resume_completion = true;
            }

            // 3. Execute client-proxied local workspace tools (strict whitelist + approvals + sandbox).
            for tc in client_calls {
                if cancel.is_cancelled() {
                    return;
                }
                let Some(tref) = tc.client_tool_ref.as_ref() else {
                    continue;
                };
                let result = execute_workspace_tool(
                    &session.services,
                    WorkspaceToolExecution {
                        conversation_id: &session.conversation_id,
                        turn_id: &turn_id,
                        assistant_message_id: &assistant_message_id,
                        cwd: &session.cwd,
                        tool_call_id: &tc.id,
                        tool_name: &tref.original_tool_name,
                        raw_arguments: &tc.arguments,
                        max_result_bytes: session.max_tool_result_bytes,
                        cancel: &cancel,
                    },
                )
                .await;

                if let Err(error) = session
                    .persist_and_send_client_result(&turn_id, &assistant_message_id, &result)
                    .await
                {
                    session.finish_turn(ChatStopReason::Error, Some(error)).await;
                    return;
                }
                needs_resume_completion = true;
            }

            // 4. Resume completion, re-sending the exact stable `exposed_tools` list.
            if needs_resume_completion && !cancel.is_cancelled() {
                let tid = turn_id.clone();
                let _ = session
                    .services
                    .db
                    .write(async |tx| turn_ops::set_phase(tx, &tid, TurnPhase::Streaming, None, now_ms()).await)
                    .await;
                let req_id = uuid::Uuid::new_v4().to_string();
                if let Err(error) = session
                    .connection
                    .request_completion(&req_id, &session.exposed_tools)
                    .await
                {
                    session.finish_turn(ChatStopReason::Error, Some(error)).await;
                }
            }
        });
    }

    async fn persist_and_send_client_result(
        &self,
        turn_id: &str,
        assistant_message_id: &str,
        result: &super::adapter::ClientToolExecutionResult,
    ) -> Result<(), String> {
        let outcome = if result.denied {
            ToolOutcome::Denied
        } else if result.is_success {
            ToolOutcome::Success
        } else {
            ToolOutcome::Error
        };
        let parent_id = {
            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.active_turn.as_ref().and_then(|t| t.parent_id.clone())
        };
        if let Some(local_id) = engine::append_tool_result(
            &self.services.db,
            &self.conversation_id,
            turn_id,
            &result.tool_call_id,
            &result.content,
            2,
            outcome.as_str(),
            parent_id.as_deref(),
        )
        .await
        {
            {
                let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(turn) = guard.active_turn.as_mut() {
                    turn.parent_id = Some(local_id.clone());
                }
            }
            let _ = self.services.events.emit_chat(ChatStreamEvent::ToolResult {
                call_id: result.tool_call_id.clone(),
                result: result.content.clone(),
                media: Vec::new(),
                outcome,
                message_id: assistant_message_id.to_owned(),
                conversation_id: self.conversation_id.clone(),
            });
        }
        let req_id = uuid::Uuid::new_v4().to_string();
        self.connection.send_tool_result(&req_id, result).await
    }

    async fn finish_turn(&self, reason: ChatStopReason, error_message: Option<String>) {
        let taken = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.active_turn.take()
        };
        let Some(turn) = taken else {
            return;
        };

        turn.cancel.cancel();
        let last_msg_id = turn
            .open_round
            .as_ref()
            .map(|r| r.local_message_id.clone())
            .or(turn.parent_id);

        let had_output = turn.open_round.is_some() || turn.last_completed_round.is_some();
        let effective_reason = if matches!(reason, ChatStopReason::EndTurn) && turn.last_error.is_some() && !had_output
        {
            ChatStopReason::Error
        } else {
            reason
        };
        let turn_status = match effective_reason {
            ChatStopReason::EndTurn | ChatStopReason::MaxTokens | ChatStopReason::Refusal => {
                crate::db::models::turn::TurnStatus::Done
            }
            ChatStopReason::Cancelled => crate::db::models::turn::TurnStatus::Cancelled,
            ChatStopReason::Error | ChatStopReason::LoopDetected | ChatStopReason::MaxTurnRequests => {
                crate::db::models::turn::TurnStatus::Failed
            }
        };
        let effective_error = error_message
            .or(turn.last_error)
            .or_else(|| matches!(effective_reason, ChatStopReason::Error).then(|| "Remote agent turn failed.".into()));
        let now = now_ms();
        let tid = turn.turn_id.clone();
        let err_clone = effective_error.clone();
        let _ = self
            .services
            .db
            .write(async |tx| turn_ops::finish(tx, &tid, turn_status, err_clone.as_deref(), now).await)
            .await;

        let _ = self.services.events.emit_chat(ChatStreamEvent::Stop {
            reason: effective_reason,
            message_id: last_msg_id,
            turn_id: turn.turn_id,
            conversation_id: self.conversation_id.clone(),
            input_tokens: turn.input_tokens,
            output_tokens: turn.output_tokens,
        });
        let _ = self.services.events.emit_conversation_updated(&self.conversation_id);

        drop(turn.lease);
        let outcome = match effective_error {
            Some(err) if matches!(effective_reason, ChatStopReason::Error) => Err(err),
            _ => Ok(()),
        };
        let _ = turn.done_tx.send(outcome);
    }
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;

    use super::*;
    use crate::db::sea::ops::remote_agent_session::RemoteAgentSessionUpsert;
    use crate::remote_agent::adapter::*;
    use crate::remote_agent::workspace_tools::build_exposed_workspace_tools;

    struct ScriptedConnection {
        tx_events: mpsc::Sender<RemoteAgentEvent>,
        completion_requests: Mutex<Vec<Vec<String>>>,
        tool_results: Mutex<Vec<ClientToolExecutionResult>>,
    }

    #[async_trait]
    impl RemoteAgentConnection for ScriptedConnection {
        async fn send_user_message(&self, request_id: &str, content: &str) -> Result<(), String> {
            let _ = self
                .tx_events
                .send(RemoteAgentEvent::MessageAppended {
                    request_id: Some(request_id.to_owned()),
                    record: RemoteMessageRecord {
                        remote_message_id: "rm-user-1".into(),
                        remote_sequence: 1,
                        role: RemoteMessageRole::User,
                        content: content.to_owned(),
                        reasoning: None,
                        tool_calls: Vec::new(),
                        tool_call_id: None,
                        tool_is_error: None,
                        created_at_ms: 1000,
                    },
                })
                .await;
            Ok(())
        }

        async fn request_completion(&self, _request_id: &str, exposed_tools: &[ExposedToolSpec]) -> Result<(), String> {
            let names: Vec<String> = exposed_tools.iter().map(|t| t.name.clone()).collect();
            let count = {
                let mut list = self.completion_requests.lock().unwrap();
                list.push(names);
                list.len()
            };

            if count == 1 {
                // Round 1: invoke client-side read_file and pause.
                let _ = self
                    .tx_events
                    .send(RemoteAgentEvent::AssistantRoundComplete {
                        remote_message_id: "rm-asst-1".into(),
                        remote_sequence: Some(2),
                        content: "Let me read that file.".into(),
                        reasoning: None,
                        tool_calls: vec![RemoteToolCall {
                            id: "call-1".into(),
                            name: "mcp_meridian_read_file".into(),
                            arguments: r#"{"path":"note.txt"}"#.into(),
                            confirmation_state: RemoteToolConfirmationState::AwaitingInput,
                            client_tool_ref: Some(RemoteClientToolRef {
                                label: "meridian".into(),
                                original_tool_name: "read_file".into(),
                            }),
                        }],
                        input_tokens: Some(10),
                        output_tokens: Some(5),
                    })
                    .await;
                let _ = self.tx_events.send(RemoteAgentEvent::TurnPaused).await;
            } else {
                // Round 2: final answer after receiving tool result.
                let _ = self
                    .tx_events
                    .send(RemoteAgentEvent::TextDelta {
                        remote_message_id: "rm-asst-2".into(),
                        delta: "File says: hello!".into(),
                    })
                    .await;
                let _ = self
                    .tx_events
                    .send(RemoteAgentEvent::AssistantRoundComplete {
                        remote_message_id: "rm-asst-2".into(),
                        remote_sequence: Some(4),
                        content: "File says: hello!".into(),
                        reasoning: None,
                        tool_calls: Vec::new(),
                        input_tokens: Some(20),
                        output_tokens: Some(8),
                    })
                    .await;
                let _ = self
                    .tx_events
                    .send(RemoteAgentEvent::TurnFinished {
                        reason: RemoteTurnFinishReason::Stop,
                        message: None,
                    })
                    .await;
            }
            Ok(())
        }

        async fn send_tool_result(&self, _request_id: &str, result: &ClientToolExecutionResult) -> Result<(), String> {
            self.tool_results.lock().unwrap().push(result.clone());
            Ok(())
        }

        async fn send_tool_confirmation(
            &self,
            _request_id: &str,
            _decision: &RemoteToolConfirmationDecision,
        ) -> Result<(), String> {
            Ok(())
        }

        async fn stop_completion(&self, _request_id: &str) -> Result<(), String> {
            Ok(())
        }

        async fn close(&self) -> Result<(), String> {
            Ok(())
        }
    }

    struct DummyAdapter;
    #[async_trait]
    impl RemoteAgentAdapter for DummyAdapter {
        fn descriptor(&self) -> RemoteAgentDescriptor {
            RemoteAgentDescriptor {
                id: "dummy".into(),
                display_name: "Dummy".into(),
                auth_kind: RemoteAuthKind::DeviceCode,
                base_url: None,
            }
        }
        async fn start_auth(&self, _: &Services) -> Result<RemoteAuthChallenge, String> {
            unimplemented!()
        }
        async fn cancel_auth(&self) -> Result<(), String> {
            Ok(())
        }
        async fn auth_status(&self, _: &Services) -> Result<RemoteAuthStatus, String> {
            unimplemented!()
        }
        async fn disconnect(&self, _: &Services) -> Result<(), String> {
            Ok(())
        }
        async fn list_agents(&self, _: &Services, _: RemoteAgentListQuery) -> Result<RemoteAgentPage, String> {
            unimplemented!()
        }
        async fn list_sessions(&self, _: &Services, _: RemoteSessionListQuery) -> Result<RemoteSessionPage, String> {
            unimplemented!()
        }
        async fn create_session(
            &self,
            _: &Services,
            _: RemoteSessionCreateParams,
        ) -> Result<RemoteSessionCreated, String> {
            unimplemented!()
        }
        async fn fetch_session_meta(&self, _: &Services, _: &str) -> Result<RemoteSessionMeta, String> {
            unimplemented!()
        }
        async fn fetch_messages(
            &self,
            _: &Services,
            _: &str,
            _: i64,
            _: i64,
        ) -> Result<Vec<RemoteMessageRecord>, String> {
            unimplemented!()
        }
        async fn connect(
            &self,
            _: &Services,
            _: &str,
            _: Vec<ExposedToolSpec>,
        ) -> Result<(Box<dyn RemoteAgentConnection>, mpsc::Receiver<RemoteAgentEvent>), String> {
            unimplemented!()
        }
    }

    #[tokio::test]
    async fn full_client_tool_pause_execute_and_resume_cycle() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("workspace");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(work.join("note.txt"), "hello from workspace").unwrap();

        let services = crate::services::bare_services(dir.path()).await;
        services
            .db
            .write(async |tx| {
                let conv = crate::db::entity::conversation::Model {
                    id: "c1".into(),
                    title: Some("Test".into()),
                    assistant_id: None,
                    is_pinned: SqlBool::FALSE,
                    is_archived: SqlBool::FALSE,
                    message_count: 0,
                    created_at: 1,
                    updated_at: 1,
                    project_id: None,
                    thinking_level: None,
                    fast_mode: SqlBool::FALSE,
                    mode: None,
                    head_message_id: None,
                    accept_edits: SqlBool::FALSE,
                    parent_conversation_id: None,
                    spawned_by_message_id: None,
                    spawned_by_call_id: None,
                    spawned_turn_id: None,
                    agent_kind: Some(crate::remote_agent::AGENT_KIND.into()),
                    agent_provider_id: None,
                    agent_model_id: None,
                    logical_model_id: None,
                    deployment_id: None,
                };
                conversation_ops::insert(tx, conv).await?;
                session_ops::upsert(
                    tx,
                    RemoteAgentSessionUpsert {
                        conversation_id: "c1".into(),
                        adapter_kind: "dummy".into(),
                        remote_session_id: "rs-1".into(),
                        remote_agent_id: "a1".into(),
                        remote_agent_name: "Agent".into(),
                        cwd: work.to_string_lossy().into_owned(),
                        adapter_state_json: None,
                    },
                    1,
                )
                .await
            })
            .await
            .unwrap();

        let (tx, rx) = mpsc::channel(32);
        let conn = Arc::new(ScriptedConnection {
            tx_events: tx,
            completion_requests: Mutex::new(Vec::new()),
            tool_results: Mutex::new(Vec::new()),
        });

        struct ArcConn(Arc<ScriptedConnection>);
        #[async_trait]
        impl RemoteAgentConnection for ArcConn {
            async fn send_user_message(&self, r: &str, c: &str) -> Result<(), String> {
                self.0.send_user_message(r, c).await
            }
            async fn request_completion(&self, r: &str, e: &[ExposedToolSpec]) -> Result<(), String> {
                self.0.request_completion(r, e).await
            }
            async fn send_tool_result(&self, r: &str, res: &ClientToolExecutionResult) -> Result<(), String> {
                self.0.send_tool_result(r, res).await
            }
            async fn send_tool_confirmation(&self, r: &str, d: &RemoteToolConfirmationDecision) -> Result<(), String> {
                self.0.send_tool_confirmation(r, d).await
            }
            async fn stop_completion(&self, r: &str) -> Result<(), String> {
                self.0.stop_completion(r).await
            }
            async fn close(&self) -> Result<(), String> {
                self.0.close().await
            }
        }

        let tools = build_exposed_workspace_tools(&services);
        let captured_events = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
        struct CaptureSink(Arc<Mutex<Vec<serde_json::Value>>>);
        impl crate::events::EventSink for CaptureSink {
            fn emit(&self, channel: &str, payload: &serde_json::Value) -> Result<(), String> {
                if channel == "chat-stream" {
                    self.0.lock().unwrap().push(payload.clone());
                }
                Ok(())
            }
        }
        let _sink = services
            .events
            .register(Arc::new(CaptureSink(captured_events.clone())), false);

        let session = RemoteAgentSession::spawn(
            services.clone(),
            &DummyAdapter,
            "c1".into(),
            "rs-1".into(),
            "Agent".into(),
            work.to_string_lossy().into_owned(),
            tools,
            Box::new(ArcConn(conn.clone())),
            rx,
        );

        let done = session.send_prompt("read note.txt", None).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), done)
            .await
            .expect("turn should complete")
            .expect("done channel should resolve")
            .expect("turn should succeed");

        // `send_prompt` must not emit `user_message` — the composer already
        // appends an optimistic bubble, so emitting it duplicates the prompt.
        {
            let events = captured_events.lock().unwrap();
            assert!(
                !events
                    .iter()
                    .any(|ev| ev.get("type").and_then(|v| v.as_str()) == Some("user_message")),
                "send_prompt must not emit ChatStreamEvent::UserMessage"
            );
        }

        // Both initial and resumed request_completion must carry the full exposed tool set.
        {
            let reqs = conn.completion_requests.lock().unwrap();
            assert_eq!(reqs.len(), 2);
            assert_eq!(reqs[0], reqs[1]);
            assert!(reqs[0].contains(&"read_file".to_string()));
        }

        // Local workspace tool ran and reported its real output back.
        {
            let results = conn.tool_results.lock().unwrap();
            assert_eq!(results.len(), 1);
            assert!(results[0].is_success);
            assert!(results[0].content.contains("hello from workspace"));
        }

        // Transcript persisted user + assistant1 + tool + assistant2, all with valid public `source: None`
        // and canonical OpenAI `tool_calls` format.
        let persisted = message_ops::list(&services.db, "c1").await.unwrap();
        assert_eq!(persisted.len(), 4);
        assert!(persisted.iter().all(|m| m.source.is_none()));
        let parsed_calls = crate::agent::tool_calls::parse_stored_tool_calls(
            persisted[1].schema_version,
            persisted[1].tool_calls.as_deref(),
        )
        .expect("persisted remote_agent tool_calls must satisfy parse_stored_tool_calls");
        assert_eq!(parsed_calls.len(), 1);
        assert_eq!(parsed_calls[0].name, "read_file");
        assert_eq!(persisted[3].content, "File says: hello!");

        // ToolResult stream events must target the owning assistant row, not the
        // newly inserted `role = "tool"` row, otherwise the frontend leaves the
        // tool card stuck in `running` and marks subsequent tools as `queued`.
        {
            let events = captured_events.lock().unwrap();
            let tool_result = events
                .iter()
                .find(|ev| {
                    ev.get("type").and_then(|v| v.as_str()) == Some("tool_result")
                        && ev.get("call_id").and_then(|v| v.as_str()) == Some("call-1")
                })
                .expect("client tool should emit ChatStreamEvent::ToolResult");
            assert_eq!(
                tool_result.get("message_id").and_then(|v| v.as_str()),
                Some(persisted[1].id.as_str())
            );
            assert_ne!(
                tool_result.get("message_id").and_then(|v| v.as_str()),
                Some(persisted[2].id.as_str())
            );
        }
    }

    #[tokio::test]
    async fn server_and_client_tool_results_target_their_owning_assistant_message() {
        struct MixedRoundConn {
            tx: mpsc::Sender<RemoteAgentEvent>,
            calls: Mutex<usize>,
        }
        #[async_trait]
        impl RemoteAgentConnection for MixedRoundConn {
            async fn send_user_message(&self, _req: &str, _content: &str) -> Result<(), String> {
                Ok(())
            }
            async fn request_completion(&self, _req: &str, _tools: &[ExposedToolSpec]) -> Result<(), String> {
                let n = {
                    let mut c = self.calls.lock().unwrap();
                    *c += 1;
                    *c
                };
                if n == 1 {
                    // Round 1: server-side `code_interpreter` tool call + server result.
                    let _ = self
                        .tx
                        .send(RemoteAgentEvent::ToolCallDelta {
                            remote_message_id: "rm-a1".into(),
                            call_id: "call-srv-1".into(),
                            name: Some("code_interpreter".into()),
                            arguments_delta: Some(r#"{"code":"print(1)"}"#.into()),
                            client_tool_ref: None,
                            confirmation_state: RemoteToolConfirmationState::None,
                        })
                        .await;
                    let _ = self
                        .tx
                        .send(RemoteAgentEvent::AssistantRoundComplete {
                            remote_message_id: "rm-a1".into(),
                            remote_sequence: Some(2),
                            content: String::new(),
                            reasoning: None,
                            tool_calls: vec![RemoteToolCall {
                                id: "call-srv-1".into(),
                                name: "code_interpreter".into(),
                                arguments: r#"{"code":"print(1)"}"#.into(),
                                confirmation_state: RemoteToolConfirmationState::None,
                                client_tool_ref: None,
                            }],
                            input_tokens: Some(10),
                            output_tokens: Some(4),
                        })
                        .await;
                    let _ = self
                        .tx
                        .send(RemoteAgentEvent::ServerToolResult {
                            remote_message_id: Some("rm-t1".into()),
                            remote_sequence: Some(3),
                            tool_call_id: "call-srv-1".into(),
                            content: "1\n".into(),
                            is_error: false,
                        })
                        .await;
                    // Round 2: client-side `read_file` tool call + TurnPaused.
                    let _ = self
                        .tx
                        .send(RemoteAgentEvent::AssistantRoundComplete {
                            remote_message_id: "rm-a2".into(),
                            remote_sequence: Some(4),
                            content: String::new(),
                            reasoning: None,
                            tool_calls: vec![RemoteToolCall {
                                id: "call-cli-1".into(),
                                name: "mcp_meridian_read_file".into(),
                                arguments: r#"{"path":"note.txt"}"#.into(),
                                confirmation_state: RemoteToolConfirmationState::AwaitingInput,
                                client_tool_ref: Some(RemoteClientToolRef {
                                    label: "meridian".into(),
                                    original_tool_name: "read_file".into(),
                                }),
                            }],
                            input_tokens: Some(15),
                            output_tokens: Some(5),
                        })
                        .await;
                    let _ = self.tx.send(RemoteAgentEvent::TurnPaused).await;
                } else {
                    // Round 3: final text answer.
                    let _ = self
                        .tx
                        .send(RemoteAgentEvent::AssistantRoundComplete {
                            remote_message_id: "rm-a3".into(),
                            remote_sequence: Some(6),
                            content: "All done.".into(),
                            reasoning: None,
                            tool_calls: Vec::new(),
                            input_tokens: Some(20),
                            output_tokens: Some(3),
                        })
                        .await;
                    let _ = self
                        .tx
                        .send(RemoteAgentEvent::TurnFinished {
                            reason: RemoteTurnFinishReason::Stop,
                            message: None,
                        })
                        .await;
                }
                Ok(())
            }
            async fn send_tool_result(&self, _req: &str, _res: &ClientToolExecutionResult) -> Result<(), String> {
                Ok(())
            }
            async fn send_tool_confirmation(
                &self,
                _req: &str,
                _dec: &RemoteToolConfirmationDecision,
            ) -> Result<(), String> {
                Ok(())
            }
            async fn stop_completion(&self, _req: &str) -> Result<(), String> {
                Ok(())
            }
            async fn close(&self) -> Result<(), String> {
                Ok(())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("workspace");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(work.join("note.txt"), "ok").unwrap();

        let services = crate::services::bare_services(dir.path()).await;
        services
            .db
            .write(async |tx| {
                let conv = crate::db::entity::conversation::Model {
                    id: "c-mixed".into(),
                    title: Some("Mixed".into()),
                    assistant_id: None,
                    is_pinned: SqlBool::FALSE,
                    is_archived: SqlBool::FALSE,
                    message_count: 0,
                    created_at: 1,
                    updated_at: 1,
                    project_id: None,
                    thinking_level: None,
                    fast_mode: SqlBool::FALSE,
                    mode: None,
                    head_message_id: None,
                    accept_edits: SqlBool::FALSE,
                    parent_conversation_id: None,
                    spawned_by_message_id: None,
                    spawned_by_call_id: None,
                    spawned_turn_id: None,
                    agent_kind: Some(crate::remote_agent::AGENT_KIND.into()),
                    agent_provider_id: None,
                    agent_model_id: None,
                    logical_model_id: None,
                    deployment_id: None,
                };
                conversation_ops::insert(tx, conv).await?;
                session_ops::upsert(
                    tx,
                    RemoteAgentSessionUpsert {
                        conversation_id: "c-mixed".into(),
                        adapter_kind: "dummy".into(),
                        remote_session_id: "rs-mixed".into(),
                        remote_agent_id: "a1".into(),
                        remote_agent_name: "Agent".into(),
                        cwd: work.to_string_lossy().into_owned(),
                        adapter_state_json: None,
                    },
                    1,
                )
                .await
            })
            .await
            .unwrap();

        let captured = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
        struct Sink(Arc<Mutex<Vec<serde_json::Value>>>);
        impl crate::events::EventSink for Sink {
            fn emit(&self, channel: &str, payload: &serde_json::Value) -> Result<(), String> {
                if channel == "chat-stream" {
                    self.0.lock().unwrap().push(payload.clone());
                }
                Ok(())
            }
        }
        let _reg = services.events.register(Arc::new(Sink(captured.clone())), false);

        let (tx, rx) = mpsc::channel(32);
        let tools = build_exposed_workspace_tools(&services);
        let session = RemoteAgentSession::spawn(
            services.clone(),
            &DummyAdapter,
            "c-mixed".into(),
            "rs-mixed".into(),
            "Agent".into(),
            work.to_string_lossy().into_owned(),
            tools,
            Box::new(MixedRoundConn {
                tx,
                calls: Mutex::new(0),
            }),
            rx,
        );

        let done = session.send_prompt("run both tools", None).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), done)
            .await
            .expect("turn should complete")
            .expect("done channel should resolve")
            .expect("turn should succeed");

        // Persisted order: user(0), assistant1(1), tool1(2), assistant2(3), tool2(4), assistant3(5)
        let persisted = message_ops::list(&services.db, "c-mixed").await.unwrap();
        assert_eq!(persisted.len(), 6);

        let events = captured.lock().unwrap();
        let find_event_msg_id = |ev_type: &str, call_id: &str| -> String {
            events
                .iter()
                .find(|ev| {
                    ev.get("type").and_then(|v| v.as_str()) == Some(ev_type)
                        && ev.get("call_id").and_then(|v| v.as_str()) == Some(call_id)
                })
                .and_then(|ev| ev.get("message_id"))
                .and_then(|v| v.as_str())
                .unwrap_or_else(|| panic!("missing {ev_type} for {call_id}"))
                .to_owned()
        };

        // Server tool result targets assistant1 (same message_id as its ToolCall), NOT tool1.
        assert_eq!(find_event_msg_id("tool_call", "call-srv-1"), persisted[1].id);
        assert_eq!(find_event_msg_id("tool_result", "call-srv-1"), persisted[1].id);
        assert_ne!(find_event_msg_id("tool_result", "call-srv-1"), persisted[2].id);

        // Client tool result targets assistant2 (same message_id as its ToolCall), NOT tool2.
        assert_eq!(find_event_msg_id("tool_call", "call-cli-1"), persisted[3].id);
        assert_eq!(find_event_msg_id("tool_result", "call-cli-1"), persisted[3].id);
        assert_ne!(find_event_msg_id("tool_result", "call-cli-1"), persisted[4].id);
    }

    #[tokio::test]
    async fn server_error_before_completion_done_propagates_to_registry_send_prompt() {
        struct ErroringConn {
            tx: mpsc::Sender<RemoteAgentEvent>,
        }
        #[async_trait]
        impl RemoteAgentConnection for ErroringConn {
            async fn send_user_message(&self, _req: &str, _content: &str) -> Result<(), String> {
                Ok(())
            }
            async fn request_completion(&self, _req: &str, _tools: &[ExposedToolSpec]) -> Result<(), String> {
                let tx = self.tx.clone();
                tokio::spawn(async move {
                    let _ = tx
                        .send(RemoteAgentEvent::Error {
                            code: Some("permission_denied".into()),
                            message: "client-side per-request MCP not enabled".into(),
                        })
                        .await;
                    let _ = tx
                        .send(RemoteAgentEvent::TurnFinished {
                            reason: RemoteTurnFinishReason::Error,
                            message: None,
                        })
                        .await;
                });
                Ok(())
            }
            async fn send_tool_result(&self, _req: &str, _res: &ClientToolExecutionResult) -> Result<(), String> {
                Ok(())
            }
            async fn send_tool_confirmation(
                &self,
                _req: &str,
                _dec: &RemoteToolConfirmationDecision,
            ) -> Result<(), String> {
                Ok(())
            }
            async fn stop_completion(&self, _req: &str) -> Result<(), String> {
                Ok(())
            }
            async fn close(&self) -> Result<(), String> {
                Ok(())
            }
        }

        struct ErrorAdapter;
        #[async_trait]
        impl RemoteAgentAdapter for ErrorAdapter {
            fn descriptor(&self) -> RemoteAgentDescriptor {
                RemoteAgentDescriptor {
                    id: "err_adapter".into(),
                    display_name: "ErrAdapter".into(),
                    auth_kind: RemoteAuthKind::DeviceCode,
                    base_url: None,
                }
            }
            async fn start_auth(&self, _: &Services) -> Result<RemoteAuthChallenge, String> {
                unimplemented!()
            }
            async fn cancel_auth(&self) -> Result<(), String> {
                Ok(())
            }
            async fn auth_status(&self, _: &Services) -> Result<RemoteAuthStatus, String> {
                unimplemented!()
            }
            async fn disconnect(&self, _: &Services) -> Result<(), String> {
                Ok(())
            }
            async fn list_agents(&self, _: &Services, _: RemoteAgentListQuery) -> Result<RemoteAgentPage, String> {
                unimplemented!()
            }
            async fn list_sessions(
                &self,
                _: &Services,
                _: RemoteSessionListQuery,
            ) -> Result<RemoteSessionPage, String> {
                unimplemented!()
            }
            async fn create_session(
                &self,
                _: &Services,
                _: RemoteSessionCreateParams,
            ) -> Result<RemoteSessionCreated, String> {
                unimplemented!()
            }
            async fn fetch_session_meta(&self, _: &Services, id: &str) -> Result<RemoteSessionMeta, String> {
                Ok(RemoteSessionMeta {
                    remote_session_id: id.into(),
                    title: "Err Test".into(),
                    remote_agent_id: "a1".into(),
                    remote_agent_name: "Agent".into(),
                    message_count: 0,
                    adapter_state_json: None,
                })
            }
            async fn fetch_messages(
                &self,
                _: &Services,
                _: &str,
                _: i64,
                _: i64,
            ) -> Result<Vec<RemoteMessageRecord>, String> {
                Ok(vec![])
            }
            async fn connect(
                &self,
                _: &Services,
                _: &str,
                _: Vec<ExposedToolSpec>,
            ) -> Result<(Box<dyn RemoteAgentConnection>, mpsc::Receiver<RemoteAgentEvent>), String> {
                let (tx, rx) = mpsc::channel(16);
                Ok((Box::new(ErroringConn { tx }), rx))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let services = crate::services::bare_services(dir.path()).await;
        services.remote_agents.register(Arc::new(ErrorAdapter));
        services
            .db
            .write(async |tx| {
                let conv = crate::db::entity::conversation::Model {
                    id: "c-err".into(),
                    title: Some("Err".into()),
                    assistant_id: None,
                    is_pinned: SqlBool::FALSE,
                    is_archived: SqlBool::FALSE,
                    message_count: 0,
                    created_at: 1,
                    updated_at: 1,
                    project_id: None,
                    thinking_level: None,
                    fast_mode: SqlBool::FALSE,
                    mode: None,
                    head_message_id: None,
                    accept_edits: SqlBool::FALSE,
                    parent_conversation_id: None,
                    spawned_by_message_id: None,
                    spawned_by_call_id: None,
                    spawned_turn_id: None,
                    agent_kind: Some(crate::remote_agent::AGENT_KIND.into()),
                    agent_provider_id: None,
                    agent_model_id: None,
                    logical_model_id: None,
                    deployment_id: None,
                };
                conversation_ops::insert(tx, conv).await?;
                session_ops::upsert(
                    tx,
                    RemoteAgentSessionUpsert {
                        conversation_id: "c-err".into(),
                        adapter_kind: "err_adapter".into(),
                        remote_session_id: "rs-err".into(),
                        remote_agent_id: "a1".into(),
                        remote_agent_name: "Agent".into(),
                        cwd: dir.path().to_string_lossy().into_owned(),
                        adapter_state_json: None,
                    },
                    1,
                )
                .await
            })
            .await
            .unwrap();

        let err = services
            .remote_agents
            .send_prompt(&services, "c-err", "hello", None)
            .await
            .expect_err("registry.send_prompt must await turn completion and return server error");
        assert!(err.contains("client-side per-request MCP not enabled"), "got: {err}");
    }
}
