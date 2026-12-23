//! `board_review_configs`: global default (`id = "global"`, `project_id = None`)
//! and optional per-project overrides (`id = project_id`, `project_id = Some(project_id)`)
//! for Kanban adversarial review runners and unattended Lark notifications.

use sea_orm::entity::prelude::*;

use crate::db::entity::board_task::BoardAgentKind;
use crate::db::types::{EpochMs, SqlBool};

/// Primary key of the machine-wide default row (`project_id IS NULL`).
pub const GLOBAL_CONFIG_ID: &str = "global";

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "board_review_configs")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: String,
    #[sea_orm(unique)]
    pub project_id: Option<String>,
    pub pair_agent_kind: Option<BoardAgentKind>,
    pub pair_acp_agent_id: Option<String>,
    pub pair_provider_id: Option<String>,
    pub pair_model: Option<String>,
    pub final_agent_kind: Option<BoardAgentKind>,
    pub final_acp_agent_id: Option<String>,
    pub final_provider_id: Option<String>,
    pub final_model: Option<String>,
    pub lark_notify_enabled: SqlBool,
    pub lark_notify_receive_id: Option<String>,
    pub lark_notify_after_secs: i32,
    pub updated_at: EpochMs,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::project::Entity",
        from = "Column::ProjectId",
        to = "super::project::Column::Id",
        on_delete = "Cascade"
    )]
    Project,
    #[sea_orm(
        belongs_to = "super::acp_agent::Entity",
        from = "Column::PairAcpAgentId",
        to = "super::acp_agent::Column::Id",
        on_delete = "SetNull"
    )]
    PairAcpAgent,
    #[sea_orm(
        belongs_to = "super::acp_agent::Entity",
        from = "Column::FinalAcpAgentId",
        to = "super::acp_agent::Column::Id",
        on_delete = "SetNull"
    )]
    FinalAcpAgent,
    #[sea_orm(
        belongs_to = "super::provider::Entity",
        from = "Column::PairProviderId",
        to = "super::provider::Column::Id",
        on_delete = "SetNull"
    )]
    PairProvider,
    #[sea_orm(
        belongs_to = "super::provider::Entity",
        from = "Column::FinalProviderId",
        to = "super::provider::Column::Id",
        on_delete = "SetNull"
    )]
    FinalProvider,
}

impl ActiveModelBehavior for ActiveModel {}
