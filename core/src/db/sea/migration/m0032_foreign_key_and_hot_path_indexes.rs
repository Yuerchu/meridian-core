//! Index every remaining foreign-key child column and two hot-path lookup
//! columns (`messages.turn_id`, `conversations.parent_conversation_id`).
//!
//! SQLite does not auto-index foreign-key columns. Without an index on
//! `messages(compact_anchor_id)` and `conversations(head_message_id)`, deleting
//! a single conversation cascades across every message it owns and forces an
//! `O(M * N)` full table scan of `messages` (reading column 19 past `content`,
//! `tool_calls`, and `reasoning_content` through SQLCipher) and `conversations`
//! inside one `BEGIN IMMEDIATE` write transaction — holding the SQLite write
//! lock past `BUSY_TIMEOUT_MS` and causing `(code: 5) database is locked` on
//! concurrent writes (conversation moves, ACP late tool splices, etc.).
//!
//! Likewise, `messages.turn_id` is queried inside `WriteTx` by ACP tool-call
//! revisions and diff updates (`calls_in_turn`), and `conversations.parent_conversation_id`
//! is walked on every conversation delete (`descendants`).

use sea_orm::sea_query::IndexOrder::Asc;

use super::{Object, index, render_sqlite};

/// The statements SQLite runs for this migration, in order.
pub fn sqlite_statements() -> Vec<String> {
    render_sqlite(&objects())
}

#[rustfmt::skip]
pub(super) fn objects() -> Vec<Object> {
    vec![
        // Hot-path cascade & WriteTx lookup indexes on `messages` and `conversations`.
        index("idx_messages_compact_anchor", "messages", &[("compact_anchor_id", Asc)], false, None),
        index("idx_messages_turn", "messages", &[("turn_id", Asc)], false, None),
        index("idx_messages_provider", "messages", &[("provider_id", Asc)], false, None),
        index("idx_conversations_head_message", "conversations", &[("head_message_id", Asc)], false, None),
        index("idx_conversations_parent", "conversations", &[("parent_conversation_id", Asc)], false, None),
        index("idx_conversations_project", "conversations", &[("project_id", Asc)], false, None),
        index("idx_conversations_assistant", "conversations", &[("assistant_id", Asc)], false, None),
        // Remaining foreign-key child columns so every FK in the schema has a
        // covering non-partial leading index (pinned by `schema_drift`).
        index("idx_assistant_emoji_packs_pack", "assistant_emoji_packs", &[("pack_id", Asc)], false, None),
        index("idx_assistants_provider", "assistants", &[("provider_id", Asc)], false, None),
        index("idx_board_review_configs_pair_acp_agent", "board_review_configs", &[("pair_acp_agent_id", Asc)], false, None),
        index("idx_board_review_configs_final_acp_agent", "board_review_configs", &[("final_acp_agent_id", Asc)], false, None),
        index("idx_board_review_configs_pair_provider", "board_review_configs", &[("pair_provider_id", Asc)], false, None),
        index("idx_board_review_configs_final_provider", "board_review_configs", &[("final_provider_id", Asc)], false, None),
        index("idx_board_task_reviews_acp_agent", "board_task_reviews", &[("acp_agent_id", Asc)], false, None),
        index("idx_board_task_reviews_provider", "board_task_reviews", &[("provider_id", Asc)], false, None),
        index("idx_board_tasks_project", "board_tasks", &[("project_id", Asc)], false, None),
        index("idx_board_tasks_acp_agent", "board_tasks", &[("acp_agent_id", Asc)], false, None),
        index("idx_composer_drafts_sticker", "composer_drafts", &[("sticker_id", Asc)], false, None),
        index("idx_journal_versions_new_sha", "journal_versions", &[("new_sha", Asc)], false, None),
        index("idx_journal_versions_observed_old_sha", "journal_versions", &[("observed_old_sha", Asc)], false, None),
        index("idx_media_generations_logical_model", "media_generations", &[("logical_model_id", Asc)], false, None),
        index("idx_media_generations_deployment", "media_generations", &[("deployment_id", Asc)], false, None),
        index("idx_media_generations_provider", "media_generations", &[("provider_id", Asc)], false, None),
        index("idx_plan_materializations_revision", "plan_materializations", &[("revision_id", Asc)], false, None),
        index("idx_plan_review_drafts_base_revision", "plan_review_drafts", &[("base_revision_id", Asc)], false, None),
        index("idx_plan_review_sessions_submitted_revision", "plan_review_sessions", &[("submitted_revision_id", Asc)], false, None),
        index("idx_projects_assistant", "projects", &[("assistant_id", Asc)], false, None),
        index("idx_skill_bindings_assistant_dir_name", "skill_bindings_assistant", &[("dir_name", Asc)], false, None),
        index("idx_skill_bindings_project_dir_name", "skill_bindings_project", &[("dir_name", Asc)], false, None),
    ]
}

#[cfg(test)]
mod tests {
    use sea_orm::{ConnectionTrait, DbBackend, Statement};

    use crate::db::sea::cap::sealed::Access;
    use crate::db::sea::sea_test_db;

    /// Deleting a message row must never full-scan `messages` or `conversations`
    /// while checking `ON DELETE CASCADE` / `ON DELETE SET NULL` foreign keys,
    /// and looking up a turn's messages must use `idx_messages_turn`.
    #[tokio::test]
    async fn hot_path_plans_use_indexes_instead_of_table_scans() {
        let db = sea_test_db().await;
        let conn = db.conn().unwrap();

        let explain = async |sql: &str| -> Vec<String> {
            conn.query_all_raw(Statement::from_string(
                DbBackend::Sqlite,
                format!("EXPLAIN QUERY PLAN {sql}"),
            ))
            .await
            .unwrap()
            .into_iter()
            .map(|row| row.try_get::<String>("", "detail").unwrap())
            .collect()
        };

        let delete_msg_plan = explain("DELETE FROM messages WHERE id = 'm1'").await;
        assert!(
            !delete_msg_plan.iter().any(|line| line.starts_with("SCAN ")),
            "DELETE FROM messages must not full-scan any table: {delete_msg_plan:#?}"
        );

        let calls_in_turn_plan =
            explain("SELECT id, tool_calls FROM messages WHERE turn_id = 't1' AND tool_calls IS NOT NULL").await;
        assert!(
            calls_in_turn_plan.iter().any(|line| line.contains("idx_messages_turn")),
            "calls_in_turn must use idx_messages_turn: {calls_in_turn_plan:#?}"
        );

        let descendants_plan = explain("SELECT id FROM conversations WHERE parent_conversation_id IN ('c1')").await;
        assert!(
            descendants_plan
                .iter()
                .any(|line| line.contains("idx_conversations_parent")),
            "descendants must use idx_conversations_parent: {descendants_plan:#?}"
        );
    }
}
