//! Retire the `tool_categories` table and `custom_tools.category_id`.
//!
//! Tool categories were seeded with four built-in rows that the UI fetched and
//! discarded (`void cats`) while always saving `category_id: null`. Removing
//! both the column and the table eliminates the unused seed, entity, ops and
//! IPC surface.
//!
//! SQLite cannot `ALTER TABLE ... DROP COLUMN` a column carrying a foreign key
//! constraint, so `custom_tools` is rebuilt without `category_id` while
//! foreign keys are off. PostgreSQL drops the column in place via `ALTER TABLE`.
//!
//! backend: sqlite-only — the table rebuild is SQLite's way of removing a
//! foreign-key column; PostgreSQL uses `ALTER TABLE ... DROP COLUMN` in
//! `pg_text.rs`.

/// The statements SQLite runs, in order. They must run with foreign keys off
/// to stay consistent with the other table-rebuild migrations.
pub fn sqlite_statements() -> Vec<String> {
    vec![
        r#"CREATE TABLE "custom_tools_m0021" ( "id" text NOT NULL PRIMARY KEY, "name" text NOT NULL, "description" text NOT NULL, "parameters_schema" text NOT NULL DEFAULT '{"type":"object","properties":{}}', "command" text NOT NULL, "args_template" text, "working_directory" text, "timeout_ms" integer DEFAULT 30000, "permission" text NOT NULL DEFAULT 'ask', "is_enabled" integer NOT NULL DEFAULT 1, "sort_order" integer NOT NULL DEFAULT 0, "created_at" integer NOT NULL, "updated_at" integer NOT NULL, "execution" text, UNIQUE ("name") )"#.to_owned(),
        r#"INSERT INTO "custom_tools_m0021" ("id", "name", "description", "parameters_schema", "command", "args_template", "working_directory", "timeout_ms", "permission", "is_enabled", "sort_order", "created_at", "updated_at", "execution") SELECT "id", "name", "description", "parameters_schema", "command", "args_template", "working_directory", "timeout_ms", "permission", "is_enabled", "sort_order", "created_at", "updated_at", "execution" FROM "custom_tools""#.to_owned(),
        r#"DROP TABLE "custom_tools""#.to_owned(),
        r#"ALTER TABLE "custom_tools_m0021" RENAME TO "custom_tools""#.to_owned(),
        r#"DROP TABLE "tool_categories""#.to_owned(),
    ]
}

#[cfg(test)]
mod tests {
    use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, Statement};
    use sea_orm_migration::{MigrationTrait, MigratorTrait};

    use super::super::{
        M0001Baseline, M0002SkillKeys, M0003BackgroundTasks, M0004FrozenStickers, M0005BoardTasks,
        M0006LocalInferenceBackend, M0007CompactKeepRecentTokens, M0008McpDisabledTools, M0009ReadableMimeOverrides,
        M0010StreamTiming, M0011CustomToolExecution, M0012ManyToManyModels, M0013MediaGenerations,
        M0014EmojiEmbeddings, M0015CacheTtlAndLifecycle, M0016GeneralizeChannelSources, M0017McpToolPolicies,
        M0018DreamMemory, M0019TurnSequence, M0020DropToolPresets,
    };
    use crate::db::sea::{bridge, memory_connection};

    struct ThroughM0020;

    #[async_trait::async_trait]
    impl MigratorTrait for ThroughM0020 {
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
            ]
        }
    }

    async fn before() -> DatabaseConnection {
        let conn = memory_connection().await;
        conn.execute_unprepared("PRAGMA foreign_keys = OFF").await.unwrap();
        bridge::migrate_with::<ThroughM0020>(&conn).await.unwrap();
        conn.execute_unprepared(
            r#"INSERT INTO tool_categories (id, name, sort_order, created_at)
                   VALUES ('cat_coding', 'Coding', 0, 1);
               INSERT INTO custom_tools (id, name, description, category_id, command, execution, permission, is_enabled, sort_order, created_at, updated_at)
                   VALUES ('t1', 'echo_tool', 'Echo', 'cat_coding', 'echo', '{"kind":"executable","program":"echo","args":[]}', 'ask', 1, 0, 10, 20);"#,
        )
        .await
        .unwrap();
        conn
    }

    #[tokio::test]
    async fn drops_tool_categories_and_category_id_while_preserving_custom_tools() {
        let conn = before().await;
        bridge::migrate(&conn).await.unwrap();

        let table = conn
            .query_all_raw(Statement::from_string(
                DbBackend::Sqlite,
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'tool_categories'",
            ))
            .await
            .unwrap();
        assert!(table.is_empty());

        assert!(
            conn.execute_unprepared("SELECT category_id FROM custom_tools LIMIT 1")
                .await
                .is_err()
        );

        let row = conn
            .query_one_raw(Statement::from_string(
                DbBackend::Sqlite,
                "SELECT id, name, command, execution FROM custom_tools WHERE id = 't1'",
            ))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.try_get::<String>("", "name").unwrap(), "echo_tool");
        assert_eq!(row.try_get::<String>("", "command").unwrap(), "echo");
        assert!(row.try_get::<Option<String>>("", "execution").unwrap().is_some());

        // UNIQUE(name) still enforced after rebuild.
        assert!(
            conn.execute_unprepared(
                "INSERT INTO custom_tools (id, name, description, command, created_at, updated_at) \
                 VALUES ('t2', 'echo_tool', 'Dup', 'echo', 1, 1)"
            )
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn refuses_to_run_with_foreign_keys_enabled() {
        let conn = before().await;
        conn.execute_unprepared("PRAGMA foreign_keys = ON").await.unwrap();
        let err = bridge::migrate(&conn).await.unwrap_err().to_string();
        assert!(err.contains("foreign keys off"), "{err}");
    }
}
