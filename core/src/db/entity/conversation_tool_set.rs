//! `conversation_tool_sets`: one row per projection epoch of a conversation's
//! declared tools. Its presence is what says "initialised" — an epoch whose
//! set exists and has no tools is a conversation that declared nothing, which
//! zero rows in `conversation_tools` alone cannot tell apart from one that was
//! never set up.

use sea_orm::entity::prelude::*;

use crate::db::types::{EpochMs, checked_text_enum};

checked_text_enum!(
    /// How the declared tools are laid out on the wire, fixed for an epoch.
    /// Changing it changes the bytes of every declaration, so a different
    /// projection opens a new epoch instead of reinterpreting the old one.
    ToolProjection {
        /// No tool search and no helpers: every declaration is eager. A tool
        /// that appears later has no way to be found, so it opens a new epoch
        /// with one of the search projections instead.
        None = "none",
        AnthropicServerSearch = "anthropic_server_search",
        AnthropicClientReference = "anthropic_client_reference",
        ResponsesClientSearch = "responses_client_search",
        GeminiServerSearch = "gemini_server_search",
        ClientGateway = "client_gateway",
    }
);

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "conversation_tool_sets")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub conversation_id: String,
    #[sea_orm(primary_key, auto_increment = false)]
    pub epoch: i32,
    pub projection: ToolProjection,
    /// The mode (`work`, `plan`, …) the epoch was declared for. A mode
    /// switch changes which tools exist wholesale, so it opens a new epoch
    /// rather than streaming a dozen additions and removals.
    pub mode: String,
    /// What else shapes the request's tool list besides the declarations:
    /// the provider-side tools and the native search strategy. A provider web
    /// search that replaces a declared local one, or a switch from BM25 to
    /// regex search, changes it and opens a new epoch.
    pub wire_shape: String,
    pub initialized_at: EpochMs,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::conversation::Entity",
        from = "Column::ConversationId",
        to = "super::conversation::Column::Id",
        on_delete = "Cascade"
    )]
    Conversation,
    #[sea_orm(has_many = "super::conversation_tool::Entity")]
    Tools,
}

impl Related<super::conversation::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Conversation.def()
    }
}

impl Related<super::conversation_tool::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Tools.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}
