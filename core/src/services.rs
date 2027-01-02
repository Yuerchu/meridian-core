//! Everything long-lived, in one value.
//!
//! These used to be a dozen newtypes registered with Tauri one at a time and
//! fetched back with `app.state::<AppDb>()`, which made `AppHandle` the way to
//! reach the database — and so made the database unreachable without a window.
//! The handle is a service locator here and nothing more, so replacing it with
//! the services themselves costs nothing and is what lets a turn run under a
//! socket, a chat bot, or a test.
//!
//! Cloning is cheap and expected: the struct is one `Arc`, so a spawned task
//! takes a clone rather than borrowing, and nothing needs a lifetime.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use tokio::sync::Mutex;

use crate::agent::CompactCircuitBreaker;
use crate::db::sea::cap::Db;
use crate::events::EventBus;
use crate::mcp;
use crate::secrets::SecretsManager;
use crate::sleep_inhibitor::AppSleepInhibitor;
use crate::state::{AppSubAgentInboxes, ApprovalWaiters, PlanReviewWaiters, VoiceState};
use crate::tools;
use crate::turn::TurnCoordinator;

/// The directories the app owns, resolved once.
///
/// Only the shell can answer where these are — on Android it is a path no
/// constant could name — so they are resolved at startup and carried, rather
/// than each caller asking the framework again.
#[derive(Clone)]
pub struct Paths {
    pub data_dir: PathBuf,
    /// App-private, unlike project instructions, so it stays usable on Android
    /// without a SAF grant.
    pub skills_root: PathBuf,
}

#[derive(Clone)]
pub struct Services(Arc<ServicesInner>);

pub struct ServicesInner {
    /// The same database through SeaORM, open beside the Diesel pool while
    /// modules move over one transaction root at a time. Nothing reaches the
    /// database through it yet.
    pub db: Db,
    pub secrets: Arc<SecretsManager>,
    pub tools: Arc<tools::ToolRegistry>,
    /// No outer mutex: the registry locks internally and never across I/O.
    /// Holding one here is what let a single slow MCP call stop every
    /// conversation in the app from assembling its tool set.
    pub mcp: Arc<mcp::McpRegistry>,
    /// Who currently holds each conversation. One table for every writer,
    /// desktop and OneBot alike: `start_onebot` rebuilds the OneBot server's
    /// whole shared state, and an occupancy table that reset when QQ restarted
    /// would hand out a conversation a desktop turn was still writing.
    pub turns: Arc<TurnCoordinator>,
    pub approvals: Arc<ApprovalWaiters>,
    pub plan_reviews: PlanReviewWaiters,
    pub sub_agent_inboxes: Arc<AppSubAgentInboxes>,
    pub compact_breakers: Arc<Mutex<HashMap<String, Arc<CompactCircuitBreaker>>>>,
    /// Conversation-level idle prompt cache lifecycle timers (warm / expiry
    /// forked compaction), shared across Desktop and OneBot runners.
    pub cache_lifecycle: Arc<crate::agent::cache_lifecycle::CacheLifecycleManager>,
    pub voice: VoiceState,
    pub sleep: AppSleepInhibitor,
    pub events: EventBus,
    /// Where a balance or usage alert comes out, beyond the configured webhook
    /// endpoints.
    ///
    /// Here rather than on the watcher for the reason `corpus` is here rather
    /// than in OneBot's `SharedState`: `start_onebot` rebuilds that whole
    /// value, and a registry rebuilt with it would lose whichever sinks were
    /// registered by anything else. What registers is an outlet that only
    /// exists while something is running, so it unregisters too.
    pub alert_sinks: crate::notify::AlertSinks,
    /// The last models.dev document, and where the price timer keeps it. See
    /// [`crate::provider::models_dev`].
    ///
    /// Held here rather than on the timer so a save can fill one model's
    /// prices straight away instead of waiting up to a day for the next pass.
    pub models_dev: Arc<crate::provider::models_dev::ModelsDevCatalog>,
    pub paths: Paths,
    /// Crash-safe app-private `plan.md` materialisation shared by every runner.
    /// The shared value owns the per-document locks; constructing one per turn
    /// would only serialize each turn with itself.
    pub plan_files: Arc<crate::plan_files::PlanFileStore>,
    /// Hosted coding-agent sessions. Absent on Android, where a session — a
    /// child process — cannot exist.
    #[cfg(not(target_os = "android"))]
    pub acp: Arc<crate::acp::AcpRegistry>,
    /// Platform-neutral remote hosted agent adapters and live sessions.
    pub remote_agents: Arc<crate::remote_agent::RemoteAgentRegistry>,
    /// Background commands this process is running. See [`crate::background`].
    #[cfg(not(target_os = "android"))]
    pub background_tasks: Arc<crate::background::BackgroundTasks>,
    /// Project-scoped lease mutex locks shared by concurrent Kanban cards.
    #[cfg(not(target_os = "android"))]
    pub board_locks: Arc<crate::board_locks::BoardLocks>,
    /// Native Kanban multi-agent review & wakeup coordinator.
    #[cfg(not(target_os = "android"))]
    pub board_collab: std::sync::OnceLock<Arc<crate::board_collab::BoardCoordinator>>,
    /// Where a conversation's commands run, when that is not this machine.
    ///
    /// Held here because a container outlives every command that enters it and
    /// has to be findable again — `sandbox::execute` is a function taking
    /// parameters and has nowhere to keep one. Built at startup whether or not
    /// anybody has turned it on: constructing it costs nothing and reaches no
    /// daemon, and having it absent until first use would make "is Docker
    /// available" a question asked in the middle of a turn.
    #[cfg(not(target_os = "android"))]
    pub containers: Arc<crate::container::DockerConnector>,
    /// Per-path locks for the shadow file journal.
    ///
    /// Lives here rather than on a `JournalCtx` because two independent
    /// desktop turns writing the same file must serialise. A table per turn
    /// made that guarantee only hold between a parent and its sub-agent.
    /// Gitignore matchers stay on the `JournalCtx`: a process-wide cache
    /// cannot see an external `.gitignore` rewrite and would keep
    /// snapshotting secrets until restart.
    pub journal_shared: Arc<crate::journal::capture::JournalShared>,
    pub media_runner: Arc<crate::media::MediaRunner>,
    pub redaction: Arc<crate::redaction::RedactionEngine>,
    pub redaction_mappings: Arc<crate::redaction::RedactionMappings>,
    /// Type-erased extension bag for external servers and plugins (e.g. voice
    /// corpus coordinators, channel adapters, custom registries) without
    /// coupling `meridian-core` to platform-specific types.
    pub extensions: Arc<crate::agent::hooks::ServicesExtensions>,
    /// Global [`ToolMixin`](crate::agent::hooks::ToolMixin) plugins registered
    /// at startup or dynamically by the host.
    pub plugin_mixins: Arc<std::sync::RwLock<Vec<Arc<dyn crate::agent::hooks::ToolMixin>>>>,
    /// Global [`TurnHooks`](crate::agent::hooks::TurnHooks) observers notified
    /// across turns (media delivery, telemetry, Auto-Dream accounting).
    pub turn_hooks: std::sync::RwLock<Vec<Arc<dyn crate::agent::hooks::TurnHooks>>>,
    /// Shared Auto-Dream memory consolidation coordinator (owns per-scope locks).
    pub dream: Arc<crate::agent::dream::DreamScheduler>,
    /// How to start an ordinary turn, once the shell has said.
    ///
    /// The one direction that has to cross the line the other way. Running a
    /// turn is `commands::chat`, which is a Tauri command and lives above it;
    /// the prompt queue is below and has to be able to start one. Moving
    /// `commands/` down would be the other answer and is a much larger change
    /// for a single call — see the architecture note on why that stays where it
    /// is until something without a window needs to serve commands.
    ///
    /// A `OnceLock` because it is registered once at startup and read for the
    /// life of the process, and because leaving it unset has to be safe: a
    /// build with no desktop runner simply never delivers a follow-up.
    pub turn_starter: std::sync::OnceLock<Arc<dyn StartTurn>>,
}

/// Starting an ordinary turn, from something that is not a window.
///
/// Deliberately narrow. Everything a composer would decide — which model, which
/// mode, how much thinking — is left out, because a queued message was typed
/// without any of that in front of it and the conversation's own configuration
/// is the answer it was written under.
#[async_trait::async_trait]
pub trait StartTurn: Send + Sync {
    /// Run one turn to completion, with `queued` as the message.
    ///
    /// The queue item's id travels with it so the runner can spend it in the
    /// same transaction that writes its row — the rule the whole ledger rests
    /// on, and one only the runner is in a position to keep.
    async fn start(
        &self,
        conversation_id: &str,
        queued: &crate::db::entity::queued_prompt::Model,
    ) -> Result<(), String>;

    /// Run one turn with nothing typed, to tell the model a background task
    /// ended. The notices are claimed inside the turn, in the transaction
    /// that writes them — see `crate::background::claim_notices`.
    async fn start_unprompted(&self, conversation_id: &str) -> Result<(), String>;
}

impl Services {
    pub fn new(inner: ServicesInner) -> Self {
        Services(Arc::new(inner))
    }

    pub fn register_plugin_mixin(&self, mixin: Arc<dyn crate::agent::hooks::ToolMixin>) {
        self.plugin_mixins
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .push(mixin);
    }

    pub fn snapshot_plugin_mixins(&self) -> Vec<Arc<dyn crate::agent::hooks::ToolMixin>> {
        self.plugin_mixins.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn register_turn_hook(&self, hook: Arc<dyn crate::agent::hooks::TurnHooks>) {
        self.turn_hooks.write().unwrap_or_else(|e| e.into_inner()).push(hook);
    }

    pub fn snapshot_turn_hooks(&self) -> Vec<Arc<dyn crate::agent::hooks::TurnHooks>> {
        self.turn_hooks.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Build a [`crate::commands::CommandCtx`] sharing every live runtime
    /// state handle via `Arc::clone` (never creating independent copies).
    pub fn command_ctx(&self, capabilities: crate::commands::CommandCapabilities) -> crate::commands::CommandCtx {
        crate::commands::CommandCtx {
            db: self.db.clone(),
            secrets: Arc::clone(&self.secrets),
            events: self.events.clone(),
            tools: Arc::clone(&self.tools),
            mcp: Arc::clone(&self.mcp),
            turns: Arc::clone(&self.turns),
            approvals: Arc::clone(&self.approvals),
            sub_agent_inboxes: Arc::clone(&self.sub_agent_inboxes),
            compact_breakers: Arc::clone(&self.compact_breakers),
            cache_lifecycle: Arc::clone(&self.cache_lifecycle),
            dream: Arc::clone(&self.dream),
            media_runner: Arc::clone(&self.media_runner),
            redaction: Arc::clone(&self.redaction),
            redaction_mappings: Arc::clone(&self.redaction_mappings),
            models_dev: Some(Arc::clone(&self.models_dev)),
            plugin_mixins: Arc::clone(&self.plugin_mixins),
            paths: self.paths.clone(),
            turn_starter: self.turn_starter.get().cloned(),
            capabilities,
            cell_lease: None,
        }
    }
}

/// So a caller writes `services.db` rather than `services.inner().db`. The
/// fields are the interface; the `Arc` is an implementation detail of how they
/// are shared.
impl std::ops::Deref for Services {
    type Target = ServicesInner;

    fn deref(&self) -> &ServicesInner {
        &self.0
    }
}

/// A `Services` with nothing running behind it.
///
/// Every part of it is lazy — the secrets manager does not reach the keyring
/// until asked, the MCP registry has no servers, the sleep inhibitor nothing to
/// inhibit — so this costs one database file in `dir`, migrated, and open
/// through the production pool, so concurrent tasks get connections of their
/// own as they would in the app.
///
/// It lived in `acp::session`'s tests while that was the only module driving
/// these directly, with a note saying the second caller should move it here.
/// `acp::bridge` is the second caller.
#[cfg(any(test, feature = "test-support"))]
pub async fn bare_services(dir: &std::path::Path) -> Services {
    let sea = crate::db::sea::file_test_db(dir).await;
    let secrets = Arc::new(crate::secrets::SecretsManager::new_with_keyring_store(
        dir.to_path_buf(),
        Arc::new(crate::keyring::test_support::MockKeyringStore::new()),
    ));
    let events = EventBus::new();
    let media_runner = Arc::new(crate::media::MediaRunner::new(
        sea.clone(),
        secrets.clone(),
        events.clone(),
        dir,
    ));
    let tools = Arc::new(tools::ToolRegistry::new(
        dir.join("skills"),
        dir.join("logs"),
        Arc::new(crate::redaction::RedactionEngine::disabled()),
    ));
    tools.attach_media_runner(media_runner.clone());
    let dream = Arc::new(crate::agent::dream::DreamScheduler::new(sea.clone(), secrets.clone()));
    let services = Services::new(ServicesInner {
        db: sea,
        secrets,
        tools,
        mcp: mcp::McpRegistry::new(),
        turns: Arc::new(TurnCoordinator::new()),
        approvals: Arc::new(ApprovalWaiters::new()),
        plan_reviews: PlanReviewWaiters::new(),
        sub_agent_inboxes: Arc::new(AppSubAgentInboxes::default()),
        compact_breakers: Arc::new(Mutex::new(HashMap::new())),
        cache_lifecycle: Arc::new(crate::agent::cache_lifecycle::CacheLifecycleManager::new()),
        voice: VoiceState::new(),
        sleep: AppSleepInhibitor::new(),
        events,
        alert_sinks: crate::notify::AlertSinks::new(),
        models_dev: Arc::new(crate::provider::models_dev::ModelsDevCatalog::new()),
        paths: Paths {
            data_dir: dir.to_path_buf(),
            skills_root: dir.join("skills"),
        },
        plan_files: Arc::new(crate::plan_files::PlanFileStore::new(dir)),
        #[cfg(not(target_os = "android"))]
        acp: crate::acp::AcpRegistry::new(),
        remote_agents: crate::remote_agent::RemoteAgentRegistry::new(),
        #[cfg(not(target_os = "android"))]
        background_tasks: crate::background::BackgroundTasks::new(),
        #[cfg(not(target_os = "android"))]
        board_locks: crate::board_locks::BoardLocks::new(),
        #[cfg(not(target_os = "android"))]
        board_collab: std::sync::OnceLock::new(),
        #[cfg(not(target_os = "android"))]
        containers: crate::container::DockerConnector::new(Default::default()),
        turn_starter: std::sync::OnceLock::new(),
        journal_shared: crate::journal::capture::JournalShared::new(),
        media_runner,
        redaction: Arc::new(crate::redaction::RedactionEngine::disabled()),
        redaction_mappings: Arc::new(crate::redaction::RedactionMappings::new()),
        extensions: Arc::new(crate::agent::hooks::ServicesExtensions::new()),
        plugin_mixins: Arc::new(std::sync::RwLock::new(Vec::new())),
        turn_hooks: std::sync::RwLock::new(Vec::new()),
        dream,
    });
    #[cfg(not(target_os = "android"))]
    {
        let coord = crate::board_collab::BoardCoordinator::new(services.clone());
        let _ = services.board_collab.set(coord.clone());
        services.tools.attach_board_coordinator(coord);
    }
    services
}
