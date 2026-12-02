//! `remote_agent_sessions` and `remote_message_links`: platform-neutral storage
//! for remote hosted agent conversations (adapter-agnostic) and deterministic
//! incremental message reconciliation anchors.

use sea_orm::sea_query::ForeignKeyAction::Cascade;
use sea_orm::sea_query::IndexOrder::Asc;

use super::{Object, big_int, check, fk, index, key, render_sqlite, t, table, text};

/// The statements SQLite runs for this migration, in order.
pub fn sqlite_statements() -> Vec<String> {
    render_sqlite(&objects())
}

#[rustfmt::skip]
pub(super) fn objects() -> Vec<Object> {
    vec![
        t(table("remote_agent_sessions")
            .col(text("conversation_id").not_null().primary_key())
            .col(text("adapter_kind").not_null())
            .col(text("remote_session_id").not_null())
            .col(text("remote_agent_id").not_null())
            .col(text("remote_agent_name").not_null())
            .col(text("cwd").not_null())
            .col(big_int("last_synced_sequence"))
            .col(big_int("last_synced_message_count").not_null().default(0))
            .col(text("adapter_state_json"))
            .col(big_int("created_at").not_null())
            .col(big_int("updated_at").not_null())
            .foreign_key(&mut fk(&["conversation_id"], "conversations", &["id"], Cascade))
            .check(check("adapter_state_json IS NULL OR json_valid(adapter_state_json)"))
            .check(check("last_synced_message_count >= 0"))
        ),
        index(
            "idx_remote_agent_sessions_adapter_remote",
            "remote_agent_sessions",
            &[("adapter_kind", Asc), ("remote_session_id", Asc)],
            true,
            None,
        ),
        t(table("remote_message_links")
            .col(text("conversation_id").not_null())
            .col(text("remote_message_id").not_null())
            .col(big_int("remote_sequence"))
            .col(text("meridian_message_id").not_null())
            .col(big_int("updated_at").not_null())
            .primary_key(&mut key(&["conversation_id", "remote_message_id"]))
            .foreign_key(&mut fk(&["conversation_id"], "conversations", &["id"], Cascade))
            .foreign_key(&mut fk(&["meridian_message_id"], "messages", &["id"], Cascade))
        ),
        index(
            "idx_remote_message_links_meridian_message",
            "remote_message_links",
            &[("meridian_message_id", Asc)],
            false,
            None,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use sea_orm::{ConnectionTrait, Database};

    #[tokio::test]
    async fn creates_tables_and_enforces_constraints() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.execute_unprepared("PRAGMA foreign_keys = ON").await.unwrap();
        for sql in super::super::m0001_baseline::sqlite_statements() {
            db.execute_unprepared(&sql).await.unwrap();
        }
        for sql in super::sqlite_statements() {
            db.execute_unprepared(&sql).await.unwrap();
        }
        db.execute_unprepared(
            "INSERT INTO conversations (id, agent_kind, created_at, updated_at) VALUES ('c1', 'remote_agent', 1, 1)",
        )
        .await
        .unwrap();
        db.execute_unprepared(
            "INSERT INTO remote_agent_sessions \
             (conversation_id, adapter_kind, remote_session_id, remote_agent_id, remote_agent_name, cwd, created_at, updated_at) \
             VALUES ('c1', 'demo', 'rs-1', 'ra-1', 'Demo Agent', '/work', 1, 1)",
        )
        .await
        .unwrap();
        // Invalid JSON in adapter_state_json must be rejected by CHECK.
        let bad_json = db
            .execute_unprepared(
                "UPDATE remote_agent_sessions SET adapter_state_json = '{bad' WHERE conversation_id = 'c1'",
            )
            .await;
        assert!(bad_json.is_err());
    }
}
