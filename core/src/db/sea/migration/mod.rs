//! The SeaORM migrations, from the baseline on.
//!
//! The baseline is the 65 Diesel migrations folded into one: a database they
//! produced was read back (`introspect`) and written out as sea-query builders
//! by `baseline_gen`, so the file is generated and the equivalence tests are
//! what prove it right, not reading it. What sea-query has a builder for —
//! tables, columns, keys, foreign keys, indexes — is held as a builder and
//! rendered for the backend at hand. What it does not — trigger bodies,
//! `CHECK` expressions, a partial index's `WHERE` — is SQLite text and is
//! marked `backend: sqlite-only` where it appears; a PostgreSQL build renders
//! the builders for PostgreSQL and supplies its own text for the rest.
//!
//! Every migration exposes the SQLite statements it would run, which is what
//! its `up` executes on SQLite and what the tests can run on their own.

#[cfg(all(feature = "postgres", any(test, feature = "test-support")))]
pub mod introspect_pg;
pub mod m0001_baseline;
pub mod m0002_skill_keys;
pub mod m0003_background_tasks;
pub mod m0004_frozen_stickers;
pub mod m0005_board_tasks;
pub mod m0006_local_inference_backend;
pub mod m0007_compact_keep_recent_tokens;
pub mod m0008_mcp_disabled_tools;
pub mod m0009_readable_mime_overrides;
pub mod m0010_stream_timing;
pub mod m0011_custom_tool_execution;
pub mod m0012_many_to_many_models;
pub mod m0013_media_generations;
pub mod m0014_emoji_embeddings;
pub mod m0015_cache_ttl_and_lifecycle;
pub mod m0016_generalize_channel_sources;
pub mod m0017_mcp_tool_policies;
pub mod m0018_dream_memory;
pub mod m0019_turn_sequence;
pub mod m0020_drop_tool_presets;
pub mod m0021_drop_tool_categories;
pub mod m0022_remote_agent_sessions;
pub mod m0023_acp_agents;
pub mod m0024_board_task_reviews;
pub mod m0025_board_task_attach;
pub mod m0026_clear_remote_agent_message_source;
pub mod m0027_fix_remote_agent_tool_calls;
pub mod m0028_model_profile_pricing_source;
pub mod m0029_model_profile_derived_capabilities;
pub mod m0030_conversation_tools;
pub mod m0031_board_review_provider;
pub mod m0032_foreign_key_and_hot_path_indexes;
#[cfg(feature = "postgres")]
pub mod pg;
#[cfg(all(feature = "postgres", test))]
pub(in crate::db) mod pg_probe;
#[cfg(feature = "postgres")]
mod pg_text;

use sea_orm::sea_query::{
    ColumnDef, ConditionalStatement, Expr, ForeignKey, ForeignKeyAction, ForeignKeyCreateStatement, Index,
    IndexCreateStatement, IndexOrder, SqliteQueryBuilder, Table, TableCreateStatement,
};
use sea_orm::{ConnectionTrait, DbBackend, DbErr};
use sea_orm_migration::{MigrationName, MigrationTrait, MigratorTrait, SchemaManager};

pub struct Migrator;

#[async_trait::async_trait]
impl MigratorTrait for Migrator {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![
            Box::new(M0001Baseline),
            Box::new(M0002SkillKeys),
            Box::new(M0003BackgroundTasks),
            Box::new(M0004FrozenStickers),
            Box::new(M0005BoardTasks),
            Box::new(M0006LocalInferenceBackend),
            Box::new(M0007CompactKeepRecentTokens),
            Box::new(M0008McpDisabledTools),
            Box::new(M0009ReadableMimeOverrides),
            Box::new(M0010StreamTiming),
            Box::new(M0011CustomToolExecution),
            Box::new(M0012ManyToManyModels),
            Box::new(M0013MediaGenerations),
            Box::new(M0014EmojiEmbeddings),
            Box::new(M0015CacheTtlAndLifecycle),
            Box::new(M0016GeneralizeChannelSources),
            Box::new(M0017McpToolPolicies),
            Box::new(M0018DreamMemory),
            Box::new(M0019TurnSequence),
            Box::new(M0020DropToolPresets),
            Box::new(M0021DropToolCategories),
            Box::new(M0022RemoteAgentSessions),
            Box::new(M0023AcpAgents),
            Box::new(M0024BoardTaskReviews),
            Box::new(M0025BoardTaskAttach),
            Box::new(M0026ClearRemoteAgentMessageSource),
            Box::new(M0027FixRemoteAgentToolCalls),
            Box::new(M0028ModelProfilePricingSource),
            Box::new(M0029ModelProfileDerivedCapabilities),
            Box::new(M0030ConversationTools),
            Box::new(M0031BoardReviewProvider),
            Box::new(M0032ForeignKeyAndHotPathIndexes),
        ]
    }
}

/// The name under which the baseline is recorded in `seaql_migrations`. The
/// bridge writes it by hand for a database that reached the same schema the
/// long way, so it is a constant rather than something derived from a file.
pub const BASELINE_NAME: &str = "m0001_baseline";

pub struct M0001Baseline;

impl MigrationName for M0001Baseline {
    fn name(&self) -> &str {
        BASELINE_NAME
    }
}

#[async_trait::async_trait]
impl MigrationTrait for M0001Baseline {
    /// One transaction for the 52 tables and the ledger row that says they
    /// exist. Without it the migrator runs `up` first and records it second,
    /// and a crash in between leaves tables with no record — which the bridge
    /// then refuses as a database it cannot classify. SQLite's DDL is
    /// transactional, so this costs nothing.
    fn use_transaction(&self) -> Option<bool> {
        Some(true)
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let conn = manager.get_connection();
        match conn.get_database_backend() {
            DbBackend::Sqlite => {
                for statement in m0001_baseline::sqlite_statements() {
                    conn.execute_unprepared(&statement).await?;
                }
                Ok(())
            }
            other => Err(DbErr::Migration(format!(
                "the baseline is rendered for SQLite only; {other:?} is not shipped yet"
            ))),
        }
    }
}

/// Every statement this build's migrations run on SQLite, in order.
pub fn sqlite_statements() -> Vec<String> {
    let mut all = m0001_baseline::sqlite_statements();
    all.extend(m0002_skill_keys::sqlite_statements());
    all.extend(m0003_background_tasks::sqlite_statements());
    all.extend(m0004_frozen_stickers::sqlite_statements());
    all.extend(m0005_board_tasks::sqlite_statements());
    all.extend(m0006_local_inference_backend::sqlite_statements());
    all.extend(m0007_compact_keep_recent_tokens::sqlite_statements());
    all.extend(m0008_mcp_disabled_tools::sqlite_statements());
    all.extend(m0009_readable_mime_overrides::sqlite_statements());
    all.extend(m0010_stream_timing::sqlite_statements());
    all.extend(m0011_custom_tool_execution::sqlite_statements());
    all.extend(m0012_many_to_many_models::sqlite_statements());
    all.extend(m0013_media_generations::sqlite_statements());
    all.extend(m0014_emoji_embeddings::sqlite_statements());
    all.extend(m0015_cache_ttl_and_lifecycle::sqlite_statements());
    all.extend(m0016_generalize_channel_sources::sqlite_statements());
    all.extend(m0017_mcp_tool_policies::sqlite_statements());
    all.extend(m0018_dream_memory::sqlite_statements());
    all.extend(m0019_turn_sequence::sqlite_statements());
    all.extend(m0020_drop_tool_presets::sqlite_statements());
    all.extend(m0021_drop_tool_categories::sqlite_statements());
    all.extend(m0022_remote_agent_sessions::sqlite_statements());
    all.extend(m0023_acp_agents::sqlite_statements());
    all.extend(m0024_board_task_reviews::sqlite_statements());
    all.extend(m0025_board_task_attach::sqlite_statements());
    all.extend(m0026_clear_remote_agent_message_source::sqlite_statements());
    all.extend(m0027_fix_remote_agent_tool_calls::sqlite_statements());
    all
}

pub struct M0002SkillKeys;

impl MigrationName for M0002SkillKeys {
    fn name(&self) -> &str {
        "m0002_skill_keys"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for M0002SkillKeys {
    /// The rebuild and its ledger row commit together, as the baseline's do.
    fn use_transaction(&self) -> Option<bool> {
        Some(true)
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let conn = manager.get_connection();
        if conn.get_database_backend() != DbBackend::Sqlite {
            return Err(DbErr::Migration(
                "m0002_skill_keys rebuilds SQLite tables; other backends start from the constrained schema".into(),
            ));
        }
        // With foreign keys on, dropping `skills` would cascade into every
        // binding. Refused before anything is touched rather than trusted.
        let on = conn
            .query_one_raw(sea_orm::Statement::from_string(
                DbBackend::Sqlite,
                "PRAGMA foreign_keys",
            ))
            .await?
            .map(|row| row.try_get_by_index::<i64>(0))
            .transpose()?
            .unwrap_or(0);
        if on != 0 {
            return Err(DbErr::Migration(
                "m0002_skill_keys must run with foreign keys off; dropping skills would cascade into its bindings"
                    .into(),
            ));
        }
        for statement in m0002_skill_keys::sqlite_statements() {
            conn.execute_unprepared(&statement).await?;
        }
        // What the rebuild leaves must satisfy the references it touched —
        // every foreign key that points at `skills` — checked before the
        // transaction commits. Only those: a binding whose assistant was
        // deleted while foreign keys were off is an older violation of another
        // key, real databases have them, and they are not this migration's to
        // judge or to delete (`foreign_key_check` names the parent in column 2).
        for table in m0002_skill_keys::CHECKED_TABLES {
            let rows = conn
                .query_all_raw(sea_orm::Statement::from_string(
                    DbBackend::Sqlite,
                    format!("PRAGMA foreign_key_check(\"{table}\")"),
                ))
                .await?;
            let mut onto_skills = 0;
            for row in rows {
                if row.try_get_by_index::<String>(2)? == "skills" {
                    onto_skills += 1;
                }
            }
            if onto_skills > 0 {
                return Err(DbErr::Migration(format!(
                    "m0002_skill_keys left {onto_skills} reference(s) from {table} to a skill that is not there"
                )));
            }
        }
        Ok(())
    }
}

pub struct M0003BackgroundTasks;

impl MigrationName for M0003BackgroundTasks {
    fn name(&self) -> &str {
        "m0003_background_tasks"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for M0003BackgroundTasks {
    /// The table, its index and the ledger row commit together, as the
    /// baseline's do.
    fn use_transaction(&self) -> Option<bool> {
        Some(true)
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let conn = manager.get_connection();
        if conn.get_database_backend() != DbBackend::Sqlite {
            return Err(DbErr::Migration(
                "m0003_background_tasks carries SQLite CHECK text; other backends are not shipped yet".into(),
            ));
        }
        for statement in m0003_background_tasks::sqlite_statements() {
            conn.execute_unprepared(&statement).await?;
        }
        Ok(())
    }
}

pub struct M0006LocalInferenceBackend;

impl MigrationName for M0006LocalInferenceBackend {
    fn name(&self) -> &str {
        "m0006_local_inference_backend"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for M0006LocalInferenceBackend {
    fn use_transaction(&self) -> Option<bool> {
        Some(true)
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let conn = manager.get_connection();
        if conn.get_database_backend() != DbBackend::Sqlite {
            return Err(DbErr::Migration(
                "local inference backend migration requires SQLite".into(),
            ));
        }
        for statement in m0006_local_inference_backend::sqlite_statements() {
            conn.execute_unprepared(&statement).await?;
        }
        Ok(())
    }
}

pub struct M0007CompactKeepRecentTokens;

impl MigrationName for M0007CompactKeepRecentTokens {
    fn name(&self) -> &str {
        "m0007_compact_keep_recent_tokens"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for M0007CompactKeepRecentTokens {
    fn use_transaction(&self) -> Option<bool> {
        Some(true)
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let conn = manager.get_connection();
        if conn.get_database_backend() != DbBackend::Sqlite {
            return Err(DbErr::Migration(
                "m0007_compact_keep_recent_tokens renames a column; other backends are not shipped yet".into(),
            ));
        }
        for statement in m0007_compact_keep_recent_tokens::sqlite_statements() {
            conn.execute_unprepared(&statement).await?;
        }
        Ok(())
    }
}

pub struct M0009ReadableMimeOverrides;

impl MigrationName for M0009ReadableMimeOverrides {
    fn name(&self) -> &str {
        "m0009_readable_mime_overrides"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for M0009ReadableMimeOverrides {
    fn use_transaction(&self) -> Option<bool> {
        Some(true)
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let conn = manager.get_connection();
        if conn.get_database_backend() != DbBackend::Sqlite {
            return Err(DbErr::Migration(
                "m0009_readable_mime_overrides rewrites SQLite JSON text; other backends are not shipped yet".into(),
            ));
        }
        let rows = conn
            .query_all_raw(sea_orm::Statement::from_string(
                DbBackend::Sqlite,
                "SELECT id, capability_overrides FROM model_profiles WHERE capability_overrides IS NOT NULL",
            ))
            .await?;
        for row in rows {
            let id: String = row.try_get("", "id")?;
            let raw: String = row.try_get("", "capability_overrides")?;
            let Some(next) =
                crate::provider::capabilities::rewrite_legacy_media_overrides(&raw).map_err(DbErr::Migration)?
            else {
                continue;
            };
            conn.execute_raw(sea_orm::Statement::from_sql_and_values(
                DbBackend::Sqlite,
                "UPDATE model_profiles SET capability_overrides = ? WHERE id = ?",
                [next.into(), id.into()],
            ))
            .await?;
        }
        Ok(())
    }
}

pub struct M0008McpDisabledTools;

impl MigrationName for M0008McpDisabledTools {
    fn name(&self) -> &str {
        "m0008_mcp_disabled_tools"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for M0008McpDisabledTools {
    fn use_transaction(&self) -> Option<bool> {
        Some(true)
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let conn = manager.get_connection();
        if conn.get_database_backend() != DbBackend::Sqlite {
            return Err(DbErr::Migration(
                "m0008_mcp_disabled_tools adds a SQLite TEXT column; other backends are not shipped yet".into(),
            ));
        }
        for statement in m0008_mcp_disabled_tools::sqlite_statements() {
            conn.execute_unprepared(&statement).await?;
        }
        Ok(())
    }
}

pub struct M0010StreamTiming;

pub struct M0011CustomToolExecution;

pub struct M0012ManyToManyModels;

impl MigrationName for M0012ManyToManyModels {
    fn name(&self) -> &str {
        "m0012_many_to_many_models"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for M0012ManyToManyModels {
    fn use_transaction(&self) -> Option<bool> {
        Some(true)
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let conn = manager.get_connection();
        if conn.get_database_backend() != DbBackend::Sqlite {
            return Err(DbErr::Migration("m0012_many_to_many_models requires SQLite".into()));
        }
        for statement in m0012_many_to_many_models::sqlite_statements() {
            conn.execute_unprepared(&statement).await?;
        }
        Ok(())
    }
}

pub struct M0013MediaGenerations;

impl MigrationName for M0013MediaGenerations {
    fn name(&self) -> &str {
        "m0013_media_generations"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for M0013MediaGenerations {
    fn use_transaction(&self) -> Option<bool> {
        Some(true)
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let conn = manager.get_connection();
        if conn.get_database_backend() != DbBackend::Sqlite {
            return Err(DbErr::Migration("m0013_media_generations requires SQLite".into()));
        }
        for statement in m0013_media_generations::sqlite_statements() {
            conn.execute_unprepared(&statement).await?;
        }
        Ok(())
    }
}

pub struct M0014EmojiEmbeddings;

impl MigrationName for M0014EmojiEmbeddings {
    fn name(&self) -> &str {
        "m0014_emoji_embeddings"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for M0014EmojiEmbeddings {
    fn use_transaction(&self) -> Option<bool> {
        Some(true)
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let conn = manager.get_connection();
        if conn.get_database_backend() != DbBackend::Sqlite {
            return Err(DbErr::Migration("m0014_emoji_embeddings requires SQLite".into()));
        }
        for statement in m0014_emoji_embeddings::sqlite_statements() {
            conn.execute_unprepared(&statement).await?;
        }
        Ok(())
    }
}

pub struct M0015CacheTtlAndLifecycle;

impl MigrationName for M0015CacheTtlAndLifecycle {
    fn name(&self) -> &str {
        "m0015_cache_ttl_and_lifecycle"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for M0015CacheTtlAndLifecycle {
    fn use_transaction(&self) -> Option<bool> {
        Some(true)
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let conn = manager.get_connection();
        if conn.get_database_backend() != DbBackend::Sqlite {
            return Err(DbErr::Migration("m0015_cache_ttl_and_lifecycle requires SQLite".into()));
        }
        for statement in m0015_cache_ttl_and_lifecycle::sqlite_statements() {
            conn.execute_unprepared(&statement).await?;
        }
        for table in ["model_profiles", "model_configs"] {
            let rows = conn
                .query_all_raw(sea_orm::Statement::from_string(
                    DbBackend::Sqlite,
                    format!("SELECT id, pricing_tiers FROM {table} WHERE pricing_tiers IS NOT NULL"),
                ))
                .await?;
            for row in rows {
                let id: String = row.try_get("", "id")?;
                let raw: String = row.try_get("", "pricing_tiers")?;
                let Some(next) =
                    m0015_cache_ttl_and_lifecycle::backfill_tier_1h_price(&raw).map_err(DbErr::Migration)?
                else {
                    continue;
                };
                conn.execute_raw(sea_orm::Statement::from_sql_and_values(
                    DbBackend::Sqlite,
                    format!("UPDATE {table} SET pricing_tiers = ? WHERE id = ?"),
                    [next.into(), id.into()],
                ))
                .await?;
            }
        }
        Ok(())
    }
}

pub struct M0016GeneralizeChannelSources;

impl MigrationName for M0016GeneralizeChannelSources {
    fn name(&self) -> &str {
        "m0016_generalize_channel_sources"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for M0016GeneralizeChannelSources {
    fn use_transaction(&self) -> Option<bool> {
        Some(true)
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let conn = manager.get_connection();
        if conn.get_database_backend() != DbBackend::Sqlite {
            return Err(DbErr::Migration(
                "m0016_generalize_channel_sources requires SQLite".into(),
            ));
        }
        for statement in m0016_generalize_channel_sources::sqlite_statements() {
            conn.execute_unprepared(&statement).await?;
        }
        Ok(())
    }
}

pub struct M0017McpToolPolicies;

impl MigrationName for M0017McpToolPolicies {
    fn name(&self) -> &str {
        "m0017_mcp_tool_policies"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for M0017McpToolPolicies {
    fn use_transaction(&self) -> Option<bool> {
        Some(true)
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let conn = manager.get_connection();
        if conn.get_database_backend() != DbBackend::Sqlite {
            return Err(DbErr::Migration("m0017_mcp_tool_policies requires SQLite".into()));
        }
        for statement in m0017_mcp_tool_policies::sqlite_statements() {
            conn.execute_unprepared(&statement).await?;
        }
        Ok(())
    }
}

impl MigrationName for M0011CustomToolExecution {
    fn name(&self) -> &str {
        "m0011_custom_tool_execution"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for M0011CustomToolExecution {
    fn use_transaction(&self) -> Option<bool> {
        Some(true)
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let conn = manager.get_connection();
        if conn.get_database_backend() != DbBackend::Sqlite {
            return Err(DbErr::Migration(
                "custom tool execution migration requires SQLite".into(),
            ));
        }
        for statement in m0011_custom_tool_execution::sqlite_statements() {
            conn.execute_unprepared(&statement).await?;
        }
        Ok(())
    }
}

impl MigrationName for M0010StreamTiming {
    fn name(&self) -> &str {
        "m0010_stream_timing"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for M0010StreamTiming {
    fn use_transaction(&self) -> Option<bool> {
        Some(true)
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let conn = manager.get_connection();
        if conn.get_database_backend() != DbBackend::Sqlite {
            return Err(DbErr::Migration(
                "m0010_stream_timing adds SQLite INTEGER columns; other backends are not shipped yet".into(),
            ));
        }
        for statement in m0010_stream_timing::sqlite_statements() {
            conn.execute_unprepared(&statement).await?;
        }
        Ok(())
    }
}

pub struct M0005BoardTasks;

impl MigrationName for M0005BoardTasks {
    fn name(&self) -> &str {
        "m0005_board_tasks"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for M0005BoardTasks {
    /// The table, its indexes and the ledger row commit together.
    fn use_transaction(&self) -> Option<bool> {
        Some(true)
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let conn = manager.get_connection();
        if conn.get_database_backend() != DbBackend::Sqlite {
            return Err(DbErr::Migration(
                "m0005_board_tasks carries SQLite CHECK text; other backends are not shipped yet".into(),
            ));
        }
        for statement in m0005_board_tasks::sqlite_statements() {
            conn.execute_unprepared(&statement).await?;
        }
        Ok(())
    }
}

pub struct M0004FrozenStickers;

impl MigrationName for M0004FrozenStickers {
    fn name(&self) -> &str {
        "m0004_frozen_stickers"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for M0004FrozenStickers {
    /// The rewrite and the ledger row commit together.
    fn use_transaction(&self) -> Option<bool> {
        Some(true)
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let conn = manager.get_connection();
        if conn.get_database_backend() != DbBackend::Sqlite {
            return Err(DbErr::Migration(
                "m0004_frozen_stickers uses SQLite's JSON functions; other backends are not shipped yet".into(),
            ));
        }
        for statement in m0004_frozen_stickers::sqlite_statements() {
            conn.execute_unprepared(&statement).await?;
        }
        Ok(())
    }
}

pub struct M0018DreamMemory;

impl MigrationName for M0018DreamMemory {
    fn name(&self) -> &str {
        "m0018_dream_memory"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for M0018DreamMemory {
    fn use_transaction(&self) -> Option<bool> {
        Some(true)
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let conn = manager.get_connection();
        if conn.get_database_backend() != DbBackend::Sqlite {
            return Err(DbErr::Migration(
                "m0018_dream_memory carries SQLite CHECK text; other backends are not shipped yet".into(),
            ));
        }
        for statement in m0018_dream_memory::sqlite_statements() {
            conn.execute_unprepared(&statement).await?;
        }
        Ok(())
    }
}

pub struct M0019TurnSequence;

impl MigrationName for M0019TurnSequence {
    fn name(&self) -> &str {
        "m0019_turn_sequence"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for M0019TurnSequence {
    fn use_transaction(&self) -> Option<bool> {
        Some(true)
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let conn = manager.get_connection();
        if conn.get_database_backend() != DbBackend::Sqlite {
            return Err(DbErr::Migration(
                "m0019_turn_sequence backfills from SQLite's rowid; other backends build the column in the baseline"
                    .into(),
            ));
        }
        for statement in m0019_turn_sequence::sqlite_statements() {
            conn.execute_unprepared(&statement).await?;
        }
        Ok(())
    }
}

pub struct M0020DropToolPresets;

impl MigrationName for M0020DropToolPresets {
    fn name(&self) -> &str {
        "m0020_drop_tool_presets"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for M0020DropToolPresets {
    fn use_transaction(&self) -> Option<bool> {
        Some(true)
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let conn = manager.get_connection();
        if conn.get_database_backend() != DbBackend::Sqlite {
            return Err(DbErr::Migration(
                "m0020_drop_tool_presets rebuilds assistants on SQLite; PostgreSQL drops tool_preset_id in place"
                    .into(),
            ));
        }
        let on = conn
            .query_one_raw(sea_orm::Statement::from_string(
                DbBackend::Sqlite,
                "PRAGMA foreign_keys",
            ))
            .await?
            .map(|row| row.try_get_by_index::<i64>(0))
            .transpose()?
            .unwrap_or(0);
        if on != 0 {
            return Err(DbErr::Migration(
                "m0020_drop_tool_presets must run with foreign keys off; dropping assistants would cascade into its dependents"
                    .into(),
            ));
        }
        async fn assistant_count(c: &impl ConnectionTrait) -> Result<i64, DbErr> {
            c.query_one_raw(sea_orm::Statement::from_string(
                DbBackend::Sqlite,
                "SELECT count(*) FROM \"assistants\"",
            ))
            .await?
            .map(|row| row.try_get_by_index::<i64>(0))
            .transpose()
            .map(|v| v.unwrap_or(0))
        }
        let count_before = assistant_count(conn).await?;
        let mut violations_before = Vec::with_capacity(m0020_drop_tool_presets::CHECKED_TABLES.len());
        for table in m0020_drop_tool_presets::CHECKED_TABLES {
            let rows = conn
                .query_all_raw(sea_orm::Statement::from_string(
                    DbBackend::Sqlite,
                    format!("PRAGMA foreign_key_check(\"{table}\")"),
                ))
                .await?;
            let mut onto_assistants = 0usize;
            for row in rows {
                if row.try_get_by_index::<String>(2)? == "assistants" {
                    onto_assistants += 1;
                }
            }
            violations_before.push(onto_assistants);
        }
        for statement in m0020_drop_tool_presets::sqlite_statements() {
            conn.execute_unprepared(&statement).await?;
        }
        let count_after = assistant_count(conn).await?;
        if count_after != count_before {
            return Err(DbErr::Migration(format!(
                "m0020_drop_tool_presets changed assistant row count from {count_before} to {count_after}"
            )));
        }
        for (table, before) in m0020_drop_tool_presets::CHECKED_TABLES.iter().zip(violations_before) {
            let rows = conn
                .query_all_raw(sea_orm::Statement::from_string(
                    DbBackend::Sqlite,
                    format!("PRAGMA foreign_key_check(\"{table}\")"),
                ))
                .await?;
            let mut onto_assistants = 0usize;
            for row in rows {
                if row.try_get_by_index::<String>(2)? == "assistants" {
                    onto_assistants += 1;
                }
            }
            if onto_assistants > before {
                return Err(DbErr::Migration(format!(
                    "m0020_drop_tool_presets introduced {} broken reference(s) from {table} to assistants",
                    onto_assistants - before
                )));
            }
        }
        Ok(())
    }
}

pub struct M0021DropToolCategories;

impl MigrationName for M0021DropToolCategories {
    fn name(&self) -> &str {
        "m0021_drop_tool_categories"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for M0021DropToolCategories {
    fn use_transaction(&self) -> Option<bool> {
        Some(true)
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let conn = manager.get_connection();
        if conn.get_database_backend() != DbBackend::Sqlite {
            return Err(DbErr::Migration(
                "m0021_drop_tool_categories rebuilds custom_tools on SQLite; PostgreSQL drops category_id in place"
                    .into(),
            ));
        }
        let on = conn
            .query_one_raw(sea_orm::Statement::from_string(
                DbBackend::Sqlite,
                "PRAGMA foreign_keys",
            ))
            .await?
            .map(|row| row.try_get_by_index::<i64>(0))
            .transpose()?
            .unwrap_or(0);
        if on != 0 {
            return Err(DbErr::Migration(
                "m0021_drop_tool_categories must run with foreign keys off".into(),
            ));
        }
        async fn custom_tool_count(c: &impl ConnectionTrait) -> Result<i64, DbErr> {
            c.query_one_raw(sea_orm::Statement::from_string(
                DbBackend::Sqlite,
                "SELECT count(*) FROM \"custom_tools\"",
            ))
            .await?
            .map(|row| row.try_get_by_index::<i64>(0))
            .transpose()
            .map(|v| v.unwrap_or(0))
        }
        let count_before = custom_tool_count(conn).await?;
        for statement in m0021_drop_tool_categories::sqlite_statements() {
            conn.execute_unprepared(&statement).await?;
        }
        let count_after = custom_tool_count(conn).await?;
        if count_after != count_before {
            return Err(DbErr::Migration(format!(
                "m0021_drop_tool_categories changed custom_tools row count from {count_before} to {count_after}"
            )));
        }
        Ok(())
    }
}

pub struct M0022RemoteAgentSessions;

impl MigrationName for M0022RemoteAgentSessions {
    fn name(&self) -> &str {
        "m0022_remote_agent_sessions"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for M0022RemoteAgentSessions {
    fn use_transaction(&self) -> Option<bool> {
        Some(true)
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let conn = manager.get_connection();
        if conn.get_database_backend() != DbBackend::Sqlite {
            return Err(DbErr::Migration(
                "m0022_remote_agent_sessions is rendered for SQLite only".into(),
            ));
        }
        for statement in m0022_remote_agent_sessions::sqlite_statements() {
            conn.execute_unprepared(&statement).await?;
        }
        Ok(())
    }
}

pub struct M0023AcpAgents;

impl MigrationName for M0023AcpAgents {
    fn name(&self) -> &str {
        "m0023_acp_agents"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for M0023AcpAgents {
    fn use_transaction(&self) -> Option<bool> {
        Some(true)
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let conn = manager.get_connection();
        if conn.get_database_backend() != DbBackend::Sqlite {
            return Err(DbErr::Migration("m0023_acp_agents is rendered for SQLite only".into()));
        }
        for statement in m0023_acp_agents::sqlite_statements() {
            conn.execute_unprepared(&statement).await?;
        }
        Ok(())
    }
}

pub struct M0024BoardTaskReviews;

impl MigrationName for M0024BoardTaskReviews {
    fn name(&self) -> &str {
        "m0024_board_task_reviews"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for M0024BoardTaskReviews {
    fn use_transaction(&self) -> Option<bool> {
        Some(true)
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let conn = manager.get_connection();
        if conn.get_database_backend() != DbBackend::Sqlite {
            return Err(DbErr::Migration(
                "m0024_board_task_reviews is rendered for SQLite only".into(),
            ));
        }
        for statement in m0024_board_task_reviews::sqlite_statements() {
            conn.execute_unprepared(&statement).await?;
        }
        Ok(())
    }
}

pub struct M0025BoardTaskAttach;

impl MigrationName for M0025BoardTaskAttach {
    fn name(&self) -> &str {
        "m0025_board_task_attach"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for M0025BoardTaskAttach {
    fn use_transaction(&self) -> Option<bool> {
        Some(true)
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let conn = manager.get_connection();
        if conn.get_database_backend() != DbBackend::Sqlite {
            return Err(DbErr::Migration(
                "m0025_board_task_attach is rendered for SQLite only".into(),
            ));
        }
        let on = conn
            .query_one_raw(sea_orm::Statement::from_string(
                DbBackend::Sqlite,
                "PRAGMA foreign_keys",
            ))
            .await?
            .map(|row| row.try_get_by_index::<i64>(0))
            .transpose()?
            .unwrap_or(0);
        if on != 0 {
            return Err(DbErr::Migration(
                "m0025_board_task_attach must run with foreign keys off; dropping board_tasks would cascade into board_task_reviews"
                    .into(),
            ));
        }
        for statement in m0025_board_task_attach::sqlite_statements() {
            conn.execute_unprepared(&statement).await?;
        }
        let fk_rows = conn
            .query_all_raw(sea_orm::Statement::from_string(
                DbBackend::Sqlite,
                "PRAGMA foreign_key_check(\"board_task_reviews\")",
            ))
            .await?;
        if !fk_rows.is_empty() {
            return Err(DbErr::Migration(format!(
                "m0025_board_task_attach left {} broken foreign key(s) in board_task_reviews",
                fk_rows.len()
            )));
        }
        Ok(())
    }
}

pub struct M0026ClearRemoteAgentMessageSource;

impl MigrationName for M0026ClearRemoteAgentMessageSource {
    fn name(&self) -> &str {
        "m0026_clear_remote_agent_message_source"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for M0026ClearRemoteAgentMessageSource {
    fn use_transaction(&self) -> Option<bool> {
        Some(true)
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let conn = manager.get_connection();
        if conn.get_database_backend() != DbBackend::Sqlite {
            return Err(DbErr::Migration(
                "m0026_clear_remote_agent_message_source is rendered for SQLite only".into(),
            ));
        }
        for statement in m0026_clear_remote_agent_message_source::sqlite_statements() {
            conn.execute_unprepared(&statement).await?;
        }
        Ok(())
    }
}

pub struct M0027FixRemoteAgentToolCalls;

impl MigrationName for M0027FixRemoteAgentToolCalls {
    fn name(&self) -> &str {
        "m0027_fix_remote_agent_tool_calls"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for M0027FixRemoteAgentToolCalls {
    fn use_transaction(&self) -> Option<bool> {
        Some(true)
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let conn = manager.get_connection();
        if conn.get_database_backend() != DbBackend::Sqlite {
            return Err(DbErr::Migration(
                "m0027_fix_remote_agent_tool_calls is rendered for SQLite only".into(),
            ));
        }
        for statement in m0027_fix_remote_agent_tool_calls::sqlite_statements() {
            conn.execute_unprepared(&statement).await?;
        }
        Ok(())
    }
}

pub struct M0028ModelProfilePricingSource;

impl MigrationName for M0028ModelProfilePricingSource {
    fn name(&self) -> &str {
        "m0028_model_profile_pricing_source"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for M0028ModelProfilePricingSource {
    fn use_transaction(&self) -> Option<bool> {
        Some(true)
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let conn = manager.get_connection();
        if conn.get_database_backend() != DbBackend::Sqlite {
            return Err(DbErr::Migration(
                "m0028_model_profile_pricing_source is rendered for SQLite only".into(),
            ));
        }
        for statement in m0028_model_profile_pricing_source::sqlite_statements() {
            conn.execute_unprepared(&statement).await?;
        }
        Ok(())
    }
}

pub struct M0029ModelProfileDerivedCapabilities;

impl MigrationName for M0029ModelProfileDerivedCapabilities {
    fn name(&self) -> &str {
        "m0029_model_profile_derived_capabilities"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for M0029ModelProfileDerivedCapabilities {
    fn use_transaction(&self) -> Option<bool> {
        Some(true)
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let conn = manager.get_connection();
        if conn.get_database_backend() != DbBackend::Sqlite {
            return Err(DbErr::Migration(
                "m0029_model_profile_derived_capabilities is rendered for SQLite only".into(),
            ));
        }
        for statement in m0029_model_profile_derived_capabilities::sqlite_statements() {
            conn.execute_unprepared(&statement).await?;
        }
        Ok(())
    }
}

pub struct M0030ConversationTools;

impl MigrationName for M0030ConversationTools {
    fn name(&self) -> &str {
        "m0030_conversation_tools"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for M0030ConversationTools {
    fn use_transaction(&self) -> Option<bool> {
        Some(true)
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let conn = manager.get_connection();
        if conn.get_database_backend() != DbBackend::Sqlite {
            return Err(DbErr::Migration(
                "m0030_conversation_tools is rendered for SQLite only".into(),
            ));
        }
        for statement in m0030_conversation_tools::sqlite_statements() {
            conn.execute_unprepared(&statement).await?;
        }
        Ok(())
    }
}

pub struct M0031BoardReviewProvider;

impl MigrationName for M0031BoardReviewProvider {
    fn name(&self) -> &str {
        "m0031_board_review_provider"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for M0031BoardReviewProvider {
    fn use_transaction(&self) -> Option<bool> {
        Some(true)
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let conn = manager.get_connection();
        if conn.get_database_backend() != DbBackend::Sqlite {
            return Err(DbErr::Migration(
                "m0031_board_review_provider is rendered for SQLite only".into(),
            ));
        }
        for statement in m0031_board_review_provider::sqlite_statements() {
            conn.execute_unprepared(&statement).await?;
        }
        Ok(())
    }
}

pub struct M0032ForeignKeyAndHotPathIndexes;

impl MigrationName for M0032ForeignKeyAndHotPathIndexes {
    fn name(&self) -> &str {
        "m0032_foreign_key_and_hot_path_indexes"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for M0032ForeignKeyAndHotPathIndexes {
    fn use_transaction(&self) -> Option<bool> {
        Some(true)
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let conn = manager.get_connection();
        if conn.get_database_backend() != DbBackend::Sqlite {
            return Err(DbErr::Migration(
                "m0032_foreign_key_and_hot_path_indexes is rendered for SQLite only".into(),
            ));
        }
        for statement in m0032_foreign_key_and_hot_path_indexes::sqlite_statements() {
            conn.execute_unprepared(&statement).await?;
        }
        Ok(())
    }
}

/// One schema object of a migration, held before rendering.
#[derive(Debug, Clone)]
pub enum Object {
    Table(TableCreateStatement),
    Index(IndexCreateStatement),
    /// backend: sqlite-only — text sea-query has no builder for (triggers).
    Sqlite(String),
}

/// Renders `objects` as the statements SQLite runs, in order.
pub fn render_sqlite(objects: &[Object]) -> Vec<String> {
    objects
        .iter()
        .map(|object| match object {
            Object::Table(table) => table.to_string(SqliteQueryBuilder),
            Object::Index(index) => index.to_string(SqliteQueryBuilder),
            Object::Sqlite(sql) => sql.clone(),
        })
        .collect()
}

// The vocabulary the generated migration is written in. Small on purpose: a
// reader of `m0001_baseline.rs` should see the schema, not sea-query.

pub(crate) fn table(name: &'static str) -> TableCreateStatement {
    Table::create().table(name).to_owned()
}

pub(crate) fn text(name: &'static str) -> ColumnDef {
    ColumnDef::new(name).text().to_owned()
}

pub(crate) fn integer(name: &'static str) -> ColumnDef {
    ColumnDef::new(name).integer().to_owned()
}

pub(crate) fn big_int(name: &'static str) -> ColumnDef {
    ColumnDef::new(name).big_integer().to_owned()
}

pub(crate) fn double(name: &'static str) -> ColumnDef {
    ColumnDef::new(name).double().to_owned()
}

pub(crate) fn blob(name: &'static str) -> ColumnDef {
    ColumnDef::new(name).blob().to_owned()
}

/// `FOREIGN KEY (columns) REFERENCES table (to) ON DELETE action`. Only
/// `ON DELETE` is ever set; every foreign key here leaves `ON UPDATE` at the
/// default.
pub(crate) fn fk(
    columns: &[&'static str],
    references: &'static str,
    to: &[&'static str],
    on_delete: ForeignKeyAction,
) -> ForeignKeyCreateStatement {
    let mut key = ForeignKey::create();
    for column in columns {
        key.from_col(*column);
    }
    key.to_tbl(references);
    for column in to {
        key.to_col(*column);
    }
    if !matches!(on_delete, ForeignKeyAction::NoAction) {
        key.on_delete(on_delete);
    }
    key.to_owned()
}

/// A table-level `UNIQUE (columns)` constraint.
pub(crate) fn unique(columns: &[&'static str]) -> IndexCreateStatement {
    let mut index = Index::create();
    index.unique();
    for column in columns {
        index.col(*column);
    }
    index.to_owned()
}

/// A table-level `PRIMARY KEY (columns)`.
pub(crate) fn key(columns: &[&'static str]) -> IndexCreateStatement {
    let mut index = Index::create();
    for column in columns {
        index.col(*column);
    }
    index.to_owned()
}

/// A `CHECK` expression. backend: sqlite-only — the text is passed through.
pub(crate) fn check(expression: &'static str) -> Expr {
    Expr::cust(expression)
}

pub(crate) fn t(statement: &mut TableCreateStatement) -> Object {
    Object::Table(statement.to_owned())
}

/// `CREATE [UNIQUE] INDEX name ON table (columns) [WHERE filter]`. The filter,
/// when there is one, is passed through: backend: sqlite-only.
pub(crate) fn index(
    name: &'static str,
    on: &'static str,
    columns: &[(&'static str, IndexOrder)],
    is_unique: bool,
    filter: Option<&'static str>,
) -> Object {
    let mut index = Index::create();
    index.name(name).table(on);
    if is_unique {
        index.unique();
    }
    for (column, order) in columns {
        index.col((*column, order.clone()));
    }
    if let Some(filter) = filter {
        index.and_where(Expr::cust(filter));
    }
    Object::Index(index.to_owned())
}

/// A trigger, verbatim. backend: sqlite-only.
pub(crate) fn trigger(sql: &'static str) -> Object {
    Object::Sqlite(sql.to_owned())
}
