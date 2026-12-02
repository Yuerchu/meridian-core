//! Platform-neutral adapter contracts for remote hosted agent platforms.
//!
//! Concrete adapters live in their own crate (e.g. `meridian-foxline`) and
//! implement [`RemoteAgentAdapter`] + [`RemoteAgentConnection`]. Nothing here
//! knows any concrete vendor URL, auth route, or wire envelope.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::mpsc;

use crate::services::Services;

/// Authentication scheme exposed by a remote agent adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteAuthKind {
    DeviceCode,
}

/// Static metadata describing a registered remote agent adapter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteAgentDescriptor {
    pub id: String,
    pub display_name: String,
    pub auth_kind: RemoteAuthKind,
    /// Optional informational base URL shown in settings UI (not editable by default).
    pub base_url: Option<String>,
}

/// Lifecycle state of an adapter's account authentication.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteAuthState {
    SignedOut,
    Pending,
    SignedIn,
    Denied,
    Expired,
}

/// Non-sensitive account metadata cached after sign-in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteAccountInfo {
    pub account_id: String,
    pub display_name: String,
    pub avatar_url: Option<String>,
}

/// Public challenge returned to the UI when a Device Code login starts.
/// Never carries the private `device_code`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteAuthChallenge {
    pub user_code: String,
    pub verification_uri: String,
    pub verification_uri_complete: String,
    pub expires_in: u64,
    pub interval: u64,
}

/// Current authentication status for a registered adapter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteAuthStatus {
    pub adapter_kind: String,
    pub state: RemoteAuthState,
    pub account: Option<RemoteAccountInfo>,
    pub active_challenge: Option<RemoteAuthChallenge>,
    pub detail: Option<String>,
}

/// Query parameters for listing remote agents (characters / bots / assistants).
#[derive(Debug, Clone, Default)]
pub struct RemoteAgentListQuery {
    pub search: Option<String>,
    pub offset: u64,
    pub limit: u64,
}

/// One selectable agent offered by a remote platform.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteAgentSummary {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub avatar_url: Option<String>,
    pub model_name: Option<String>,
}

/// Paginated list of remote agents.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteAgentPage {
    pub items: Vec<RemoteAgentSummary>,
    pub total: u64,
}

/// Query parameters for listing existing remote sessions/conversations.
#[derive(Debug, Clone, Default)]
pub struct RemoteSessionListQuery {
    pub offset: u64,
    pub limit: u64,
}

/// Summary of an existing remote conversation that can be mounted into Meridian.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteSessionSummary {
    pub remote_session_id: String,
    pub title: String,
    pub remote_agent_id: String,
    pub remote_agent_name: String,
    pub message_count: i64,
    pub updated_at_ms: i64,
}

/// Paginated list of existing remote conversations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteSessionPage {
    pub items: Vec<RemoteSessionSummary>,
    pub total: u64,
}

/// Parameters for creating a brand-new remote conversation on the platform.
#[derive(Debug, Clone)]
pub struct RemoteSessionCreateParams {
    pub remote_agent_id: String,
    pub title: Option<String>,
}

/// Created remote conversation descriptor.
#[derive(Debug, Clone)]
pub struct RemoteSessionCreated {
    pub remote_session_id: String,
    pub title: String,
    pub remote_agent_id: String,
    pub remote_agent_name: String,
    pub adapter_state_json: Option<String>,
}

/// Lightweight metadata snapshot used to short-circuit incremental reconciliation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteSessionMeta {
    pub remote_session_id: String,
    pub title: String,
    pub remote_agent_id: String,
    pub remote_agent_name: String,
    pub message_count: i64,
    pub adapter_state_json: Option<String>,
}

/// Tool call confirmation / pause state reported by the remote platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteToolConfirmationState {
    None,
    Pending,
    AwaitingInput,
    Approved,
    Rejected,
}

/// Structured routing hint indicating a tool call must be executed locally by Meridian.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteClientToolRef {
    pub label: String,
    pub original_tool_name: String,
}

/// One tool call inside an assistant turn (either server-executed or client-proxied).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
    pub confirmation_state: RemoteToolConfirmationState,
    pub client_tool_ref: Option<RemoteClientToolRef>,
}

/// Normalized role of a remote message record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteMessageRole {
    User,
    Assistant,
    Tool,
    System,
}

/// One persisted message fetched from the remote platform for incremental reconciliation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteMessageRecord {
    pub remote_message_id: String,
    pub remote_sequence: i64,
    pub role: RemoteMessageRole,
    pub content: String,
    pub reasoning: Option<String>,
    pub tool_calls: Vec<RemoteToolCall>,
    pub tool_call_id: Option<String>,
    pub tool_is_error: Option<bool>,
    pub created_at_ms: i64,
}

/// One local workspace tool definition advertised to a remote platform.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExposedToolSpec {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

/// Result produced after Meridian executes a client-proxied local tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientToolExecutionResult {
    pub tool_call_id: String,
    pub content: String,
    pub is_success: bool,
    pub denied: bool,
}

/// Decision sent back to the remote platform for a server-side confirmation tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteToolConfirmationDecision {
    pub tool_call_id: String,
    pub accept: bool,
    pub reason: Option<String>,
    pub edited_arguments_json: Option<String>,
}

/// Reason a live remote turn reached a terminal state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteTurnFinishReason {
    Stop,
    Length,
    Interrupted,
    Error,
}

/// Normalized close reason reported when the remote connection ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteCloseReason {
    Normal,
    SessionBusy,
    Unauthorized,
    Forbidden(String),
    NotFound,
    Kicked(String),
    RateLimited,
    Transport(String),
}

/// Normalized live events emitted by a [`RemoteAgentConnection`].
#[derive(Debug, Clone)]
pub enum RemoteAgentEvent {
    /// A message was persisted server-side (carries authoritative remote id + sequence).
    MessageAppended {
        request_id: Option<String>,
        record: RemoteMessageRecord,
    },
    ThinkingDelta {
        remote_message_id: String,
        delta: String,
    },
    TextDelta {
        remote_message_id: String,
        delta: String,
    },
    ToolCallDelta {
        remote_message_id: String,
        call_id: String,
        name: Option<String>,
        arguments_delta: Option<String>,
        client_tool_ref: Option<RemoteClientToolRef>,
        confirmation_state: RemoteToolConfirmationState,
    },
    /// One assistant round finished streaming. Authoritative source for
    /// client-side tool execution and confirmation dispatch.
    AssistantRoundComplete {
        remote_message_id: String,
        remote_sequence: Option<i64>,
        content: String,
        reasoning: Option<String>,
        tool_calls: Vec<RemoteToolCall>,
        input_tokens: Option<i32>,
        output_tokens: Option<i32>,
    },
    /// A server-side tool produced its result message.
    ServerToolResult {
        remote_message_id: Option<String>,
        remote_sequence: Option<i64>,
        tool_call_id: String,
        content: String,
        is_error: bool,
    },
    /// Remote conversation title was updated (e.g. auto-titled after turn 1).
    TitleUpdated {
        title: String,
    },
    /// Completion paused waiting for client tool execution, tool confirmation,
    /// or user input (`finish_reason = "tool_calls"`). Not terminal.
    TurnPaused,
    /// Completion reached a terminal state.
    TurnFinished {
        reason: RemoteTurnFinishReason,
        message: Option<String>,
    },
    /// Non-fatal or protocol error frame from the remote server.
    Error {
        code: Option<String>,
        message: String,
    },
    /// Underlying live transport closed.
    ConnectionClosed {
        reason: RemoteCloseReason,
    },
}

/// Bidirectional live session handle owned by [`super::session::RemoteAgentSession`].
#[async_trait]
pub trait RemoteAgentConnection: Send + Sync {
    async fn send_user_message(&self, request_id: &str, content: &str) -> Result<(), String>;

    async fn request_completion(&self, request_id: &str, exposed_tools: &[ExposedToolSpec]) -> Result<(), String>;

    async fn send_tool_result(&self, request_id: &str, result: &ClientToolExecutionResult) -> Result<(), String>;

    async fn send_tool_confirmation(
        &self,
        request_id: &str,
        decision: &RemoteToolConfirmationDecision,
    ) -> Result<(), String>;

    async fn stop_completion(&self, request_id: &str) -> Result<(), String>;

    async fn close(&self) -> Result<(), String>;
}

/// Platform-neutral adapter implemented by each remote hosted agent integration.
#[async_trait]
pub trait RemoteAgentAdapter: Send + Sync {
    fn descriptor(&self) -> RemoteAgentDescriptor;

    /// Maximum safe UTF-8 byte length for a client-proxied tool result text.
    fn max_tool_result_bytes(&self) -> usize {
        60_000
    }

    async fn start_auth(&self, services: &Services) -> Result<RemoteAuthChallenge, String>;

    async fn cancel_auth(&self) -> Result<(), String>;

    async fn auth_status(&self, services: &Services) -> Result<RemoteAuthStatus, String>;

    async fn disconnect(&self, services: &Services) -> Result<(), String>;

    async fn list_agents(&self, services: &Services, query: RemoteAgentListQuery) -> Result<RemoteAgentPage, String>;

    async fn list_sessions(
        &self,
        services: &Services,
        query: RemoteSessionListQuery,
    ) -> Result<RemoteSessionPage, String>;

    async fn create_session(
        &self,
        services: &Services,
        params: RemoteSessionCreateParams,
    ) -> Result<RemoteSessionCreated, String>;

    async fn fetch_session_meta(
        &self,
        services: &Services,
        remote_session_id: &str,
    ) -> Result<RemoteSessionMeta, String>;

    async fn fetch_messages(
        &self,
        services: &Services,
        remote_session_id: &str,
        offset: i64,
        limit: i64,
    ) -> Result<Vec<RemoteMessageRecord>, String>;

    async fn connect(
        &self,
        services: &Services,
        remote_session_id: &str,
        exposed_tools: Vec<ExposedToolSpec>,
    ) -> Result<(Box<dyn RemoteAgentConnection>, mpsc::Receiver<RemoteAgentEvent>), String>;
}
