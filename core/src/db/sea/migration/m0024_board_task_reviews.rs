//! `board_task_reviews` and `board_review_configs`: native multi-agent review
//! tracks and global / per-project reviewer configuration for the agent board.
//!
//! Each board card remains one top-level task (`board_tasks`). Pair-review
//! loops and fresh-context final-review gates attach beneath the card in
//! `board_task_reviews`, each backed by its own standard conversation row.
//!
//! `board_review_configs` stores both the global default row (`id = 'global'`,
//! `project_id IS NULL`) and optional per-project overrides (`id = project_id`,
//! `project_id = project_id`), so removing a project cascades its override and
//! removing an ACP agent profile nulls out the reference cleanly.

use sea_orm::sea_query::ForeignKeyAction::{Cascade, SetNull};
use sea_orm::sea_query::IndexOrder::Asc;

use super::{Object, big_int, check, fk, index, integer, render_sqlite, t, table, text};

/// The statements SQLite runs for this migration, in order.
pub fn sqlite_statements() -> Vec<String> {
    render_sqlite(&objects())
}

#[rustfmt::skip]
pub(super) fn objects() -> Vec<Object> {
    vec![
        t(table("board_task_reviews")
            .col(text("id").not_null().primary_key())
            .col(text("task_id").not_null())
            .col(text("conversation_id").not_null())
            .col(text("kind").not_null())
            .col(integer("generation").not_null().default(1))
            .col(text("status").not_null())
            .col(text("agent_kind").not_null())
            .col(text("acp_agent_id"))
            .col(text("model_id"))
            .col(text("worktree_path").not_null())
            .col(text("mutation_worktree_path"))
            .col(text("summary"))
            .col(big_int("created_at").not_null())
            .col(big_int("updated_at").not_null())
            .foreign_key(&mut fk(&["task_id"], "board_tasks", &["id"], Cascade))
            .foreign_key(&mut fk(&["conversation_id"], "conversations", &["id"], Cascade))
            .foreign_key(&mut fk(&["acp_agent_id"], "acp_agents", &["id"], SetNull))
            .check(check("kind IN ('pair', 'final_gate')"))
            .check(check("generation >= 1"))
            .check(check("status IN ('running', 'blocked', 'resolved', 'closed')"))
            .check(check("agent_kind IN ('native', 'acp')"))
        ),
        index(
            "idx_board_task_reviews_task",
            "board_task_reviews",
            &[("task_id", Asc), ("created_at", Asc)],
            false,
            None,
        ),
        index(
            "idx_board_task_reviews_conversation",
            "board_task_reviews",
            &[("conversation_id", Asc)],
            true,
            None,
        ),
        t(table("board_review_configs")
            .col(text("id").not_null().primary_key())
            .col(text("project_id"))
            .col(text("pair_agent_kind"))
            .col(text("pair_acp_agent_id"))
            .col(text("pair_model"))
            .col(text("final_agent_kind"))
            .col(text("final_acp_agent_id"))
            .col(text("final_model"))
            .col(integer("lark_notify_enabled").not_null().default(0))
            .col(text("lark_notify_receive_id"))
            .col(integer("lark_notify_after_secs").not_null().default(180))
            .col(big_int("updated_at").not_null())
            .foreign_key(&mut fk(&["project_id"], "projects", &["id"], Cascade))
            .foreign_key(&mut fk(&["pair_acp_agent_id"], "acp_agents", &["id"], SetNull))
            .foreign_key(&mut fk(&["final_acp_agent_id"], "acp_agents", &["id"], SetNull))
            .check(check("(id = 'global' AND project_id IS NULL) OR (project_id IS NOT NULL AND id = project_id)"))
            .check(check("pair_agent_kind IN ('native', 'acp')"))
            .check(check("final_agent_kind IN ('native', 'acp')"))
            .check(check("lark_notify_enabled IN (0, 1)"))
            .check(check("lark_notify_after_secs >= 0"))
        ),
        index(
            "idx_board_review_configs_project",
            "board_review_configs",
            &[("project_id", Asc)],
            true,
            None,
        ),
    ]
}
