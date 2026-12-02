//! Platform-neutral Remote Agent Host subsystem.
//!
//! Concrete remote platforms implement [`adapter::RemoteAgentAdapter`] in their
//! own adapter crate and register themselves into [`RemoteAgentRegistry`] at
//! application startup. Nothing in `meridian-core` knows about any concrete
//! remote vendor.

pub mod adapter;
pub mod reconcile;
pub mod registry;
pub mod session;
pub mod workspace_tools;

pub use adapter::{
    ClientToolExecutionResult, ExposedToolSpec, RemoteAccountInfo, RemoteAgentAdapter, RemoteAgentConnection,
    RemoteAgentDescriptor, RemoteAgentEvent, RemoteAgentListQuery, RemoteAgentPage, RemoteAgentSummary,
    RemoteAuthChallenge, RemoteAuthKind, RemoteAuthState, RemoteAuthStatus, RemoteClientToolRef, RemoteCloseReason,
    RemoteMessageRecord, RemoteMessageRole, RemoteSessionCreateParams, RemoteSessionCreated, RemoteSessionListQuery,
    RemoteSessionMeta, RemoteSessionPage, RemoteSessionSummary, RemoteToolCall, RemoteToolConfirmationDecision,
    RemoteToolConfirmationState, RemoteTurnFinishReason,
};
pub use reconcile::{PendingTailState, ReconcileReport, reconcile_conversation};
pub use registry::{OpenRemoteSessionInput, OpenedRemoteSession, RemoteAgentRegistry};
pub use session::{RemoteAgentSession, RemoteSessionHealth};
pub use workspace_tools::{
    WORKSPACE_TOOL_WHITELIST, WorkspaceToolExecution, build_exposed_workspace_tools, execute_workspace_tool,
    is_whitelisted_workspace_tool, truncate_utf8,
};

/// Value written to `conversations.agent_kind` for conversations backed by a
/// registered [`RemoteAgentAdapter`].
pub const AGENT_KIND: &str = "remote_agent";
