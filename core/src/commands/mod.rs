//! Framework-free application command handlers shared by desktop/Android
//! Tauri shells and `meridian-server`.
//!
//! Every handler takes a [`CommandCtx`] (constructible from either
//! [`crate::services::Services`] or a server `UserCell`) and the strict IPC
//! contract types from [`crate::ipc`]. No Tauri, window, or closed-source
//! channel types are referenced anywhere in this module.

pub mod chat;
pub mod composer_draft;
pub mod dream;
pub mod media_gen;
pub mod memory;
pub mod skill;
pub mod sub_agent;
pub mod todo;
pub mod usage;

use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::Mutex;

use crate::agent::CompactCircuitBreaker;
use crate::agent::cache_lifecycle::CacheLifecycleManager;
use crate::agent::dream::DreamScheduler;
use crate::agent::hooks::ToolMixin;
use crate::db::sea::cap::Db;
use crate::events::EventBus;
use crate::mcp::McpRegistry;
use crate::media::MediaRunner;
use crate::provider::models_dev::ModelsDevCatalog;
use crate::redaction::{RedactionEngine, RedactionMappings};
use crate::secrets::SecretsManager;
use crate::services::{Paths, StartTurn};
use crate::state::{AppSubAgentInboxes, ApprovalWaiters};
use crate::tools::ToolRegistry;
use crate::turn::TurnCoordinator;

/// Opaque RAII lease token keeping a multi-tenant host cell pinned against
/// idle eviction while a command or a background job spawned by it runs
/// (for example `server-domain`'s `CellLeaseGuard`).
///
/// NOTE: Because this blanket impl also admits `Arc::new(())`, passing a real
/// lease guard is a host contract verified by real eviction integration tests
/// rather than by the type system alone.
pub trait CellLease: Send + Sync {}
impl<T: Send + Sync + 'static> CellLease for T {}

/// Explicit host capability profile passed into [`CommandCtx`].
///
/// Capabilities describe host platform/security boundaries only — general
/// concurrency guards (turn leases and transaction barriers) are never
/// controlled by capabilities.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandCapabilities {
    /// Whether the host database includes `acp_*` tables (`TableSet::All`).
    pub has_acp_tables: bool,
    /// Whether `McpTransportType::Stdio` servers may be created/connected.
    pub allow_stdio_mcp: bool,
    /// Whether callers may write outputs to caller-supplied host filesystem paths
    /// (e.g. `export_media_generation.destination_path`).
    pub allow_local_file_write: bool,
    /// Whether callers may introduce brand-new host filesystem paths
    /// (e.g. new local draft attachment paths, path uploads, `project.path`).
    pub allow_new_local_file_paths: bool,
    /// Whether `set_composer_draft` may preserve host attachment paths that
    /// were already stored in the existing draft row (cross-device desktop
    /// remote editing without allowing injection of new host paths).
    pub allow_existing_draft_attachments: bool,
    /// Whether `get_composer_draft` may `stat` already-stored draft attachment
    /// paths on the host filesystem.
    pub allow_draft_attachment_stat: bool,
    /// Whether `@` / `!` workspace references are permitted.
    pub allow_workspace_references: bool,
    /// Whether `PreferenceKey::is_server_owned()` keys may be read/written.
    pub allow_server_owned_preferences: bool,
}

impl CommandCapabilities {
    /// Local desktop Tauri WebView caller.
    pub const fn desktop() -> Self {
        Self {
            has_acp_tables: true,
            allow_stdio_mcp: true,
            allow_local_file_write: true,
            allow_new_local_file_paths: true,
            allow_existing_draft_attachments: true,
            allow_draft_attachment_stat: true,
            allow_workspace_references: true,
            allow_server_owned_preferences: true,
        }
    }

    /// Remote mobile/browser client talking to a desktop host over
    /// `remote/dispatch.rs`.
    ///
    /// Preserves cross-device draft editing (reading and keeping already-stored
    /// desktop attachment references) while refusing caller-chosen host disk
    /// writes, brand-new host attachment paths, and server-owned preferences.
    pub const fn desktop_remote() -> Self {
        Self {
            has_acp_tables: true,
            allow_stdio_mcp: false,
            allow_local_file_write: false,
            allow_new_local_file_paths: false,
            allow_existing_draft_attachments: true,
            allow_draft_attachment_stat: true,
            allow_workspace_references: true,
            allow_server_owned_preferences: false,
        }
    }

    /// Standalone Android host.
    pub const fn android() -> Self {
        Self {
            has_acp_tables: true,
            allow_stdio_mcp: false,
            allow_local_file_write: true,
            allow_new_local_file_paths: true,
            allow_existing_draft_attachments: true,
            allow_draft_attachment_stat: true,
            allow_workspace_references: false,
            allow_server_owned_preferences: true,
        }
    }

    /// Multi-tenant `meridian-server` member operating inside an isolated
    /// `UserCell` (`TableSet::Server`, zero host filesystem access).
    pub const fn server_member() -> Self {
        Self {
            has_acp_tables: false,
            allow_stdio_mcp: false,
            allow_local_file_write: false,
            allow_new_local_file_paths: false,
            allow_existing_draft_attachments: false,
            allow_draft_attachment_stat: false,
            allow_workspace_references: false,
            allow_server_owned_preferences: false,
        }
    }

    /// Multi-tenant `meridian-server` operator operating inside a per-user
    /// `UserCell` (host-level admin actions live on dedicated control-plane
    /// endpoints rather than per-cell commands).
    pub const fn server_operator() -> Self {
        Self {
            has_acp_tables: false,
            allow_stdio_mcp: false,
            allow_local_file_write: false,
            allow_new_local_file_paths: false,
            allow_existing_draft_attachments: false,
            allow_draft_attachment_stat: false,
            allow_workspace_references: false,
            allow_server_owned_preferences: false,
        }
    }
}

/// Shared execution context for framework-free commands in `meridian_core::commands`.
///
/// Every non-`Clone` runtime state holder (`ApprovalWaiters`,
/// `AppSubAgentInboxes`, `RedactionMappings`, `compact_breakers`,
/// `plugin_mixins`) is shared via an outer `Arc<...>` so cloning `CommandCtx`
/// into background tasks always observes the exact same underlying locks.
#[derive(Clone)]
pub struct CommandCtx {
    pub db: Db,
    pub secrets: Arc<SecretsManager>,
    pub events: EventBus,
    pub tools: Arc<ToolRegistry>,
    pub mcp: Arc<McpRegistry>,
    pub turns: Arc<TurnCoordinator>,
    pub approvals: Arc<ApprovalWaiters>,
    pub sub_agent_inboxes: Arc<AppSubAgentInboxes>,
    pub compact_breakers: Arc<Mutex<HashMap<String, Arc<CompactCircuitBreaker>>>>,
    pub cache_lifecycle: Arc<CacheLifecycleManager>,
    pub dream: Arc<DreamScheduler>,
    pub media_runner: Arc<MediaRunner>,
    pub redaction: Arc<RedactionEngine>,
    pub redaction_mappings: Arc<RedactionMappings>,
    pub models_dev: Option<Arc<ModelsDevCatalog>>,
    pub plugin_mixins: Arc<std::sync::RwLock<Vec<Arc<dyn ToolMixin>>>>,
    pub paths: Paths,
    pub turn_starter: Option<Arc<dyn StartTurn>>,
    pub capabilities: CommandCapabilities,
    pub cell_lease: Option<Arc<dyn CellLease>>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::hooks::ToolMixin;
    use crate::services::bare_services;

    struct DummyMixin;

    #[async_trait::async_trait]
    impl ToolMixin for DummyMixin {
        fn id(&self) -> &'static str {
            "dummy"
        }

        fn owned_names(&self) -> Vec<String> {
            vec!["dummy_tool".into()]
        }

        fn declarations(
            &self,
            _ctx: &crate::agent::hooks::MixinResolveContext<'_>,
        ) -> Vec<crate::agent::hooks::DeclaredTool> {
            Vec::new()
        }

        async fn execute_rich(
            &self,
            _name: &str,
            _args: serde_json::Value,
            _ctx: &crate::tools::ToolContext,
        ) -> Result<crate::tools::ToolOutput, String> {
            Ok(crate::tools::ToolOutput::text("ok".to_string()))
        }
    }

    #[tokio::test]
    async fn command_ctx_shares_exact_arc_identity_for_all_shared_runtime_holders() {
        let tmp = tempfile::tempdir().unwrap();
        let services = bare_services(tmp.path()).await;
        let ctx = services.command_ctx(CommandCapabilities::desktop());
        let cloned = ctx.clone();

        // Pointer identity across Services -> CommandCtx -> CommandCtx::clone.
        assert!(Arc::ptr_eq(&services.approvals, &ctx.approvals));
        assert!(Arc::ptr_eq(&ctx.approvals, &cloned.approvals));
        assert!(Arc::ptr_eq(&services.sub_agent_inboxes, &ctx.sub_agent_inboxes));
        assert!(Arc::ptr_eq(&ctx.sub_agent_inboxes, &cloned.sub_agent_inboxes));
        assert!(Arc::ptr_eq(&services.redaction_mappings, &ctx.redaction_mappings));
        assert!(Arc::ptr_eq(&ctx.redaction_mappings, &cloned.redaction_mappings));
        assert!(Arc::ptr_eq(&services.compact_breakers, &ctx.compact_breakers));
        assert!(Arc::ptr_eq(&ctx.compact_breakers, &cloned.compact_breakers));
        assert!(Arc::ptr_eq(&services.plugin_mixins, &ctx.plugin_mixins));
        assert!(Arc::ptr_eq(&ctx.plugin_mixins, &cloned.plugin_mixins));

        // Observable cross-handle mutation: open inbox on Services, steer via CommandCtx.
        let inbox = services.sub_agent_inboxes.open("sub-conv-1");
        sub_agent::send_conversation_steer(
            &cloned,
            crate::ipc::sub_agent::ConversationSteerRequest {
                conversation_id: "sub-conv-1".into(),
                text: "check tests".into(),
            },
        )
        .expect("steer must reach inbox opened on Services");
        let drained = crate::agent::engine::Steering::drain(inbox.as_ref()).await;
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].text, "check tests");

        // Observable cross-handle mutation on approvals.
        let (tx, _rx) = tokio::sync::oneshot::channel();
        services.approvals.lock().insert(
            "appr-shared".into(),
            crate::state::PendingApproval {
                conversation_id: "c1".into(),
                turn_id: "t1".into(),
                assistant_message_id: "m1".into(),
                provider_call_id: "call-1".into(),
                tool_name: "run_command".into(),
                arguments: "{}".into(),
                retry: None,
                acp_escalation: None,
                asked_at: 1,
                bubble: None,
                expires_at: None,
                sender: tx,
            },
        );
        assert!(cloned.approvals.claim("appr-shared").is_some());
        assert!(services.approvals.lock().is_empty());

        // Observable cross-handle mutation on compact_breakers and plugin_mixins.
        services
            .compact_breakers
            .lock()
            .await
            .insert("c1".into(), Arc::new(CompactCircuitBreaker::new()));
        assert!(cloned.compact_breakers.lock().await.contains_key("c1"));

        services.register_plugin_mixin(Arc::new(DummyMixin));
        assert_eq!(cloned.plugin_mixins.read().unwrap().len(), 1);

        // Observable cross-handle mutation on redaction_mappings (use an enabled engine since bare_services disables redaction).
        let engine = crate::redaction::RedactionEngine::new();
        let mut msgs = vec![crate::provider::ChatMessage::user("mail user@example.com")];
        engine.scrub_for_conversation(&mut msgs, None, "c1", &services.redaction_mappings);
        assert!(!msgs[0].content.contains("user@example.com"));
        let restored = cloned.redaction_mappings.restore_in_text("c1", &msgs[0].content);
        assert_eq!(restored.as_ref(), "mail user@example.com");
    }
}
