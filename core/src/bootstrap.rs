//! Bringing the app up, given somewhere to put it.
//!
//! Everything here used to live in Tauri's `setup` closure, where it was mixed
//! with tray icons and window handles. The two have nothing to do with each
//! other: opening the database, running migrations and seeding built-ins are the
//! same work whether a window follows or not. What the shell still owns is the
//! one thing only it can answer — where `data_dir` is — so that arrives as an
//! argument and everything downstream is framework-free.
//!
//! A malformed first-party startup preference is returned to the shell so the
//! app can report the exact contract error instead of booting with a guessed
//! default. Lower-level failures that make the database unusable still panic.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use tokio::sync::Mutex;

use crate::agent::provider_secret_name;
use crate::db::entity::assistant::{self as assistant_entity, AssistantChangeset};
use crate::db::entity::provider as provider_entity;
use crate::db::sea::DbErr;
use crate::db::types::SqlBool;
use crate::events::EventBus;
use crate::provider::registry::{ApiFormat, CredentialKind, ProviderType, TransportProfile};
use crate::secrets::{SecretName, SecretScope, SecretsManager, VaultSlotKdfKind};
use crate::services::{Paths, Services, ServicesInner};
use crate::sleep_inhibitor::AppSleepInhibitor;
use crate::state::{AppSubAgentInboxes, ApprovalWaiters, PlanReviewWaiters, VoiceState};
use crate::util::now_ms;
use crate::{agent, db, mcp, tools, turn};

type ExtensionInitializer = Box<dyn FnOnce(&crate::agent::hooks::ServicesExtensions) + Send>;

/// Builder for composing [`Services`] with custom extensions, global plugin
/// mixins, and lifecycle turn hooks before external servers or desktop shells
/// start handling traffic.
pub struct ServicesBuilder {
    data_dir: PathBuf,
    events: EventBus,
    secrets: Option<Arc<SecretsManager>>,
    extensions: Vec<ExtensionInitializer>,
    plugin_mixins: Vec<Arc<dyn crate::agent::hooks::ToolMixin>>,
    turn_hooks: Vec<Arc<dyn crate::agent::hooks::TurnHooks>>,
}

impl ServicesBuilder {
    pub fn new(data_dir: PathBuf, events: EventBus) -> Self {
        Self {
            data_dir,
            events,
            secrets: None,
            extensions: Vec::new(),
            plugin_mixins: Vec::new(),
            turn_hooks: Vec::new(),
        }
    }

    pub fn with_secrets(mut self, secrets: Arc<SecretsManager>) -> Self {
        self.secrets = Some(secrets);
        self
    }

    pub fn with_extension<T: Send + Sync + 'static>(mut self, value: Arc<T>) -> Self {
        self.extensions.push(Box::new(move |bag| bag.insert(value)));
        self
    }

    pub fn with_plugin_mixin(mut self, mixin: Arc<dyn crate::agent::hooks::ToolMixin>) -> Self {
        self.plugin_mixins.push(mixin);
        self
    }

    pub fn with_turn_hook(mut self, hook: Arc<dyn crate::agent::hooks::TurnHooks>) -> Self {
        self.turn_hooks.push(hook);
        self
    }

    pub async fn build(self) -> Result<Services, String> {
        let secrets = self
            .secrets
            .unwrap_or_else(|| Arc::new(SecretsManager::new(self.data_dir.clone())));
        let services = bootstrap_with_secrets(self.data_dir, self.events, secrets).await?;
        for register in self.extensions {
            register(&services.extensions);
        }
        for mixin in self.plugin_mixins {
            services.register_plugin_mixin(mixin);
        }
        for hook in self.turn_hooks {
            services.register_turn_hook(hook);
        }
        Ok(services)
    }
}

/// Startup pre-flight result telling the shell whether it can silently
/// bootstrap, must show the Passphrase Lock Screen, or must enter Safe Mode
/// Recovery without panicking.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VaultStartupProbe {
    /// Silent OS keyring startup (fresh install, legacy plaintext migration, or
    /// encrypted DB with an `os-keyring` slot and `lock_on_startup == false`).
    AutoUnlock,
    /// Encrypted DB protected by a `PassphraseScrypt` and/or `PlatformBiometric`
    /// slot — boot directly into the Lock Screen without touching the OS keyring
    /// or opening `meridian.db`.
    LockedInteractive { has_passphrase: bool, has_biometric: bool },
    /// Encrypted DB cannot be opened automatically (missing/corrupted
    /// `local.vault`, unknown/empty key slots, or broken metadata) — boot into
    /// GUI Safe Mode so the user can recover with their Recovery Key.
    NeedsRecovery { reason: String },
}

/// Inspect `{data_dir}` on disk before running [`bootstrap`] so the Tauri shell
/// can decide whether to boot unlocked, locked, or in GUI Safe Mode without
/// blocking `setup()` or panicking.
pub fn probe_vault_startup(data_dir: &std::path::Path) -> VaultStartupProbe {
    let db_path = data_dir.join("meridian.db");
    if let Err(err) = db::sea::cipher::recover_interrupted_migration(&db_path) {
        return VaultStartupProbe::NeedsRecovery {
            reason: format!("could not recover interrupted encryption migration: {err}"),
        };
    }
    let db_state = match db::sea::cipher::inspect_db_file(&db_path) {
        Ok(state) => state,
        Err(err) => {
            return VaultStartupProbe::NeedsRecovery {
                reason: format!("could not inspect database file: {err}"),
            };
        }
    };
    if db_state != db::sea::cipher::DbFileState::Encrypted {
        return VaultStartupProbe::AutoUnlock;
    }

    let slots = match crate::secrets::inspect_vault_slots_on_disk(data_dir) {
        Ok(slots) => slots,
        Err(err) => {
            return VaultStartupProbe::NeedsRecovery {
                reason: format!("could not read local.vault metadata: {err}"),
            };
        }
    };
    if slots.is_empty() {
        return VaultStartupProbe::NeedsRecovery {
            reason: "meridian.db is encrypted, but local.vault is missing or has no key slots.".into(),
        };
    }

    let has_passphrase = slots.iter().any(|s| s.kdf_kind == VaultSlotKdfKind::PassphraseScrypt);
    let has_biometric = slots.iter().any(|s| s.kdf_kind.is_biometric());
    let has_keyring = slots.iter().any(|s| s.kdf_kind == VaultSlotKdfKind::KeyringHkdfSha256);

    let lock_policy = crate::secrets::vault_state::read_vault_state(data_dir)
        .ok()
        .flatten()
        .map(|s| s.lock_policy)
        .unwrap_or_default();

    if (has_passphrase || has_biometric) && (!has_keyring || lock_policy.lock_on_startup) {
        return VaultStartupProbe::LockedInteractive {
            has_passphrase,
            has_biometric,
        };
    }
    if has_keyring {
        return VaultStartupProbe::AutoUnlock;
    }
    VaultStartupProbe::NeedsRecovery {
        reason: "local.vault has no supported unlock slot.".into(),
    }
}

/// Open everything the app runs on, in the order it has to happen.
///
/// The secrets manager is the OS keychain one, which is right wherever there is
/// a login session to hold it. [`bootstrap_with_secrets`] is the same startup
/// for a machine that has none.
pub async fn bootstrap(data_dir: PathBuf, events: EventBus) -> Result<Services, String> {
    let secrets = Arc::new(SecretsManager::new(data_dir.clone()));
    bootstrap_with_secrets(data_dir, events, secrets).await
}

/// The same startup, told where the secrets come from.
///
/// One parameter rather than a second copy of this function: every line below
/// is the same work whether or not a window follows, and a headless build that
/// forked it would drift — the migrations, the seeds and the skill index are
/// exactly the things that must not differ between the two.
///
/// What differs is only where the secrets-file passphrase comes from, and only
/// because a server has no keychain to keep it in. See
/// [`crate::keyring::SuppliedPassphraseStore`].
///
/// Async because the SeaORM pool opens asynchronously; the Diesel work below is
/// still blocking, which is fine for the one call that happens before anything
/// else is running. Core never blocks on a future itself: the shell and
/// meridiand each cross from sync to async once, at their own top.
pub async fn bootstrap_with_secrets(
    data_dir: PathBuf,
    events: EventBus,
    mgr: Arc<SecretsManager>,
) -> Result<Services, String> {
    std::fs::create_dir_all(&data_dir).expect("failed to create app data dir");
    crate::logging::attach_file_sink(&data_dir);

    // Skills live in app-private storage, so unlike project instructions
    // this path stays usable on Android without a SAF grant.
    let skills_root = data_dir.join("skills");
    std::fs::create_dir_all(&skills_root).expect("failed to create skills dir");

    let db_path = data_dir.join("meridian.db");
    // Default at-rest encryption (#57):
    // - Recover any interrupted plaintext -> SQLCipher swap before touching the file.
    // - Fresh install: ensure Master DEK exists in `local.vault` and create encrypted DB.
    // - Existing plaintext install: safely migrate via `sqlcipher_export` + integrity/row
    //   verification + atomic `.pre-encrypt.bak` swap, never mutating in place.
    // - Existing encrypted install: unwrap Master DEK from `local.vault` and open keyed.
    let recovery_action = db::sea::cipher::recover_interrupted_migration(&db_path)?;
    let db_file_state = db::sea::cipher::inspect_db_file(&db_path)
        .map_err(|error| format!("could not inspect the database file: {error}"))?;
    let dek = match db_file_state {
        db::sea::cipher::DbFileState::Encrypted => mgr
            .read_vault_dek()
            .await
            .map_err(|error| {
                format!(
                    "could not unlock the encrypted database vault: {error}. \
                     If the OS keystore was reset or this data directory moved from another machine, \
                     run `meridian --vault repair-slots` (or `meridian-recover`) with your Recovery Key."
                )
            })?
            .ok_or_else(|| {
                "meridian.db is encrypted, but local.vault is missing. \
                 Run `meridian --vault repair-slots` (or `meridian-recover`) with your Recovery Key to recover."
                    .to_string()
            })?,
        db::sea::cipher::DbFileState::Missing | db::sea::cipher::DbFileState::Plaintext => {
            let outcome = mgr.ensure_vault_dek().await.map_err(|error| {
                format!(
                    "could not initialize the encrypted database vault: {error}. \
                     Meridian refuses to silently fall back to an unencrypted database."
                )
            })?;
            outcome.dek
        }
    };
    let db_key = db::sea::cipher::DbKey::from_master_dek(&dek)?;
    if db_file_state == db::sea::cipher::DbFileState::Plaintext {
        tracing::info!("migrating existing plaintext meridian.db to SQLCipher encryption");
        match db::sea::cipher::migrate_plaintext_to_encrypted(&db_path, &db_key).await? {
            db::sea::cipher::EncryptionMigrationOutcome::AlreadyEncrypted => {}
            db::sea::cipher::EncryptionMigrationOutcome::Migrated(report) => {
                tracing::info!(
                    tables = report.tables_verified,
                    rows = report.total_rows_verified,
                    source_bytes = report.source_bytes,
                    encrypted_bytes = report.encrypted_bytes,
                    "migrated meridian.db to SQLCipher encryption"
                );
            }
        }
    }
    if recovery_action == db::sea::cipher::MigrationRecoveryAction::KeptEncryptedWithStaleBackup {
        let _ = db::sea::cipher::cleanup_stale_backup_if_verified(&db_path, &db_key).await?;
    }

    // Persist non-secret vault metadata (preserving prior Recovery Key backup timestamp and lock policy).
    let fingerprint = crate::secrets::recovery::dek_fingerprint(&dek);
    let existing_state = crate::secrets::vault_state::read_vault_state(&data_dir).ok().flatten();
    let backed_up_at = existing_state
        .as_ref()
        .filter(|s| s.dek_fingerprint == fingerprint)
        .and_then(|s| s.recovery_key_backed_up_at);
    let mut lock_policy = existing_state.map(|s| s.lock_policy).unwrap_or_default();
    if let Ok(slots) = mgr.list_vault_slots().await {
        let has_passphrase = slots.iter().any(|s| s.kdf_kind == VaultSlotKdfKind::PassphraseScrypt);
        lock_policy.passphrase_enabled = has_passphrase;
        if !has_passphrase {
            lock_policy.lock_on_startup = false;
        }
    }
    let next_state = crate::secrets::vault_state::VaultStateMetadata::new_encrypted_with_policy(
        fingerprint,
        backed_up_at,
        lock_policy,
    );
    if let Err(error) = crate::secrets::vault_state::write_vault_state(&data_dir, &next_state) {
        tracing::warn!(error = %error, "could not persist vault-state.json");
    }

    // The schema first, on a connection of its own: a database Diesel migrated
    // is bridged to the SeaORM baseline, a new one is built from it. Nothing
    // below opens the file before this has returned.
    let ledger = db::sea::bridge::migrate_file_with_key(&db_path, Some(&db_key))
        .await
        .map_err(|error| format!("could not migrate the database: {error}"))?;
    if let db::sea::bridge::Ledger::Diesel { applied } = ledger {
        tracing::info!(
            diesel_migrations = applied,
            "bridged the database to the SeaORM baseline"
        );
    }
    let plan_files = Arc::new(crate::plan_files::PlanFileStore::new(&data_dir));
    let sea = db::sea::open_with_key(&db_path, Some(&db_key))
        .await
        .map_err(|error| format!("could not open the database through SeaORM: {error}"))?;
    drop(db_key);
    drop(dek);
    sea.write(async |tx| db::sea::ops::notification::scrub_legacy_webhook_errors(tx).await)
        .await
        .map_err(|_| "could not scrub legacy webhook status".to_string())?;
    startup_recovery(&sea, &plan_files).await;
    // The preference lives in the database, so the first few lines above
    // are recorded at the default level.
    crate::logging::apply_saved_level(&sea).await?;

    // Create default assistant on first run
    let seeded = sea
        .write(async |tx| {
            if db::sea::ops::assistant::get_default(tx).await?.is_some() {
                return Ok(());
            }
            let now = now_ms();
            db::sea::ops::assistant::create(
                tx,
                assistant_entity::Model {
                    id: uuid::Uuid::new_v4().to_string(),
                    name: "Default".into(),
                    description: None,
                    avatar: None,
                    system_prompt: "You are a helpful assistant.".into(),
                    provider_id: None,
                    model_id: None,
                    temperature: None,
                    top_p: None,
                    max_tokens: None,
                    is_default: SqlBool::TRUE,
                    sort_order: 0,
                    created_at: now,
                    updated_at: now,
                    // No override: 0 is "the model's own window". 128000 here
                    // outranked the window of every model the default
                    // assistant was pointed at, and nobody chose it.
                    context_limit: 0,
                    compact_keep_recent_tokens: 20_000,
                    enabled_tools: None,
                    thinking_enabled: SqlBool::FALSE,
                    thinking_budget: None,
                    auto_compact_enabled: SqlBool::FALSE,
                    logical_model_id: None,
                    deployment_id: None,
                    cache_ttl: None,
                    cache_expiry_policy: crate::agent::cache_warmer::CacheExpiryPolicy::Compact,
                    cache_max_warm_count: crate::agent::cache_warmer::DEFAULT_CACHE_MAX_WARM_COUNT,
                    cache_compact_min_tokens: crate::agent::cache_warmer::DEFAULT_CACHE_COMPACT_MIN_TOKENS,
                },
            )
            .await
            .map(|_| ())
        })
        .await;
    if let Err(error) = seeded {
        tracing::warn!(error = %error, "could not create the default assistant");
    }

    // Migrate legacy secrets-based provider to DB: only into a database with
    // no providers, which the write below checks under its own lock.
    {
        if let Some(api_key) = mgr
            .get(&SecretScope::Global, &SecretName::new("API_KEY").unwrap())
            .await
            .ok()
            .flatten()
        {
            let provider_type = mgr
                .get(&SecretScope::Global, &SecretName::new("PROVIDER_TYPE").unwrap())
                .await
                .ok()
                .flatten()
                .unwrap_or_else(|| "openai".into());
            let base_url = mgr
                .get(&SecretScope::Global, &SecretName::new("API_BASE").unwrap())
                .await
                .ok()
                .flatten()
                .unwrap_or_else(|| "https://api.openai.com/v1".into());
            let model = mgr
                .get(&SecretScope::Global, &SecretName::new("MODEL").unwrap())
                .await
                .ok()
                .flatten();

            let now = now_ms();
            match ProviderType::parse(&provider_type) {
                Err(error) => tracing::warn!(error = %error, "skipped migrating the legacy provider"),
                Ok(provider_type_value) => {
                    let row = provider_entity::Model {
                        id: uuid::Uuid::new_v4().to_string(),
                        name: "Default".into(),
                        provider_type: provider_type_value,
                        base_url: base_url.clone(),
                        is_enabled: SqlBool::TRUE,
                        sort_order: 0,
                        created_at: now,
                        updated_at: now,
                        api_format: ApiFormat::ChatCompletions,
                        // Both of these came out of environment variables, so this
                        // is as likely to be a relay as the vendor itself.
                        // `identify` answers only when it is certain.
                        catalog_id: crate::provider::catalog::identify(&provider_type, &base_url).map(str::to_owned),
                        // The variables this row is migrated from only ever carried
                        // an API key against an ordinary endpoint.
                        credential_kind: CredentialKind::ApiKey,
                        transport_profile: TransportProfile::Standard,
                        // No choice was made, so the mark follows whatever
                        // `identify` decided this row is.
                        icon: None,
                        // `chat_completions` above has no Codex shape to follow,
                        // and nothing here has said the address is a relay for one.
                        codex_request_shape: SqlBool::FALSE,
                        local_backend: None,
                        capability_domain: crate::provider::CapabilityDomain::Chat,
                        config_json: None,
                    };
                    // The row and the default assistant pointed at it, together.
                    let written = sea
                        .write(async |tx| {
                            if !db::sea::ops::provider::list(tx).await?.is_empty() {
                                return Ok(None);
                            }
                            let provider = db::sea::ops::provider::create(tx, row).await?;
                            if let Some(default_assistant) = db::sea::ops::assistant::get_default(tx).await? {
                                let changeset = AssistantChangeset {
                                    provider_id: Some(Some(provider.id.clone())),
                                    model_id: model.clone().map(Some),
                                    updated_at: Some(now),
                                    ..Default::default()
                                };
                                db::sea::ops::assistant::update(tx, &default_assistant.id, changeset).await?;
                            }
                            Ok::<_, DbErr>(Some(provider))
                        })
                        .await;
                    match written {
                        Ok(None) => {}
                        Ok(Some(provider)) => {
                            let key_name = provider_secret_name(&provider.id);
                            let _ = mgr
                                .set(&SecretScope::Global, &SecretName::new(&key_name).unwrap(), &api_key)
                                .await;
                        }
                        Err(error) => tracing::warn!(error = %error, "could not migrate the legacy provider"),
                    }
                }
            }
        }
    }

    crate::mcp::credentials::migrate_plaintext_credentials(&sea, &mgr).await?;
    #[cfg(not(target_os = "android"))]
    {
        crate::hooks::migrate_legacy_token(&sea, &mgr).await?;
        crate::acp::migrate_plaintext_env(&sea, &mgr).await?;
    }

    let redaction = Arc::new(crate::redaction::RedactionEngine::new());
    redaction.reload(&sea).await?;

    // Load custom tools from DB into tool registry
    let media_runner = Arc::new(crate::media::MediaRunner::new(
        sea.clone(),
        mgr.clone(),
        events.clone(),
        &data_dir,
    ));
    let registry = tools::ToolRegistry::new(skills_root.clone(), data_dir.join("logs"), redaction.clone());
    registry.attach_media_runner(media_runner.clone());
    match db::sea::ops::custom_tool::list_enabled(&sea).await {
        Ok(custom_tools) => registry.set_custom_tools(
            custom_tools
                .iter()
                .map(|ct| Arc::new(tools::custom::CustomToolExecutor::from_db(ct)) as Arc<dyn tools::Tool>)
                .collect(),
        ),
        // Silently leaves the registry with no custom tools at all,
        // which the user reads as "my tools are gone". A row with an
        // invalid contract fails the read, so it lands here too.
        Err(e) => tracing::error!(error = %e, "custom tools could not be loaded at startup"),
    }

    // Regenerate the manual against this build's tool set, then index
    // every skill on disk. Order matters: the manual has to exist before
    // the scan or it will not be picked up until the next launch.
    {
        // Run the mode filter even though the manual is mode-agnostic:
        // a mode's exit tool lives in the registry but is only offered
        // inside that mode, so listing it here would point the model at
        // a tool that gets refused in every ordinary conversation.
        let mut tool_defs = agent::tool_defs::collect(&registry, Vec::new(), None);
        agent::tool_defs::apply_mode(
            &mut tool_defs,
            // Switchable: the manual describes what a desktop
            // conversation can do, and entering plan mode is part of it.
            agent::modes::Modes::Switchable(agent::modes::resolve(None).expect("work mode must exist")),
            &registry,
        );
        if let Err(e) = agent::manual::write_manual(&skills_root, &tool_defs) {
            tracing::error!(error = %e, "failed to write the manual skill");
        }
        if let Err(e) = agent::diagnostics::write_diagnostics(&skills_root) {
            tracing::error!(error = %e, "failed to write the diagnostics skill");
        }
        if let Err(e) = agent::skills::sync_index(&sea, &skills_root).await {
            tracing::error!(error = %e, "failed to index skills");
        }
        // After the index, which creates the rows the bindings point at.
        agent::skills::seed_builtin_bindings(&sea).await;
    }

    let dream = Arc::new(crate::agent::dream::DreamScheduler::new(sea.clone(), mgr.clone()));
    let services = Services::new(ServicesInner {
        db: sea,
        secrets: mgr,
        tools: Arc::new(registry),
        mcp: mcp::McpRegistry::new(),
        turns: Arc::new(turn::TurnCoordinator::new()),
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
        paths: Paths { data_dir, skills_root },
        plan_files,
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
        // Filled by the shell, which is the only half that knows how to run a
        // turn. Left empty a follow-up is never delivered, which is the right
        // way for this to be missing.
        turn_starter: std::sync::OnceLock::new(),
        journal_shared: crate::journal::capture::JournalShared::new(),
        media_runner,
        redaction,
        redaction_mappings: Arc::new(crate::redaction::RedactionMappings::new()),
        extensions: Arc::new(crate::agent::hooks::ServicesExtensions::new()),
        plugin_mixins: Arc::new(std::sync::RwLock::new(Vec::new())),
        turn_hooks: std::sync::RwLock::new(Vec::new()),
        dream: dream.clone(),
    });
    services.register_turn_hook(Arc::new(crate::agent::dream::DreamTurnHook::new(dream)));
    #[cfg(not(target_os = "android"))]
    {
        let coord = crate::board_collab::BoardCoordinator::new(services.clone());
        let _ = services.board_collab.set(coord.clone());
        services.tools.attach_board_coordinator(coord);
    }
    // Prices arrive from models.dev in the background; nothing above waits for
    // it and a failed fetch leaves every stored price alone.
    crate::provider::models_dev::spawn_sync_loop(services.db.clone(), services.models_dev.clone());
    Ok(services)
}

/// Repairs and housekeeping that need the migrated schema and have to happen
/// before anything can enqueue or start a turn, in the order they ran when they
/// lived in `init_db`, followed by the plan files. Each one logs and carries on:
/// none of them is a reason to keep the app from starting.
///
/// A list, not a loop over anything, so a change of order or a dropped item
/// shows up in review; `a_turn_killed_by_a_crash_holds_its_queue_at_the_next_start`
/// fails if the interrupted-turn reconciliation stops running at startup.
pub(crate) async fn startup_recovery(sea: &db::sea::cap::Db, plan_files: &crate::plan_files::PlanFileStore) {
    use db::sea::ops::plan_review as plan_ops;
    let now = now_ms();

    // Memories no longer hang off projects by foreign key, and migrations run
    // with foreign keys off anyway, so a table rebuild can leave orphans behind.
    match sea
        .write(async |tx| plan_ops::backfill_legacy_artifacts(tx, now).await)
        .await
    {
        Ok(0) => {}
        Ok(n) => tracing::info!(documents = n, "backfilled legacy plan artifacts"),
        // The old rows remain readable through their existing path, so this is
        // diagnosable degradation rather than a reason to make the database
        // unavailable. The next startup retries the idempotent backfill.
        Err(error) => tracing::error!(error = %error, "could not backfill legacy plan artifacts"),
    }
    match sea
        .write(async |tx| plan_ops::orphan_pending_reviews(tx, now).await)
        .await
    {
        Ok(0) => {}
        Ok(n) => tracing::info!(reviews = n, "orphaned pending plan reviews from the previous session"),
        Err(error) => tracing::error!(error = %error, "could not orphan pending plan reviews"),
    }
    // Background commands run only inside the process that started them, so a
    // native task still `running` here was being watched by a process that is
    // gone. Marked lost rather than failed — the command may well have
    // finished; nobody saw how — and it wakes nothing: the next turn in its
    // conversation says so. Before anything can start a task of its own.
    match sea
        .write(async |tx| db::sea::ops::background_task::reconcile_lost(tx, now).await)
        .await
    {
        Ok(0) => {}
        Ok(n) => tracing::info!(tasks = n, "background commands left running by the previous session"),
        Err(error) => tracing::error!(%error, "could not reconcile background commands"),
    }
    // Each its own write, as each was its own statement: one failing leaves the
    // others done, and the next startup retries it.
    use db::sea::ops::memory as mem_ops;
    let orphans = sea
        .write(async |tx| mem_ops::purge_orphan_projects(tx).await)
        .await
        .unwrap_or(0);
    let proposals = sea
        .write(async |tx| mem_ops::expire_proposals(tx, now).await)
        .await
        .unwrap_or(0);
    // Bounded-growth housekeeping. Kept off the write path: neither sweep
    // depends on what was just written, and the trash purge has no usable index
    // (both are partial on `deleted_at IS NULL`), so doing it per write meant a
    // full table scan each time.
    let swept = sea
        .write(async |tx| mem_ops::sweep_untracked_subjects(tx, now).await)
        .await
        .unwrap_or(0);
    // Startup housekeeping deletes rows the user may later go looking for. When
    // it removed nothing there is nothing to say, but when it did, this is the
    // only record that it happened.
    if orphans > 0 || proposals > 0 || swept > 0 {
        tracing::info!(
            orphan_memories_deleted = orphans,
            proposals_expired = proposals,
            subjects_swept = swept,
            "startup housekeeping removed rows"
        );
    }

    // Turns only ever run inside the process that recorded them, so anything
    // still marked running was killed rather than finished. This is the only
    // moment that fact is knowable — after this the row would just look like a
    // turn that has been going for a very long time.
    match sea
        .write(async |tx| db::sea::ops::turn::reconcile_interrupted(tx, now).await)
        .await
    {
        Ok(0) => {}
        Ok(n) => tracing::info!(turns = n, "turns left running by the previous session"),
        // Not fatal: it costs the diagnosis, not the conversation.
        Err(e) => tracing::error!(error = %e, "could not reconcile interrupted turns"),
    }

    match plan_files.reconcile_all(sea, now_ms()).await {
        Ok(reports) => {
            let conflicts = reports.iter().filter(|(_, report)| report.conflict.is_some()).count();
            if conflicts > 0 {
                tracing::warn!(documents = conflicts, "plan files require explicit conflict recovery");
            }
        }
        Err(error) => tracing::error!(error = %error, "could not reconcile durable plan files"),
    }
}

/// Reconnect whatever the user marked for auto-connect.
///
/// Detached from startup, so a server that takes ten seconds does not hold up
/// the window, and concurrent, so the slowest one does not decide when the rest
/// come up. Going through the same entry point as the settings page matters: its
/// idempotence is what stops this and a hand-clicked Connect from starting two
/// processes for one server.
pub async fn reconnect_mcp(services: Services) {
    let servers = match db::sea::ops::mcp_server::list_enabled(&services.db).await {
        Ok(servers) => servers,
        // A row that does not decode fails the whole list, and with it every
        // auto-connect; said here, since nobody is looking at the settings
        // page yet.
        Err(error) => {
            tracing::error!(error = %error, "could not read the MCP servers to reconnect");
            return;
        }
    };
    if servers.is_empty() {
        return;
    }
    let registry = services.mcp.clone();
    let secrets = services.secrets.clone();
    let attempts = servers.into_iter().map(|server| {
        let registry = registry.clone();
        let secrets = secrets.clone();
        async move {
            let server = match crate::mcp::credentials::hydrate_server(&secrets, server).await {
                Ok(server) => server,
                Err(error) => {
                    tracing::warn!(
                        error = %error,
                        "MCP server skipped auto-connect because credentials could not be loaded"
                    );
                    return;
                }
            };
            // Logged rather than surfaced: nobody is looking at
            // the settings page yet, and one broken server must
            // not stop the others from coming up.
            if let Err(e) = registry.connect(&server).await {
                tracing::warn!(
                    server_id = %server.id,
                    server_name = %server.name,
                    error = %e,
                    "MCP server failed to auto-connect at startup"
                );
            }
        }
    });
    futures::future::join_all(attempts).await;
}

#[cfg(test)]
mod tests {
    /// A crash leaves a turn marked running and a follow-up queued behind it.
    /// The next start must hold that queue before anything can deliver it: the
    /// follow-up was written against a turn that never finished. This goes
    /// through the real startup, so it fails if the reconciliation stops being
    /// part of it, wherever it lives.
    #[tokio::test]
    async fn a_turn_killed_by_a_crash_holds_its_queue_at_the_next_start() {
        use std::sync::Arc;

        use crate::db::models::queue::QueueState;
        use crate::keyring::SuppliedPassphraseStore;
        use crate::secrets::SecretsManager;

        // As the shell and meridiand do before bootstrapping: the saved log level
        // is applied during startup and needs the subscriber in place.
        crate::logging::init_early();
        let dir = tempfile::tempdir().unwrap();
        {
            // The previous session, on the previous release: migrated by
            // Diesel, a turn running, a follow-up queued behind it, and then
            // the process was killed. Today's start has to bridge the file
            // before it can reconcile it.
            let path = dir.path().join("meridian.db");
            crate::db::sea::bridge::previous_release_file_with(
                &path,
                crate::db::sea::legacy::LEGACY.len(),
                "INSERT INTO conversations (id, title, created_at, updated_at) VALUES ('c1', 't', 1000, 1000);
                 INSERT INTO turns (id, conversation_id, origin, status, phase, started_at, updated_at)
                     VALUES ('t1', 'c1', 'desktop', 'running', 'streaming', 1000, 1000);
                 INSERT INTO queued_prompts (id, conversation_id, content, delivery, position, created_at)
                     VALUES ('q1', 'c1', 'now rename it', 'follow_up', 0, 1)",
            )
            .await
            .unwrap();
        }

        let store = SuppliedPassphraseStore::new("a passphrase for the test only", "test").unwrap();
        let secrets = Arc::new(SecretsManager::new_with_keyring_store(
            dir.path().to_path_buf(),
            Arc::new(store),
        ));
        let services = super::bootstrap_with_secrets(dir.path().to_path_buf(), crate::events::EventBus::new(), secrets)
            .await
            .unwrap();

        let queued = crate::db::sea::ops::queue::list(&services.db, "c1").await.unwrap();
        assert_eq!(queued[0].state(), QueueState::Held);
        assert!(
            crate::db::sea::ops::queue::next_pending(&services.db, "c1")
                .await
                .unwrap()
                .is_none(),
            "nothing is delivered on the premise of a turn that never finished",
        );
    }

    /// A first start with the old environment-variable key becomes one
    /// provider, the default assistant pointed at it and the key stored; a
    /// second start finds a provider and adds nothing.
    #[tokio::test]
    async fn the_legacy_key_becomes_one_provider_once() {
        use std::sync::Arc;

        use crate::keyring::SuppliedPassphraseStore;
        use crate::secrets::{SecretName, SecretScope, SecretsManager};

        crate::logging::init_early();
        let dir = tempfile::tempdir().unwrap();
        let start = || async {
            let store = SuppliedPassphraseStore::new("a passphrase for the test only", "test").unwrap();
            let secrets = Arc::new(SecretsManager::new_with_keyring_store(
                dir.path().to_path_buf(),
                Arc::new(store),
            ));
            secrets
                .set(&SecretScope::Global, &SecretName::new("API_KEY").unwrap(), "sk-legacy")
                .await
                .unwrap();
            secrets
                .set(&SecretScope::Global, &SecretName::new("MODEL").unwrap(), "gpt-legacy")
                .await
                .unwrap();
            super::bootstrap_with_secrets(dir.path().to_path_buf(), crate::events::EventBus::new(), secrets)
                .await
                .unwrap()
        };

        let services = start().await;
        let providers = crate::db::sea::ops::provider::list(&services.db).await.unwrap();
        assert_eq!(providers.len(), 1);
        let assistant = crate::db::sea::ops::assistant::get_default(&services.db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(assistant.provider_id.as_deref(), Some(providers[0].id.as_str()));
        assert_eq!(assistant.model_id.as_deref(), Some("gpt-legacy"));
        assert_eq!(
            crate::agent::get_provider_api_key(&services.secrets, &providers[0].id)
                .await
                .as_deref(),
            Some("sk-legacy")
        );
        drop(services);

        let again = start().await;
        assert_eq!(crate::db::sea::ops::provider::list(&again.db).await.unwrap().len(), 1);
    }

    /// Startup migrates legacy plaintext `hooks.token`, `mcp_servers.{env,headers}`,
    /// and `acp_agents.env_json` into the encrypted v2 vault and clears every
    /// plaintext SQLite column; a second startup is idempotent.
    #[tokio::test]
    async fn startup_migrates_legacy_plaintext_credentials_and_clears_sqlite() {
        use std::collections::BTreeMap;
        use std::sync::Arc;

        use crate::db::entity::mcp_server::{self, McpTransport};
        use crate::db::types::{Json, SqlBool};
        use crate::keyring::test_support::MockKeyringStore;
        use crate::secrets::SecretsManager;

        crate::logging::init_early();
        let dir = tempfile::tempdir().unwrap();
        let keyring = Arc::new(MockKeyringStore::new());

        // Seed a migrated DB with legacy plaintext credentials before first boot.
        let db_path = dir.path().join("meridian.db");
        crate::db::sea::bridge::migrate_file(&db_path).await.unwrap();
        let db = crate::db::sea::open(&db_path).await.unwrap();
        db.write(async |tx| {
            crate::db::sea::ops::preference::set(tx, "hooks.token", "legacy-boot-hook-token-1234", 1).await?;
            crate::db::sea::ops::mcp_server::create(
                tx,
                mcp_server::Model {
                    id: "legacy-mcp".into(),
                    name: "Legacy MCP".into(),
                    transport_type: McpTransport::StreamableHttp,
                    command: None,
                    args: None,
                    env: Some(Json(BTreeMap::from([("MCP_ENV".into(), "env-secret".into())]))),
                    url: Some("http://127.0.0.1:9999/mcp".into()),
                    headers: Some(Json(BTreeMap::from([(
                        "Authorization".into(),
                        "Bearer hdr-secret".into(),
                    )]))),
                    is_enabled: SqlBool::FALSE,
                    disabled_tools: Json(Vec::new()),
                    default_policy_json: None,
                    tool_policies_json: None,
                    approved_always_tools_json: None,
                    sort_order: 0,
                    created_at: 1,
                    updated_at: 1,
                },
            )
            .await?;
            #[cfg(not(target_os = "android"))]
            crate::db::sea::ops::acp_agent::insert(
                tx,
                crate::db::sea::ops::acp_agent::AcpAgentInsert {
                    id: "legacy-acp",
                    name: "Legacy ACP",
                    builtin_kind: None,
                    command: "demo-acp",
                    args: vec![],
                    env: BTreeMap::from([("ACP_TOKEN".into(), "acp-secret".into())]),
                    registry_id: None,
                    enabled: true,
                    is_default: false,
                    now: 1,
                },
            )
            .await?;
            Ok::<(), crate::db::sea::DbErr>(())
        })
        .await
        .unwrap();
        drop(db);

        // First boot migrates everything into local.vault and scrubs SQLite.
        let secrets = Arc::new(SecretsManager::new_with_keyring_store(
            dir.path().to_path_buf(),
            keyring.clone(),
        ));
        let services = super::bootstrap_with_secrets(dir.path().to_path_buf(), crate::events::EventBus::new(), secrets)
            .await
            .unwrap();

        assert!(dir.path().join("secrets").join("local.vault").exists());

        #[cfg(not(target_os = "android"))]
        {
            assert_eq!(
                crate::db::sea::ops::preference::get(&services.db, "hooks.token")
                    .await
                    .unwrap(),
                None
            );
            let hooks_cfg = crate::hooks::load_config(&services.db, &services.secrets)
                .await
                .unwrap();
            assert_eq!(hooks_cfg.token.as_deref(), Some("legacy-boot-hook-token-1234"));

            let raw_acp = crate::db::sea::ops::acp_agent::get(&services.db, "legacy-acp")
                .await
                .unwrap()
                .unwrap();
            assert!(raw_acp.env_json.0.is_empty());
            let hydrated_acp = crate::acp::AcpAgentProfile::load_by_id(&services.db, &services.secrets, "legacy-acp")
                .await
                .unwrap();
            assert_eq!(
                hydrated_acp.env,
                BTreeMap::from([("ACP_TOKEN".into(), "acp-secret".into())])
            );
        }

        let raw_mcp = crate::db::sea::ops::mcp_server::get(&services.db, "legacy-mcp")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(raw_mcp.env, None);
        assert_eq!(raw_mcp.headers, None);
        let hydrated_mcp = crate::mcp::credentials::hydrate_server(&services.secrets, raw_mcp)
            .await
            .unwrap();
        assert_eq!(
            hydrated_mcp.env.map(Json::into_inner),
            Some(BTreeMap::from([("MCP_ENV".into(), "env-secret".into())]))
        );
        assert_eq!(
            hydrated_mcp.headers.map(Json::into_inner),
            Some(BTreeMap::from([("Authorization".into(), "Bearer hdr-secret".into())]))
        );
        drop(services);

        // Second boot is idempotent and keeps all hydrated secrets intact.
        let secrets2 = Arc::new(SecretsManager::new_with_keyring_store(
            dir.path().to_path_buf(),
            keyring,
        ));
        let services2 =
            super::bootstrap_with_secrets(dir.path().to_path_buf(), crate::events::EventBus::new(), secrets2)
                .await
                .unwrap();
        let raw_mcp2 = crate::db::sea::ops::mcp_server::get(&services2.db, "legacy-mcp")
            .await
            .unwrap()
            .unwrap();
        let hydrated_mcp2 = crate::mcp::credentials::hydrate_server(&services2.secrets, raw_mcp2)
            .await
            .unwrap();
        assert_eq!(
            hydrated_mcp2.env.map(Json::into_inner),
            Some(BTreeMap::from([("MCP_ENV".into(), "env-secret".into())]))
        );
    }

    #[tokio::test]
    async fn probe_vault_startup_distinguishes_auto_unlock_locked_and_safe_mode() {
        use std::sync::Arc;

        use crate::keyring::SuppliedPassphraseStore;
        use crate::keyring::test_support::MockKeyringStore;
        use crate::secrets::SecretsManager;

        crate::logging::init_early();
        let dir = tempfile::tempdir().unwrap();

        // 1. Fresh install -> AutoUnlock.
        assert_eq!(
            super::probe_vault_startup(dir.path()),
            super::VaultStartupProbe::AutoUnlock
        );

        // 2. Boot with keyring -> encrypted DB + keyring slot -> AutoUnlock.
        let keyring = Arc::new(MockKeyringStore::new());
        let secrets = Arc::new(SecretsManager::new_with_keyring_store(
            dir.path().to_path_buf(),
            keyring,
        ));
        let services = super::bootstrap_with_secrets(dir.path().to_path_buf(), crate::events::EventBus::new(), secrets)
            .await
            .unwrap();
        services.db.checkpoint_and_close().await.unwrap();
        drop(services);
        assert_eq!(
            super::probe_vault_startup(dir.path()),
            super::VaultStartupProbe::AutoUnlock
        );

        // 3. Delete local.vault while meridian.db is encrypted -> NeedsRecovery (Safe Mode).
        let vault_path = dir.path().join("secrets").join("local.vault");
        std::fs::remove_file(&vault_path).unwrap();
        assert!(matches!(
            super::probe_vault_startup(dir.path()),
            super::VaultStartupProbe::NeedsRecovery { .. }
        ));

        // 4. Separate dir with passphrase-only slot -> LockedInteractive { has_passphrase: true, has_biometric: false }.
        let dir_pp = tempfile::tempdir().unwrap();
        let pp_store = SuppliedPassphraseStore::for_vault_unlock("phase3-startup-pass").unwrap();
        let pp_secrets = Arc::new(SecretsManager::new_with_keyring_store(
            dir_pp.path().to_path_buf(),
            Arc::new(pp_store),
        ));
        let pp_services =
            super::bootstrap_with_secrets(dir_pp.path().to_path_buf(), crate::events::EventBus::new(), pp_secrets)
                .await
                .unwrap();
        pp_services.db.checkpoint_and_close().await.unwrap();
        drop(pp_services);
        assert_eq!(
            super::probe_vault_startup(dir_pp.path()),
            super::VaultStartupProbe::LockedInteractive {
                has_passphrase: true,
                has_biometric: false,
            }
        );

        // 5. Enroll biometric slot alongside passphrase -> LockedInteractive { has_passphrase: true, has_biometric: true }.
        let unlocked_pp =
            crate::secrets::unlock_vault_with_passphrase(dir_pp.path().to_path_buf(), "phase3-startup-pass".into())
                .await
                .unwrap();
        let _bio = unlocked_pp
            .enable_biometric_lock(
                crate::secrets::PlatformBiometricProvider::WindowsTpmHello,
                "MeridianVaultTpm_probe".into(),
                "d3JhcHBlZA==".into(),
                zeroize::Zeroizing::new([0x33_u8; 32]),
            )
            .await
            .unwrap();
        assert_eq!(
            super::probe_vault_startup(dir_pp.path()),
            super::VaultStartupProbe::LockedInteractive {
                has_passphrase: true,
                has_biometric: true,
            }
        );
    }
}
