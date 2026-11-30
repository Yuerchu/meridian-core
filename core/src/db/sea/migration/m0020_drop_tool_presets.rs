//! Retire the `tool_presets` table and `assistants.tool_preset_id`.
//!
//! Tool presets were a fixed seed of three early tool lists with no editor UI
//! and no CRUD callers. Assistants already carry `enabled_tools` for explicit
//! allow-lists (or `NULL` for all tools), so this migration folds any existing
//! preset selection into `assistants.enabled_tools` and drops both the column
//! and the table.
//!
//! SQLite cannot `ALTER TABLE ... DROP COLUMN` a column carrying a foreign key
//! constraint, so `assistants` is rebuilt without `tool_preset_id` while
//! foreign keys are off, matching `m0002_skill_keys`. PostgreSQL drops the
//! column in place via `ALTER TABLE`.
//!
//! backend: sqlite-only — the table rebuild is SQLite's way of removing a
//! foreign-key column; PostgreSQL uses `ALTER TABLE ... DROP COLUMN` in
//! `pg_text.rs`.

/// The statements SQLite runs, in order. They must run with foreign keys off:
/// with them on, `DROP TABLE assistants` would fire `ON DELETE CASCADE` on
/// `skill_bindings_assistant` / `assistant_emoji_packs` and `ON DELETE SET NULL`
/// on `conversations` / `projects`. `M0020DropToolPresets::up` refuses a
/// connection with foreign keys on.
pub fn sqlite_statements() -> Vec<String> {
    vec![
        // Preserve any assistant that selected a preset: previously a preset
        // won over `enabled_tools`, so copying `tool_names` keeps the exact
        // same allow-list after the preset table is removed.
        r#"UPDATE "assistants" SET "enabled_tools" = (SELECT "tool_names" FROM "tool_presets" WHERE "tool_presets"."id" = "assistants"."tool_preset_id") WHERE "tool_preset_id" IS NOT NULL AND EXISTS (SELECT 1 FROM "tool_presets" WHERE "tool_presets"."id" = "assistants"."tool_preset_id")"#.to_owned(),
        r#"CREATE TABLE "assistants_m0020" ( "id" text NOT NULL PRIMARY KEY, "name" text NOT NULL, "description" text, "avatar" text, "system_prompt" text NOT NULL DEFAULT '', "provider_id" text, "model_id" text, "temperature" double, "top_p" double, "max_tokens" integer, "is_default" integer NOT NULL DEFAULT 0, "sort_order" integer NOT NULL DEFAULT 0, "created_at" integer NOT NULL, "updated_at" integer NOT NULL, "context_limit" integer NOT NULL DEFAULT 128000, "enabled_tools" text, "thinking_enabled" integer NOT NULL DEFAULT 0, "thinking_budget" integer, "auto_compact_enabled" integer NOT NULL DEFAULT 0, "compact_keep_recent_tokens" integer NOT NULL DEFAULT 20000, "logical_model_id" text, "deployment_id" text, "cache_ttl" text, "cache_expiry_policy" text NOT NULL DEFAULT 'compact', "cache_max_warm_count" integer NOT NULL DEFAULT 3, "cache_compact_min_tokens" integer NOT NULL DEFAULT 40000, FOREIGN KEY ("provider_id") REFERENCES "providers" ("id") ON DELETE SET NULL )"#.to_owned(),
        r#"INSERT INTO "assistants_m0020" ("id", "name", "description", "avatar", "system_prompt", "provider_id", "model_id", "temperature", "top_p", "max_tokens", "is_default", "sort_order", "created_at", "updated_at", "context_limit", "enabled_tools", "thinking_enabled", "thinking_budget", "auto_compact_enabled", "compact_keep_recent_tokens", "logical_model_id", "deployment_id", "cache_ttl", "cache_expiry_policy", "cache_max_warm_count", "cache_compact_min_tokens") SELECT "id", "name", "description", "avatar", "system_prompt", "provider_id", "model_id", "temperature", "top_p", "max_tokens", "is_default", "sort_order", "created_at", "updated_at", "context_limit", "enabled_tools", "thinking_enabled", "thinking_budget", "auto_compact_enabled", "compact_keep_recent_tokens", "logical_model_id", "deployment_id", "cache_ttl", "cache_expiry_policy", "cache_max_warm_count", "cache_compact_min_tokens" FROM "assistants""#.to_owned(),
        r#"DROP TABLE "assistants""#.to_owned(),
        r#"ALTER TABLE "assistants_m0020" RENAME TO "assistants""#.to_owned(),
        r#"DROP TABLE "tool_presets""#.to_owned(),
    ]
}

/// The tables with foreign keys onto `assistants`, verified before the
/// transaction commits.
pub const CHECKED_TABLES: &[&str] = &[
    "conversations",
    "projects",
    "assistant_emoji_packs",
    "skill_bindings_assistant",
];

#[cfg(test)]
mod tests {
    use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, Statement};
    use sea_orm_migration::{MigrationTrait, MigratorTrait};

    use super::super::{
        M0001Baseline, M0002SkillKeys, M0003BackgroundTasks, M0004FrozenStickers, M0005BoardTasks,
        M0006LocalInferenceBackend, M0007CompactKeepRecentTokens, M0008McpDisabledTools, M0009ReadableMimeOverrides,
        M0010StreamTiming, M0011CustomToolExecution, M0012ManyToManyModels, M0013MediaGenerations,
        M0014EmojiEmbeddings, M0015CacheTtlAndLifecycle, M0016GeneralizeChannelSources, M0017McpToolPolicies,
        M0018DreamMemory, M0019TurnSequence,
    };
    use crate::db::sea::{bridge, memory_connection};

    struct ThroughM0019;

    #[async_trait::async_trait]
    impl MigratorTrait for ThroughM0019 {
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
            ]
        }
    }

    async fn before() -> DatabaseConnection {
        let conn = memory_connection().await;
        conn.execute_unprepared("PRAGMA foreign_keys = OFF").await.unwrap();
        bridge::migrate_with::<ThroughM0019>(&conn).await.unwrap();
        conn.execute_unprepared(
            r#"INSERT INTO tool_presets (id, name, tool_names, is_builtin, sort_order, created_at, updated_at)
                   VALUES ('preset_research', 'Research', '["read_file","glob"]', 1, 0, 1, 1);
               INSERT INTO assistants (id, name, system_prompt, enabled_tools, tool_preset_id, created_at, updated_at)
                   VALUES ('a_preset', 'PresetUser', 'p', '["write_file"]', 'preset_research', 10, 20),
                          ('a_custom', 'CustomUser', 'c', '["read_file"]', NULL, 10, 20),
                          ('a_all', 'AllUser', 'a', NULL, NULL, 10, 20);
               INSERT INTO skills (dir_name, llm_name, llm_description, display_name, created_at, updated_at)
                   VALUES ('ok', 'ok', 'd', 'Ok', 1, 1);
               INSERT INTO skill_bindings_assistant (assistant_id, dir_name) VALUES ('a_preset', 'ok');
               INSERT INTO conversations (id, assistant_id, created_at, updated_at)
                   VALUES ('c1', 'a_preset', 1, 1);"#,
        )
        .await
        .unwrap();
        conn
    }

    #[tokio::test]
    async fn backfills_enabled_tools_drops_presets_and_preserves_references() {
        let conn = before().await;
        bridge::migrate(&conn).await.unwrap();

        // Preset table is gone.
        let preset_table = conn
            .query_all_raw(Statement::from_string(
                DbBackend::Sqlite,
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'tool_presets'",
            ))
            .await
            .unwrap();
        assert!(preset_table.is_empty());

        // Column `tool_preset_id` is gone.
        assert!(
            conn.execute_unprepared("SELECT tool_preset_id FROM assistants LIMIT 1")
                .await
                .is_err()
        );

        // `a_preset` inherits its preset's tool_names; others stay untouched.
        let rows = conn
            .query_all_raw(Statement::from_string(
                DbBackend::Sqlite,
                "SELECT id, enabled_tools FROM assistants ORDER BY id",
            ))
            .await
            .unwrap();
        let got: Vec<(String, Option<String>)> = rows
            .into_iter()
            .map(|r| (r.try_get("", "id").unwrap(), r.try_get("", "enabled_tools").unwrap()))
            .collect();
        assert_eq!(
            got,
            vec![
                ("a_all".into(), None),
                ("a_custom".into(), Some(r#"["read_file"]"#.into())),
                ("a_preset".into(), Some(r#"["read_file","glob"]"#.into())),
            ]
        );

        // Dependent tables were not cascaded or cleared.
        let binding = conn
            .query_one_raw(Statement::from_string(
                DbBackend::Sqlite,
                "SELECT assistant_id FROM skill_bindings_assistant WHERE dir_name = 'ok'",
            ))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(binding.try_get::<String>("", "assistant_id").unwrap(), "a_preset");

        let conv = conn
            .query_one_raw(Statement::from_string(
                DbBackend::Sqlite,
                "SELECT assistant_id FROM conversations WHERE id = 'c1'",
            ))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            conv.try_get::<Option<String>>("", "assistant_id").unwrap().as_deref(),
            Some("a_preset")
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
