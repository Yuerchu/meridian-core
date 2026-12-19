//! `conversation_tools`: a tool declared to the model in one epoch of a
//! conversation, in `seq` order. A row is never rewritten (a trigger refuses
//! UPDATE): a definition that changes is declared again under a new
//! `wire_name`, and the old one stays exactly as it was sent.

use sea_orm::entity::prelude::*;

use crate::db::types::{EpochMs, Json, SqlBool};
use crate::provider::ToolDefinition;

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "conversation_tools")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub conversation_id: String,
    #[sea_orm(primary_key, auto_increment = false)]
    pub epoch: i32,
    #[sea_orm(primary_key, auto_increment = false)]
    pub seq: i32,
    /// The name the model sees and calls. Unique within the epoch.
    pub wire_name: String,
    /// The name dispatch, approval and the authorizer know the tool by.
    pub tool_name: String,
    /// The logical definition, `name` = `tool_name`; the wire name is put in
    /// at projection.
    pub definition: Json<ToolDefinition>,
    /// Part of the snapshot taken when the epoch was initialised.
    pub is_initial: SqlBool,
    /// Declared with deferred loading. Always set after the snapshot.
    pub is_deferred: SqlBool,
    pub declared_at: EpochMs,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::conversation_tool_set::Entity",
        from = "(Column::ConversationId, Column::Epoch)",
        to = "(super::conversation_tool_set::Column::ConversationId, super::conversation_tool_set::Column::Epoch)",
        on_delete = "Cascade"
    )]
    ToolSet,
}

impl Related<super::conversation_tool_set::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::ToolSet.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}
