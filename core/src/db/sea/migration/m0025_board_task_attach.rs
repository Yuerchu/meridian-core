//! Allow attaching existing conversations to the agent board without creating
//! a dedicated git worktree:
//!
//! - Widens `board_tasks.source` from `('local')` to `('local', 'attached')`.
//! - Adds `board_tasks.attached_notified_at` (last column, matching PostgreSQL
//!   `ALTER TABLE ... ADD COLUMN`) to track one-shot delivery of the board
//!   attachment context notice to hosted ACP sessions.

/// The statements SQLite runs for this migration, in order.
pub fn sqlite_statements() -> Vec<String> {
    vec![
        // Rebuild `board_tasks` to widen `source` and add `attached_notified_at`.
        // Keep `attached_notified_at` last so column order matches PostgreSQL's
        // `ALTER TABLE ... ADD COLUMN`.
        "CREATE TABLE \"board_tasks_m0025\" ( \
           \"id\" text NOT NULL PRIMARY KEY, \
           \"project_id\" text NOT NULL, \
           \"conversation_id\" text, \
           \"source\" text NOT NULL, \
           \"title\" text NOT NULL, \
           \"request\" text, \
           \"stage\" text NOT NULL, \
           \"position\" integer NOT NULL, \
           \"agent_kind\" text, \
           \"worktree_path\" text, \
           \"created_at\" integer NOT NULL, \
           \"updated_at\" integer NOT NULL, \
           \"worktree_removed_at\" integer, \
           \"acp_agent_id\" text, \
           \"attached_notified_at\" integer, \
           FOREIGN KEY (\"project_id\") REFERENCES \"projects\" (\"id\") ON DELETE CASCADE, \
           FOREIGN KEY (\"conversation_id\") REFERENCES \"conversations\" (\"id\") ON DELETE SET NULL, \
           FOREIGN KEY (\"acp_agent_id\") REFERENCES \"acp_agents\" (\"id\") ON DELETE SET NULL, \
           CHECK (source IN ('local', 'attached')), \
           CHECK (stage IN ('backlog', 'running', 'review', 'done')), \
           CHECK (agent_kind IN ('native', 'acp')) \
         )"
        .into(),
        "INSERT INTO \"board_tasks_m0025\" \
         (\"id\", \"project_id\", \"conversation_id\", \"source\", \"title\", \"request\", \"stage\", \"position\", \
          \"agent_kind\", \"worktree_path\", \"created_at\", \"updated_at\", \"worktree_removed_at\", \
          \"acp_agent_id\", \"attached_notified_at\") \
         SELECT \"id\", \"project_id\", \"conversation_id\", \"source\", \"title\", \"request\", \"stage\", \
                \"position\", \"agent_kind\", \"worktree_path\", \"created_at\", \"updated_at\", \
                \"worktree_removed_at\", \"acp_agent_id\", NULL \
         FROM \"board_tasks\""
            .into(),
        "DROP TABLE \"board_tasks\"".into(),
        "ALTER TABLE \"board_tasks_m0025\" RENAME TO \"board_tasks\"".into(),
        "CREATE INDEX \"idx_board_tasks_stage\" ON \"board_tasks\" (\"stage\" ASC, \"position\" ASC)".into(),
        "CREATE UNIQUE INDEX \"idx_board_tasks_conversation\" ON \"board_tasks\" (\"conversation_id\" ASC)".into(),
    ]
}

#[cfg(test)]
mod tests {
    use sea_orm::{ConnectionTrait, Database, DbBackend, Statement};

    #[tokio::test]
    async fn rebuilds_board_tasks_preserving_reviews_and_allowing_attached_source() {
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
            "INSERT INTO projects (id, name, path, created_at, updated_at) VALUES ('p1', 'repo', '/repo', 1, 1); \
             INSERT INTO conversations (id, project_id, created_at, updated_at) VALUES ('c1', 'p1', 1, 1), ('c2', 'p1', 1, 1), ('r1', 'p1', 1, 1); \
             INSERT INTO board_tasks (id, project_id, conversation_id, source, title, stage, position, agent_kind, worktree_path, created_at, updated_at) \
             VALUES ('b1', 'p1', 'c1', 'local', 'existing', 'running', 0, 'native', '/repo.worktrees/b1', 1, 1); \
             INSERT INTO board_task_reviews (id, task_id, conversation_id, kind, generation, status, agent_kind, worktree_path, created_at, updated_at) \
             VALUES ('rev1', 'b1', 'r1', 'pair', 1, 'running', 'native', '/repo.worktrees/b1', 1, 1)",
        )
        .await
        .unwrap();

        for sql in super::sqlite_statements() {
            db.execute_unprepared(&sql).await.unwrap();
        }
        db.execute_unprepared("PRAGMA foreign_keys = ON").await.unwrap();

        let fk_issues = db
            .query_all_raw(Statement::from_string(
                DbBackend::Sqlite,
                "PRAGMA foreign_key_check(\"board_task_reviews\")",
            ))
            .await
            .unwrap();
        assert!(fk_issues.is_empty(), "board_task_reviews FK broke after rebuild");

        // Attached source is now accepted with NULL worktree and optional attached_notified_at.
        db.execute_unprepared(
            "INSERT INTO board_tasks (id, project_id, conversation_id, source, title, stage, position, agent_kind, created_at, updated_at, attached_notified_at) \
             VALUES ('b2', 'p1', 'c2', 'attached', 'imported', 'running', 1, 'acp', 2, 2, NULL)",
        )
        .await
        .unwrap();

        // Unknown source values are still rejected by CHECK.
        let bad = db
            .execute_unprepared(
                "INSERT INTO board_tasks (id, project_id, source, title, stage, position, created_at, updated_at) \
                 VALUES ('b3', 'p1', 'bogus', 'bad', 'backlog', 0, 3, 3)",
            )
            .await;
        assert!(bad.is_err());
    }
}
