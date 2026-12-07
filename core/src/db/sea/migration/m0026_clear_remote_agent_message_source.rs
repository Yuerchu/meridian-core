//! Clear invalid `messages.source = 'remote_agent'` rows written by early
//! remote-agent sessions and reconciliation.
//!
//! `messages.source` records user-input modality (`voice` / `shell`) or
//! internal `context` tags, not the conversation's agent kind (which lives on
//! `conversations.agent_kind = 'remote_agent'`). `MessageInfoResponse` rejects
//! unknown public sources on read, so any pre-existing `'remote_agent'` rows
//! would permanently fail to load without this cleanup.

/// The statements SQLite runs for this migration, in order.
pub fn sqlite_statements() -> Vec<String> {
    vec!["UPDATE \"messages\" SET \"source\" = NULL WHERE \"source\" = 'remote_agent'".into()]
}

#[cfg(test)]
mod tests {
    use sea_orm::{ConnectionTrait, Database, DbBackend, Statement};

    #[tokio::test]
    async fn clears_remote_agent_source_and_preserves_valid_sources() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.execute_unprepared("PRAGMA foreign_keys = OFF").await.unwrap();
        for sql in super::super::m0001_baseline::sqlite_statements() {
            db.execute_unprepared(&sql).await.unwrap();
        }
        db.execute_unprepared("PRAGMA foreign_keys = ON").await.unwrap();

        db.execute_unprepared(
            "INSERT INTO conversations (id, agent_kind, created_at, updated_at) VALUES ('c1', 'remote_agent', 1, 1); \
             INSERT INTO messages (id, conversation_id, role, content, created_at, source) VALUES \
               ('m1', 'c1', 'user', 'hi', 1, 'remote_agent'), \
               ('m2', 'c1', 'assistant', 'hello', 2, 'remote_agent'), \
               ('m3', 'c1', 'user', 'spoke', 3, 'voice'), \
               ('m4', 'c1', 'user', 'ls', 4, 'shell'), \
               ('m5', 'c1', 'context', 'mem', 5, 'memory|full|1.a|-|')",
        )
        .await
        .unwrap();

        for sql in super::sqlite_statements() {
            db.execute_unprepared(&sql).await.unwrap();
        }

        let rows = db
            .query_all_raw(Statement::from_string(
                DbBackend::Sqlite,
                "SELECT id, source FROM messages ORDER BY id",
            ))
            .await
            .unwrap();
        let pairs: Vec<(String, Option<String>)> = rows
            .into_iter()
            .map(|r| (r.try_get_by_index(0).unwrap(), r.try_get_by_index(1).unwrap()))
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("m1".into(), None),
                ("m2".into(), None),
                ("m3".into(), Some("voice".into())),
                ("m4".into(), Some("shell".into())),
                ("m5".into(), Some("memory|full|1.a|-|".into())),
            ]
        );
    }
}
