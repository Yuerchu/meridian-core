//! `conversation_tool_sets` and `conversation_tools`: the tools a conversation
//! has declared to the model, recorded once and never rewritten.
//!
//! A request's `tools[]` used to be rebuilt from live state every turn, so an
//! MCP server reconnecting, a skill being installed or a mode switch changed
//! the bytes of definitions the model had already been sent. These tables are
//! the declaration ledger that replaces that: a set (one per projection epoch)
//! says the conversation has been initialised, and its tools are appended in
//! `seq` order. Both are append-only — an UPDATE is refused by trigger — and a
//! tool declared after the initial snapshot must be deferred, which the CHECK
//! states rather than leaves to the writer.

use sea_orm::sea_query::ForeignKeyAction::Cascade;
use sea_orm::sea_query::IndexOrder::Asc;

use super::{Object, big_int, check, fk, index, integer, key, render_sqlite, t, table, text, trigger};

/// The statements SQLite runs for this migration, in order.
pub fn sqlite_statements() -> Vec<String> {
    render_sqlite(&objects())
}

#[rustfmt::skip]
pub(super) fn objects() -> Vec<Object> {
    vec![
        t(table("conversation_tool_sets")
            .col(text("conversation_id").not_null())
            .col(integer("epoch").not_null())
            .col(text("projection").not_null())
            .col(text("mode").not_null())
            .col(text("wire_shape").not_null())
            .col(big_int("initialized_at").not_null())
            .primary_key(&mut key(&["conversation_id", "epoch"]))
            .foreign_key(&mut fk(&["conversation_id"], "conversations", &["id"], Cascade))
            .check(check("epoch >= 1"))
            .check(check(
                "projection IN ('none', 'anthropic_server_search', 'anthropic_client_reference', \
                 'responses_client_search', 'gemini_server_search', 'client_gateway')",
            ))
            .check(check("length(mode) >= 1"))
        ),
        t(table("conversation_tools")
            .col(text("conversation_id").not_null())
            .col(integer("epoch").not_null())
            .col(integer("seq").not_null())
            .col(text("wire_name").not_null())
            .col(text("tool_name").not_null())
            .col(text("definition").not_null())
            .col(integer("is_initial").not_null())
            .col(integer("is_deferred").not_null())
            .col(big_int("declared_at").not_null())
            .primary_key(&mut key(&["conversation_id", "epoch", "seq"]))
            .foreign_key(&mut fk(
                &["conversation_id", "epoch"],
                "conversation_tool_sets",
                &["conversation_id", "epoch"],
                Cascade,
            ))
            .check(check("seq >= 1"))
            .check(check("length(wire_name) BETWEEN 1 AND 64"))
            .check(check("length(tool_name) >= 1"))
            .check(check("json_valid(definition)"))
            .check(check("is_initial IN (0, 1)"))
            .check(check("is_deferred IN (0, 1)"))
            .check(check("is_initial = 1 OR is_deferred = 1"))
        ),
        index(
            "idx_conversation_tools_wire_name",
            "conversation_tools",
            &[("conversation_id", Asc), ("epoch", Asc), ("wire_name", Asc)],
            true,
            None,
        ),
        trigger(
            r"CREATE TRIGGER trg_conversation_tool_sets_append_only BEFORE UPDATE ON conversation_tool_sets BEGIN SELECT RAISE(ABORT, 'conversation_tool_sets is append-only'); END",
        ),
        trigger(
            r"CREATE TRIGGER trg_conversation_tools_append_only BEFORE UPDATE ON conversation_tools BEGIN SELECT RAISE(ABORT, 'conversation_tools is append-only'); END",
        ),
    ]
}

#[cfg(test)]
mod tests {
    use sea_orm::{ConnectionTrait, Database, DatabaseConnection};

    async fn migrated() -> DatabaseConnection {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.execute_unprepared("PRAGMA foreign_keys = ON").await.unwrap();
        for sql in super::super::m0001_baseline::sqlite_statements() {
            db.execute_unprepared(&sql).await.unwrap();
        }
        for sql in super::sqlite_statements() {
            db.execute_unprepared(&sql).await.unwrap();
        }
        db.execute_unprepared("INSERT INTO conversations (id, created_at, updated_at) VALUES ('c1', 1, 1)")
            .await
            .unwrap();
        db.execute_unprepared(
            "INSERT INTO conversation_tool_sets (conversation_id, epoch, projection, mode, wire_shape, initialized_at) \
             VALUES ('c1', 1, 'client_gateway', 'work', '', 1)",
        )
        .await
        .unwrap();
        db
    }

    fn tool(seq: i64, wire: &str, initial: i64, deferred: i64) -> String {
        format!(
            "INSERT INTO conversation_tools \
             (conversation_id, epoch, seq, wire_name, tool_name, definition, is_initial, is_deferred, declared_at) \
             VALUES ('c1', 1, {seq}, '{wire}', '{wire}', '{{}}', {initial}, {deferred}, 1)"
        )
    }

    #[tokio::test]
    async fn declarations_are_append_only() {
        let db = migrated().await;
        db.execute_unprepared(&tool(1, "read_file", 1, 0)).await.unwrap();
        let rewrite = db
            .execute_unprepared("UPDATE conversation_tools SET definition = '{\"x\":1}' WHERE seq = 1")
            .await;
        assert!(rewrite.is_err(), "a declared definition must never be rewritten");
        let reproject = db
            .execute_unprepared("UPDATE conversation_tool_sets SET projection = 'client_gateway'")
            .await;
        assert!(reproject.is_err(), "a tool set must never be rewritten");
    }

    #[tokio::test]
    async fn a_later_declaration_must_be_deferred() {
        let db = migrated().await;
        assert!(db.execute_unprepared(&tool(1, "late_eager", 0, 0)).await.is_err());
        db.execute_unprepared(&tool(1, "late_deferred", 0, 1)).await.unwrap();
    }

    #[tokio::test]
    async fn a_wire_name_is_declared_once_and_fits_every_provider() {
        let db = migrated().await;
        db.execute_unprepared(&tool(1, "read_file", 1, 0)).await.unwrap();
        assert!(db.execute_unprepared(&tool(2, "read_file", 0, 1)).await.is_err());
        assert!(db.execute_unprepared(&tool(3, &"a".repeat(65), 0, 1)).await.is_err());
    }

    #[tokio::test]
    async fn a_declaration_needs_its_set_and_goes_with_the_conversation() {
        let db = migrated().await;
        let orphan = db
            .execute_unprepared(
                "INSERT INTO conversation_tools \
                 (conversation_id, epoch, seq, wire_name, tool_name, definition, is_initial, is_deferred, declared_at) \
                 VALUES ('c1', 2, 1, 'x', 'x', '{}', 1, 0, 1)",
            )
            .await;
        assert!(orphan.is_err(), "epoch 2 was never initialised");
        db.execute_unprepared(&tool(1, "read_file", 1, 0)).await.unwrap();
        db.execute_unprepared("DELETE FROM conversations WHERE id = 'c1'")
            .await
            .unwrap();
        let left = db
            .query_one_raw(sea_orm::Statement::from_string(
                sea_orm::DbBackend::Sqlite,
                "SELECT (SELECT COUNT(*) FROM conversation_tools) + (SELECT COUNT(*) FROM conversation_tool_sets) AS n",
            ))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(left.try_get::<i64>("", "n").unwrap(), 0);
    }
}
