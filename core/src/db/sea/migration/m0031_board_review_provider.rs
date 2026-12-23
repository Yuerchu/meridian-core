//! Add explicit provider columns to `board_review_configs` and
//! `board_task_reviews` so native Kanban reviewers pin a complete
//! `(provider_id, model_id)` pair instead of a bare model name.

/// The statements SQLite runs for this migration, in order.
pub fn sqlite_statements() -> Vec<String> {
    vec![
        "ALTER TABLE \"board_review_configs\" ADD COLUMN \"pair_provider_id\" text REFERENCES \"providers\" (\"id\") ON DELETE SET NULL"
            .into(),
        "ALTER TABLE \"board_review_configs\" ADD COLUMN \"final_provider_id\" text REFERENCES \"providers\" (\"id\") ON DELETE SET NULL"
            .into(),
        "ALTER TABLE \"board_task_reviews\" ADD COLUMN \"provider_id\" text REFERENCES \"providers\" (\"id\") ON DELETE SET NULL"
            .into(),
    ]
}

#[cfg(test)]
mod tests {
    use sea_orm::{ConnectionTrait, Database, DbBackend, Statement};

    #[tokio::test]
    async fn adds_nullable_provider_fks_with_set_null_on_delete() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.execute_unprepared("PRAGMA foreign_keys = OFF").await.unwrap();
        for sql in super::super::m0001_baseline::sqlite_statements() {
            db.execute_unprepared(&sql).await.unwrap();
        }
        for sql in super::super::m0003_background_tasks::sqlite_statements() {
            db.execute_unprepared(&sql).await.unwrap();
        }
        for sql in super::super::m0005_board_tasks::sqlite_statements() {
            db.execute_unprepared(&sql).await.unwrap();
        }
        for sql in super::super::m0023_acp_agents::sqlite_statements() {
            db.execute_unprepared(&sql).await.unwrap();
        }
        for sql in super::super::m0024_board_task_reviews::sqlite_statements() {
            db.execute_unprepared(&sql).await.unwrap();
        }

        db.execute_unprepared(
            "INSERT INTO providers (id, name, provider_type, base_url, is_enabled, sort_order, created_at, updated_at) \
             VALUES ('prov-1', 'OpenAI', 'openai', 'https://api.openai.com/v1', 1, 0, 1, 1)",
        )
        .await
        .unwrap();
        db.execute_unprepared(
            "INSERT INTO board_review_configs (id, project_id, pair_agent_kind, pair_model, lark_notify_enabled, lark_notify_after_secs, updated_at) \
             VALUES ('global', NULL, 'native', 'gpt-legacy', 0, 180, 1)",
        )
        .await
        .unwrap();

        for sql in super::sqlite_statements() {
            db.execute_unprepared(&sql).await.unwrap();
        }

        db.execute_unprepared("PRAGMA foreign_keys = ON").await.unwrap();

        // Pre-existing row survives with NULL provider columns.
        let row = db
            .query_one_raw(Statement::from_string(
                DbBackend::Sqlite,
                "SELECT pair_provider_id, final_provider_id, pair_model FROM board_review_configs WHERE id = 'global'",
            ))
            .await
            .unwrap()
            .unwrap();
        let pair_p: Option<String> = row.try_get_by_index(0).unwrap();
        let final_p: Option<String> = row.try_get_by_index(1).unwrap();
        let pair_m: Option<String> = row.try_get_by_index(2).unwrap();
        assert_eq!(pair_p, None);
        assert_eq!(final_p, None);
        assert_eq!(pair_m.as_deref(), Some("gpt-legacy"));

        // Setting a valid provider succeeds; deleting that provider nulls the FK.
        db.execute_unprepared(
            "UPDATE board_review_configs SET pair_provider_id = 'prov-1', final_provider_id = 'prov-1' WHERE id = 'global'",
        )
        .await
        .unwrap();
        db.execute_unprepared("DELETE FROM providers WHERE id = 'prov-1'")
            .await
            .unwrap();

        let after_delete = db
            .query_one_raw(Statement::from_string(
                DbBackend::Sqlite,
                "SELECT pair_provider_id, final_provider_id FROM board_review_configs WHERE id = 'global'",
            ))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after_delete.try_get_by_index::<Option<String>>(0).unwrap(), None);
        assert_eq!(after_delete.try_get_by_index::<Option<String>>(1).unwrap(), None);

        // Bogus provider id is rejected by the FK.
        let bad = db
            .execute_unprepared("UPDATE board_review_configs SET pair_provider_id = 'missing' WHERE id = 'global'")
            .await;
        assert!(bad.is_err());
    }
}
