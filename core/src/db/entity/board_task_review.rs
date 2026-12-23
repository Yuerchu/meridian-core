//! `board_task_reviews`: pair-review loops and fresh-context final-review gates
//! attached to an agent board card (`board_tasks`).

use sea_orm::entity::prelude::*;

use crate::db::entity::board_task::BoardAgentKind;
use crate::db::types::{EpochMs, checked_text_enum};

checked_text_enum!(
    /// Whether this review track is an iterative pair review or a fresh-context
    /// final gate that must pass first-shot with zero blockers.
    BoardReviewKind {
        Pair = "pair",
        FinalGate = "final_gate",
    }
);

checked_text_enum!(
    /// Lifecycle and verdict of one review conversation.
    BoardReviewStatus {
        Running = "running",
        Blocked = "blocked",
        Resolved = "resolved",
        Closed = "closed",
    }
);

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "board_task_reviews")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: String,
    pub task_id: String,
    #[sea_orm(unique)]
    pub conversation_id: String,
    pub kind: BoardReviewKind,
    pub generation: i32,
    pub status: BoardReviewStatus,
    pub agent_kind: BoardAgentKind,
    pub acp_agent_id: Option<String>,
    pub provider_id: Option<String>,
    pub model_id: Option<String>,
    pub worktree_path: String,
    pub mutation_worktree_path: Option<String>,
    pub summary: Option<String>,
    pub created_at: EpochMs,
    pub updated_at: EpochMs,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::board_task::Entity",
        from = "Column::TaskId",
        to = "super::board_task::Column::Id",
        on_delete = "Cascade"
    )]
    BoardTask,
    #[sea_orm(
        belongs_to = "super::conversation::Entity",
        from = "Column::ConversationId",
        to = "super::conversation::Column::Id",
        on_delete = "Cascade"
    )]
    Conversation,
    #[sea_orm(
        belongs_to = "super::acp_agent::Entity",
        from = "Column::AcpAgentId",
        to = "super::acp_agent::Column::Id",
        on_delete = "SetNull"
    )]
    AcpAgent,
    #[sea_orm(
        belongs_to = "super::provider::Entity",
        from = "Column::ProviderId",
        to = "super::provider::Column::Id",
        on_delete = "SetNull"
    )]
    Provider,
}

impl ActiveModelBehavior for ActiveModel {}
