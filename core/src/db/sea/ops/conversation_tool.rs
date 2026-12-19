//! Persistence ops for `conversation_tool_sets` and `conversation_tools`, the
//! declaration ledger of a conversation's tools.
//!
//! Insert and read only. There is no update and no delete here on purpose:
//! a declaration, once sent to a model, is part of a prefix that has to replay
//! byte for byte, and a trigger refuses UPDATE on both tables in case anything
//! tries anyway. Rows go away only with their conversation, by cascade.

use sea_orm::ActiveValue::Set;
use sea_orm::{ColumnTrait, DbErr, EntityTrait, QueryFilter, QueryOrder, QuerySelect};

use crate::db::entity::conversation_tool_set::ToolProjection;
use crate::db::entity::{conversation_tool, conversation_tool_set};
use crate::db::sea::cap::sealed::Access;
use crate::db::sea::cap::{Read, WriteTx};
use crate::db::types::{EpochMs, Json, SqlBool};
use crate::provider::ToolDefinition;

/// One tool to declare. `seq` is not part of it: [`append_tools`] allocates it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversationToolInsert {
    pub wire_name: String,
    pub tool_name: String,
    pub definition: ToolDefinition,
    pub is_initial: bool,
    pub is_deferred: bool,
}

/// The newest epoch of the conversation, or `None` when its tools were never
/// initialised.
pub async fn get_latest_set(
    db: &impl Read,
    conversation_id: &str,
) -> Result<Option<conversation_tool_set::Model>, DbErr> {
    conversation_tool_set::Entity::find()
        .filter(conversation_tool_set::Column::ConversationId.eq(conversation_id))
        .order_by_desc(conversation_tool_set::Column::Epoch)
        .one(db.conn()?)
        .await
}

/// Opens the next epoch (1 for a conversation never initialised) and returns
/// it.
pub async fn insert_set(
    tx: &WriteTx,
    conversation_id: &str,
    projection: ToolProjection,
    now: EpochMs,
) -> Result<conversation_tool_set::Model, DbErr> {
    let epoch = get_latest_set(tx, conversation_id)
        .await?
        .map_or(1, |set| set.epoch + 1);
    let model = conversation_tool_set::Model {
        conversation_id: conversation_id.to_owned(),
        epoch,
        projection,
        initialized_at: now,
    };
    conversation_tool_set::Entity::insert(conversation_tool_set::ActiveModel {
        conversation_id: Set(model.conversation_id.clone()),
        epoch: Set(model.epoch),
        projection: Set(model.projection),
        initialized_at: Set(model.initialized_at),
    })
    .exec_without_returning(tx.conn()?)
    .await?;
    Ok(model)
}

/// Every tool declared in the epoch, in declaration order.
pub async fn list_tools(
    db: &impl Read,
    conversation_id: &str,
    epoch: i32,
) -> Result<Vec<conversation_tool::Model>, DbErr> {
    conversation_tool::Entity::find()
        .filter(conversation_tool::Column::ConversationId.eq(conversation_id))
        .filter(conversation_tool::Column::Epoch.eq(epoch))
        .order_by_asc(conversation_tool::Column::Seq)
        .all(db.conn()?)
        .await
}

/// Appends `tools` to the end of the epoch, in the order given, and returns
/// the rows written. Sequence numbers continue from the last declaration;
/// allocating them here, inside the caller's write transaction, is what keeps
/// them contiguous — the primary key only backs that up.
pub async fn append_tools(
    tx: &WriteTx,
    conversation_id: &str,
    epoch: i32,
    tools: Vec<ConversationToolInsert>,
    now: EpochMs,
) -> Result<Vec<conversation_tool::Model>, DbErr> {
    let last: Option<i32> = conversation_tool::Entity::find()
        .select_only()
        .column_as(conversation_tool::Column::Seq.max(), "seq")
        .filter(conversation_tool::Column::ConversationId.eq(conversation_id))
        .filter(conversation_tool::Column::Epoch.eq(epoch))
        .into_tuple::<Option<i32>>()
        .one(tx.conn()?)
        .await?
        .flatten();
    let mut written = Vec::with_capacity(tools.len());
    for (seq, tool) in (last.unwrap_or(0) + 1..).zip(tools) {
        let model = conversation_tool::Model {
            conversation_id: conversation_id.to_owned(),
            epoch,
            seq,
            wire_name: tool.wire_name,
            tool_name: tool.tool_name,
            definition: Json(tool.definition),
            is_initial: SqlBool::from(tool.is_initial),
            is_deferred: SqlBool::from(tool.is_deferred),
            declared_at: now,
        };
        conversation_tool::Entity::insert(conversation_tool::ActiveModel {
            conversation_id: Set(model.conversation_id.clone()),
            epoch: Set(model.epoch),
            seq: Set(model.seq),
            wire_name: Set(model.wire_name.clone()),
            tool_name: Set(model.tool_name.clone()),
            definition: Set(model.definition.clone()),
            is_initial: Set(model.is_initial),
            is_deferred: Set(model.is_deferred),
            declared_at: Set(model.declared_at),
        })
        .exec_without_returning(tx.conn()?)
        .await?;
        written.push(model);
    }
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::sea::{execute_for_tests, sea_test_db};

    fn definition(name: &str, description: &str) -> ToolDefinition {
        ToolDefinition {
            name: name.into(),
            description: description.into(),
            parameters: serde_json::json!({"type": "object", "properties": {}}),
        }
    }

    fn insert(name: &str, is_initial: bool, is_deferred: bool) -> ConversationToolInsert {
        ConversationToolInsert {
            wire_name: name.into(),
            tool_name: name.into(),
            definition: definition(name, "d"),
            is_initial,
            is_deferred,
        }
    }

    async fn conversation() -> crate::db::sea::cap::Db {
        let db = sea_test_db().await;
        execute_for_tests(
            &db,
            "INSERT INTO conversations (id, agent_kind, created_at, updated_at) VALUES ('c1', NULL, 1, 1);",
        )
        .await
        .unwrap();
        db
    }

    #[tokio::test]
    async fn an_uninitialised_conversation_has_no_set_and_an_empty_one_does() {
        let db = conversation().await;
        assert_eq!(get_latest_set(&db, "c1").await.unwrap(), None);
        let set = db
            .write(async |tx| insert_set(tx, "c1", ToolProjection::ClientGateway, 5).await)
            .await
            .unwrap();
        assert_eq!(set.epoch, 1);
        assert_eq!(get_latest_set(&db, "c1").await.unwrap(), Some(set));
        assert!(list_tools(&db, "c1", 1).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn declarations_continue_in_order_and_epochs_are_separate() {
        let db = conversation().await;
        db.write(async |tx| {
            insert_set(tx, "c1", ToolProjection::ClientGateway, 1).await?;
            append_tools(tx, "c1", 1, vec![insert("a", true, false), insert("b", true, true)], 1).await?;
            append_tools(tx, "c1", 1, vec![insert("c", false, true)], 2).await?;
            insert_set(tx, "c1", ToolProjection::ResponsesClientSearch, 3).await?;
            append_tools(tx, "c1", 2, vec![insert("a", true, false)], 3).await
        })
        .await
        .unwrap();
        let first = list_tools(&db, "c1", 1).await.unwrap();
        let seqs: Vec<_> = first.iter().map(|t| (t.seq, t.wire_name.as_str())).collect();
        assert_eq!(seqs, [(1, "a"), (2, "b"), (3, "c")]);
        assert_eq!(first[0].definition.0, definition("a", "d"));
        assert_eq!(list_tools(&db, "c1", 2).await.unwrap()[0].seq, 1);
        assert_eq!(get_latest_set(&db, "c1").await.unwrap().unwrap().epoch, 2);
    }

    #[tokio::test]
    async fn the_database_refuses_to_rewrite_a_declaration() {
        let db = conversation().await;
        db.write(async |tx| {
            insert_set(tx, "c1", ToolProjection::ClientGateway, 1).await?;
            append_tools(tx, "c1", 1, vec![insert("a", true, false)], 1).await
        })
        .await
        .unwrap();
        let rewrite = execute_for_tests(
            &db,
            "UPDATE conversation_tools SET definition = '{\"name\":\"a\",\"description\":\"changed\",\"parameters\":{}}';",
        )
        .await;
        assert!(rewrite.is_err(), "a declared tool was rewritten in place");
        let reproject = execute_for_tests(&db, "UPDATE conversation_tool_sets SET initialized_at = 2;").await;
        assert!(reproject.is_err(), "a tool set was rewritten in place");
        assert_eq!(
            list_tools(&db, "c1", 1).await.unwrap()[0].definition.0,
            definition("a", "d")
        );
    }

    #[tokio::test]
    async fn a_later_eager_declaration_is_refused() {
        let db = conversation().await;
        let late_eager = db
            .write(async |tx| {
                insert_set(tx, "c1", ToolProjection::ClientGateway, 1).await?;
                append_tools(tx, "c1", 1, vec![insert("late", false, false)], 1).await
            })
            .await;
        assert!(late_eager.is_err());
        assert_eq!(
            get_latest_set(&db, "c1").await.unwrap(),
            None,
            "the whole write rolled back"
        );
    }

    #[tokio::test]
    async fn declarations_go_with_their_conversation() {
        let db = conversation().await;
        db.write(async |tx| {
            insert_set(tx, "c1", ToolProjection::ClientGateway, 1).await?;
            append_tools(tx, "c1", 1, vec![insert("a", true, false)], 1).await?;
            crate::db::sea::ops::conversation::delete(tx, "c1").await
        })
        .await
        .unwrap();
        assert_eq!(get_latest_set(&db, "c1").await.unwrap(), None);
        assert!(list_tools(&db, "c1", 1).await.unwrap().is_empty());
    }
}
