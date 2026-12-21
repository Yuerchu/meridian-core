//! Production PostgreSQL migrations and the disposable-schema test harness.
//!
//! `MERIDIAN_PG_URL` must name a disposable database: a test process drops
//! leftover `t_…` schemas at startup. Production hosts call [`migrate`] on a
//! connection whose `search_path` already names the target schema.

#[cfg(any(test, feature = "test-support"))]
use std::str::FromStr;

use sea_orm::{ConnectionTrait, DatabaseConnection, DbErr};
use sea_orm_migration::{MigrationName, MigrationTrait, MigratorTrait, SchemaManager};
#[cfg(any(test, feature = "test-support"))]
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
#[cfg(any(test, feature = "test-support"))]
use tokio::sync::OnceCell;

use super::{BASELINE_NAME, pg_text};

/// Which core tables a PostgreSQL host needs. `Server` is deliberately an
/// allowlist: a future migration must make an explicit hosting decision rather
/// than silently putting a desktop-only table in every user schema.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TableSet {
    All,
    Server,
}

const SERVER_TABLES: &[&str] = &[
    "assistants",
    "audit_messages",
    "cached_models",
    "composer_drafts",
    "conversation_tool_sets",
    "conversation_tools",
    "conversations",
    "dream_runs",
    "dream_watermarks",
    "mcp_servers",
    "media_generations",
    "memories",
    "memory_proposals",
    "memory_subjects",
    "message_context_items",
    "messages",
    "model_configs",
    "model_profiles",
    "preferences",
    "projects",
    "providers",
    "queued_prompt_context_items",
    "queued_prompts",
    "redaction_rules",
    "skill_bindings_assistant",
    "skill_bindings_global",
    "skill_bindings_project",
    "skills",
    "todo_items",
    "todo_lists",
    "turns",
];

impl TableSet {
    pub fn includes(self, table: &str) -> bool {
        match self {
            // `tool_presets` (m0020) and `tool_categories` (m0021) were
            // retired; PostgreSQL never ships them so migrations stay
            // ALTER-only without `DROP TABLE`.
            Self::All => !matches!(table, "tool_presets" | "tool_categories"),
            Self::Server => SERVER_TABLES.contains(&table),
        }
    }
}

pub(super) const MIGRATION_NAMES: &[&str] = &[
    BASELINE_NAME,
    "m0002_skill_keys",
    "m0003_background_tasks",
    "m0004_frozen_stickers",
    "m0005_board_tasks",
    "m0006_local_inference_backend",
    "m0007_compact_keep_recent_tokens",
    "m0008_mcp_disabled_tools",
    "m0009_readable_mime_overrides",
    "m0010_stream_timing",
    "m0011_custom_tool_execution",
    "m0012_many_to_many_models",
    "m0013_media_generations",
    "m0014_emoji_embeddings",
    "m0015_cache_ttl_and_lifecycle",
    "m0016_generalize_channel_sources",
    "m0017_mcp_tool_policies",
    "m0018_dream_memory",
    "m0019_turn_sequence",
    "m0020_drop_tool_presets",
    "m0021_drop_tool_categories",
    "m0022_remote_agent_sessions",
    "m0023_acp_agents",
    "m0024_board_task_reviews",
    "m0025_board_task_attach",
    "m0026_clear_remote_agent_message_source",
    "m0027_fix_remote_agent_tool_calls",
    "m0028_model_profile_pricing_source",
    "m0029_model_profile_derived_capabilities",
    "m0030_conversation_tools",
];

struct PgMigration {
    name: &'static str,
    tables: TableSet,
}

impl MigrationName for PgMigration {
    fn name(&self) -> &str {
        self.name
    }
}

#[async_trait::async_trait]
impl MigrationTrait for PgMigration {
    fn use_transaction(&self) -> Option<bool> {
        Some(true)
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let conn = manager.get_connection();
        for statement in pg_text::statements(self.name, self.tables)? {
            conn.execute_unprepared(&statement)
                .await
                .map_err(|error| DbErr::Migration(format!("{} failed: {error}\n{statement}", self.name)))?;
        }
        Ok(())
    }
}

struct PgMigrator<const SERVER: bool>;

impl<const SERVER: bool> MigratorTrait for PgMigrator<SERVER> {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        MIGRATION_NAMES
            .iter()
            .map(|name| {
                Box::new(PgMigration {
                    name,
                    tables: if SERVER { TableSet::Server } else { TableSet::All },
                }) as Box<dyn MigrationTrait>
            })
            .collect()
    }
}

/// Applies the same migration names as SQLite, with PostgreSQL renderings.
/// The connection's `search_path` determines the schema; this function never
/// chooses or changes it.
pub async fn migrate(conn: &DatabaseConnection, tables: TableSet) -> Result<(), DbErr> {
    match tables {
        TableSet::All => PgMigrator::<false>::up(conn, None).await,
        TableSet::Server => PgMigrator::<true>::up(conn, None).await,
    }
}

#[cfg(any(test, feature = "test-support"))]
pub fn url() -> Option<String> {
    std::env::var("MERIDIAN_PG_URL").ok().filter(|u| !u.is_empty())
}

#[cfg(any(test, feature = "test-support"))]
async fn admin() -> DatabaseConnection {
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(&url().unwrap())
        .await
        .expect("connect admin");
    sea_orm::SqlxPostgresConnector::from_sqlx_postgres_pool(pool)
}

#[cfg(any(test, feature = "test-support"))]
static SWEEP: OnceCell<()> = OnceCell::const_new();

/// A schema cannot be dropped from Drop, which cannot await. Sweep once at the
/// start of a process instead of accumulating whole databases across runs.
#[cfg(any(test, feature = "test-support"))]
async fn sweep() {
    SWEEP
        .get_or_init(|| async {
            let conn = admin().await;
            let names = conn
                .query_all_raw(sea_orm::Statement::from_string(
                    sea_orm::DbBackend::Postgres,
                    "SELECT nspname FROM pg_namespace WHERE nspname LIKE 't\\_%'",
                ))
                .await
                .expect("list test schemas")
                .iter()
                .map(|row| row.try_get::<String>("", "nspname").expect("schema name"))
                .collect::<Vec<_>>();
            for name in &names {
                conn.execute_unprepared(&format!("DROP SCHEMA {name} CASCADE"))
                    .await
                    .expect("drop a leftover test schema");
            }
            if !names.is_empty() {
                eprintln!("dropped {} leftover test schema(s)", names.len());
            }
            conn.close().await.ok();
        })
        .await;
}

#[cfg(any(test, feature = "test-support"))]
async fn connect(schema: &str, max: u32) -> DatabaseConnection {
    let options = PgConnectOptions::from_str(&url().unwrap())
        .unwrap()
        .options([("search_path", schema)]);
    let pool = PgPoolOptions::new()
        .max_connections(max)
        .connect_with(options)
        .await
        .expect("connect test pool");
    sea_orm::SqlxPostgresConnector::from_sqlx_postgres_pool(pool)
}

/// Adds the S0d compatibility columns to every application table when the
/// PostgreSQL CI job sets `MERIDIAN_PG_TEST_X_COLUMNS=1`.
#[cfg(any(test, feature = "test-support"))]
async fn apply_compatibility_extensions(conn: &DatabaseConnection) {
    if std::env::var("MERIDIAN_PG_TEST_X_COLUMNS").as_deref() != Ok("1") {
        return;
    }
    let tables = conn
        .query_all_raw(sea_orm::Statement::from_string(
            sea_orm::DbBackend::Postgres,
            "SELECT table_name FROM information_schema.tables \
             WHERE table_schema = current_schema() AND table_type = 'BASE TABLE' \
             AND table_name <> 'seaql_migrations' ORDER BY table_name",
        ))
        .await
        .expect("list tables for x_ compatibility")
        .iter()
        .map(|row| row.try_get::<String>("", "table_name").expect("table name"))
        .collect::<Vec<_>>();
    for table in tables {
        // Mutation: removing DEFAULT 0 must make core INSERTs fail broadly.
        let sql = format!(
            "ALTER TABLE \"{table}\" ADD COLUMN x_note TEXT, \
             ADD COLUMN x_tier BIGINT NOT NULL DEFAULT 0"
        );
        conn.execute_unprepared(&sql)
            .await
            .unwrap_or_else(|error| panic!("x_ compatibility DDL for {table}: {error}"));
    }
}

/// A fully migrated test schema, followed by optional extension DDL. Server CI
/// uses the latter to prove its `x_` columns cannot break core operations.
#[cfg(any(test, feature = "test-support"))]
pub async fn from_ddl(extensions: Vec<String>, max: u32) -> super::super::cap::Db {
    fresh_with_extensions(TableSet::All, extensions, max).await
}

#[cfg(any(test, feature = "test-support"))]
pub async fn fresh(max: u32) -> super::super::cap::Db {
    from_ddl(Vec::new(), max).await
}

#[cfg(any(test, feature = "test-support"))]
pub async fn fresh_with_extensions(tables: TableSet, extensions: Vec<String>, max: u32) -> super::super::cap::Db {
    sweep().await;
    let schema = format!("t_{}", uuid::Uuid::new_v4().simple());
    let admin = admin().await;
    admin
        .execute_unprepared(&format!("CREATE SCHEMA {schema}"))
        .await
        .expect("create test schema");
    admin.close().await.ok();

    // Built the way a host builds it: migrated on a connection of its own,
    // then served from a shared pool whose connections see no schema until a
    // transaction scopes them. Every PostgreSQL test therefore runs through
    // the scope, and one that escapes it fails instead of passing.
    let pool = shared(max).await;
    let conn = pool
        .migration_connection(&schema)
        .await
        .expect("open the migration connection");
    migrate(&conn, tables)
        .await
        .unwrap_or_else(|error| panic!("migrating {schema}: {error}"));
    apply_compatibility_extensions(&conn).await;
    for statement in extensions {
        conn.execute_unprepared(&statement)
            .await
            .unwrap_or_else(|error| panic!("extension DDL in {schema}: {error}\n{statement}"));
    }
    conn.close().await.ok();
    pool.scoped(&schema)
        .unwrap_or_else(|error| panic!("scoping {schema}: {error}"))
}

/// A shared pool on the test database, as a host opens one.
#[cfg(any(test, feature = "test-support"))]
pub async fn shared(max: u32) -> super::super::pg_pool::SharedPgPool {
    let options = PgConnectOptions::from_str(&url().unwrap()).unwrap();
    super::super::pg_pool::SharedPgPool::connect(options, max)
        .await
        .expect("connect the shared test pool")
}

/// A migrated, empty schema by name, for tests that scope several `Db`s onto
/// one shared pool. Nothing in it beyond what the migrator builds.
#[cfg(any(test, feature = "test-support"))]
pub async fn fresh_schema(tables: TableSet) -> String {
    sweep().await;
    let schema = format!("t_{}", uuid::Uuid::new_v4().simple());
    let admin = admin().await;
    admin
        .execute_unprepared(&format!("CREATE SCHEMA {schema}"))
        .await
        .expect("create test schema");
    admin.close().await.ok();
    let conn = shared(1)
        .await
        .migration_connection(&schema)
        .await
        .expect("open the migration connection");
    migrate(&conn, tables)
        .await
        .unwrap_or_else(|error| panic!("migrating {schema}: {error}"));
    conn.close().await.ok();
    schema
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn postgres_migrator_covers_every_sqlite_migration() {
        let expected = crate::db::sea::migration::Migrator::migrations()
            .iter()
            .map(|migration| migration.name().to_owned())
            .collect::<Vec<_>>();
        let actual = PgMigrator::<false>::migrations()
            .iter()
            .map(|migration| migration.name().to_owned())
            .collect::<Vec<_>>();
        assert_eq!(actual, expected);
    }

    #[test]
    fn server_table_set_has_no_legacy_channel_or_desktop_tables() {
        for table in [
            "emojis",
            "emoji_packs",
            "voice_blobs",
            "voice_clips",
            "acp_sessions",
            "board_tasks",
            "journal_files",
            "plan_documents",
            "background_tasks",
        ] {
            assert!(!TableSet::Server.includes(table), "{table}");
        }
        for table in ["dream_runs", "skills", "media_generations", "turns"] {
            assert!(TableSet::Server.includes(table), "{table}");
        }
    }

    /// The scope is a constructor invariant, not a convention. Without this,
    /// `Db::new(pg_connection)` is a quiet way back to unscoped, unlocked
    /// READ COMMITTED writes.
    #[tokio::test]
    async fn postgres_pool_cannot_be_constructed_without_a_user_schema() {
        if url().is_none() {
            return;
        }
        let conn = admin().await;
        let bypass = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| crate::db::sea::cap::Db::new(conn)));
        assert!(bypass.is_err(), "Db::new accepted PostgreSQL without a user schema");
    }

    async fn sqlite_final_schema() -> crate::db::sea::introspect::Schema {
        let conn = crate::db::sea::memory_connection().await;
        conn.execute_unprepared("PRAGMA foreign_keys = OFF").await.unwrap();
        crate::db::sea::bridge::migrate(&conn).await.unwrap();
        crate::db::sea::introspect::Schema::read(&conn).await.unwrap()
    }

    #[tokio::test]
    async fn postgres_migrator_matches_the_sqlite_final_schema() {
        if url().is_none() {
            return;
        }
        let expected = sqlite_final_schema().await;
        let db = fresh(2).await;
        use crate::db::sea::cap::sealed::Access;
        let conn = db.conn().unwrap();
        let actual = crate::db::sea::migration::introspect_pg::read(conn).await.unwrap();
        crate::db::sea::migration::introspect_pg::assert_equivalent(&expected, &actual);

        // A second run is an upgrade check, not a request to recreate objects.
        let again = connect(db.schema().unwrap(), 1).await;
        migrate(&again, TableSet::All).await.unwrap();
    }

    #[tokio::test]
    async fn server_migrator_builds_exactly_its_allowlisted_tables() {
        if url().is_none() {
            return;
        }
        let db = fresh_with_extensions(TableSet::Server, Vec::new(), 2).await;
        use crate::db::sea::cap::sealed::Access;
        let schema = crate::db::sea::migration::introspect_pg::read(db.conn().unwrap())
            .await
            .unwrap();
        let mut actual = schema
            .tables
            .iter()
            .map(|table| table.name.as_str())
            .collect::<Vec<_>>();
        let mut expected = SERVER_TABLES.to_vec();
        actual.sort_unstable();
        expected.sort_unstable();
        assert_eq!(actual, expected);
    }

    #[tokio::test]
    async fn post_baseline_migration_constraints_are_enforced() {
        if url().is_none() {
            return;
        }
        use crate::db::sea::cap::sealed::Access;

        let db = fresh(1).await;
        let conn = db.conn().unwrap();
        for sql in [
            "INSERT INTO skills (dir_name, llm_name, llm_description, display_name, created_at, updated_at) \
             VALUES ('good-name', 'n', 'd', 'D', 1, 1)",
            "INSERT INTO providers (id, name, base_url, local_backend, created_at, updated_at) \
             VALUES ('local', 'Local', 'https://example.invalid', 'cpu', 1, 1)",
            "INSERT INTO dream_runs (id, scope_type, scope_id, status, \"trigger\", started_at) \
             VALUES ('dream-ok', 'project', 'p', 'done', 'auto', 1)",
        ] {
            conn.execute_unprepared(sql)
                .await
                .unwrap_or_else(|error| panic!("valid late-migration row refused: {error}\n{sql}"));
        }
        for (label, sql) in [
            (
                "skill slug with a leading dash",
                "INSERT INTO skills (dir_name, llm_name, llm_description, display_name, created_at, updated_at) \
                 VALUES ('-bad', 'n', 'd', 'D', 1, 1)",
            ),
            (
                "unknown local inference backend",
                "INSERT INTO providers (id, name, base_url, local_backend, created_at, updated_at) \
                 VALUES ('bad-local', 'Local', 'https://example.invalid', 'quantum', 1, 1)",
            ),
            (
                "unknown Dream status",
                "INSERT INTO dream_runs (id, scope_type, scope_id, status, \"trigger\", started_at) \
                 VALUES ('dream-bad-status', 'project', 'p', 'bogus', 'auto', 1)",
            ),
            (
                "unknown Dream trigger",
                "INSERT INTO dream_runs (id, scope_type, scope_id, status, \"trigger\", started_at) \
                 VALUES ('dream-bad-trigger', 'project', 'p', 'done', 'cron', 1)",
            ),
        ] {
            let error = conn
                .execute_unprepared(sql)
                .await
                .expect_err(&format!("PostgreSQL accepted {label}"))
                .to_string()
                .to_ascii_lowercase();
            assert!(error.contains("check constraint"), "{label}: {error}");
        }
    }

    /// Why extension columns must be nullable or carry a DEFAULT: a core INSERT
    /// names only the columns the entity knows, so a NOT NULL extension column
    /// without a default rejects every one of them. This is the failure mode
    /// `apply_compatibility_extensions` exists to rule out — dropping the
    /// `DEFAULT 0` there must turn the `MERIDIAN_PG_TEST_X_COLUMNS=1` CI pass red.
    #[tokio::test]
    async fn extension_column_without_a_default_breaks_core_inserts() {
        if url().is_none() {
            return;
        }
        use crate::db::sea::cap::sealed::Access;

        let db = from_ddl(
            vec!["ALTER TABLE skills ADD COLUMN x_required BIGINT NOT NULL".into()],
            1,
        )
        .await;
        let conn = db.conn().unwrap();
        let error = conn
            .execute_unprepared(
                "INSERT INTO skills (dir_name, llm_name, llm_description, display_name, created_at, updated_at) \
                 VALUES ('compat', 'n', 'd', 'D', 1, 1)",
            )
            .await
            .expect_err("a NOT NULL extension column without a DEFAULT did not break a core insert")
            .to_string()
            .to_ascii_lowercase();
        assert!(error.contains("null value"), "{error}");
    }

    #[tokio::test]
    async fn postgres_constraints_match_the_baseline_behavior_fixtures() {
        if url().is_none() {
            return;
        }
        use crate::db::sea::cap::sealed::Access;
        use crate::db::sea::equivalence_tests::{ACCEPTED, REFUSED, REFUSED_BY_A_KEY};

        let db = fresh(1).await;
        let conn = db.conn().unwrap();
        // The SQLite fixture suite runs these rows with foreign_keys=OFF so a
        // CHECK failure cannot be masked by an unrelated missing parent. The
        // disposable CI database's superuser can establish the same premise.
        conn.execute_unprepared("SET session_replication_role = 'replica'")
            .await
            .unwrap();
        for sql in ACCEPTED {
            conn.execute_unprepared(sql)
                .await
                .unwrap_or_else(|error| panic!("PostgreSQL refused a valid row: {error}\n{sql}"));
        }
        for (label, sql, kind) in REFUSED {
            let error = conn
                .execute_unprepared(sql)
                .await
                .expect_err(&format!("PostgreSQL accepted {label}"))
                .to_string()
                .to_ascii_lowercase();
            let expected = match *kind {
                "CHECK" => "check constraint",
                "NOT NULL" => "null value",
                "UNIQUE" => "duplicate key",
                other => panic!("unknown fixture constraint {other}"),
            };
            assert!(error.contains(expected), "{label}: {error}");
        }

        conn.execute_unprepared("SET session_replication_role = 'origin'")
            .await
            .unwrap();
        for (label, sql) in REFUSED_BY_A_KEY {
            let error = conn
                .execute_unprepared(sql)
                .await
                .expect_err(&format!("PostgreSQL accepted {label}"))
                .to_string()
                .to_ascii_lowercase();
            assert!(error.contains("foreign key constraint"), "{label}: {error}");
        }
    }
}
