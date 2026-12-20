//! Persistence ops for `conversation_tool_sets` and `conversation_tools`, the
//! declaration ledger of a conversation's tools.
//!
//! Insert and read only. There is no update and no delete here on purpose:
//! a declaration, once sent to a model, is part of a prefix that has to replay
//! byte for byte, and a trigger refuses UPDATE on both tables in case anything
//! tries anyway. Rows go away only with their conversation, by cascade.
//!
//! The two writes split who decides what. [`insert_set`] opens an epoch and
//! takes its snapshot: those rows are the initial declarations, eager or
//! deferred as the caller resolved them. [`append_tools`] adds to an existing
//! epoch, and everything it writes is a later, deferred declaration — the
//! caller has no way to say otherwise, so an eager tool cannot slip in after
//! the first request. The logical name is always the definition's own `name`.

use sea_orm::ActiveValue::Set;
use sea_orm::{ColumnTrait, DbErr, EntityTrait, QueryFilter, QueryOrder, QuerySelect};

use crate::agent::tool_names::{RESERVED, is_valid_wire_name};
use crate::db::entity::conversation_tool_set::ToolProjection;
use crate::db::entity::{conversation_tool, conversation_tool_set};
use crate::db::sea::cap::sealed::Access;
use crate::db::sea::cap::{Read, WriteTx};
use crate::db::types::{EpochMs, Json, SqlBool};
use crate::provider::ToolDefinition;

/// One tool to declare under `wire_name`. `seq` is allocated here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversationToolInsert {
    pub wire_name: String,
    pub definition: ToolDefinition,
}

/// A tool in an epoch's initial snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InitialToolInsert {
    pub tool: ConversationToolInsert,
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

/// Opens the next epoch (1 for a conversation never initialised) with
/// `initial` as its snapshot, possibly empty. Returns the set and the rows
/// written.
pub async fn insert_set(
    tx: &WriteTx,
    conversation_id: &str,
    projection: ToolProjection,
    mode: &str,
    wire_shape: &str,
    initial: Vec<InitialToolInsert>,
    now: EpochMs,
) -> Result<(conversation_tool_set::Model, Vec<conversation_tool::Model>), DbErr> {
    let epoch = get_latest_set(tx, conversation_id)
        .await?
        .map_or(1, |set| set.epoch + 1);
    let set = conversation_tool_set::Model {
        conversation_id: conversation_id.to_owned(),
        epoch,
        projection,
        mode: mode.to_owned(),
        wire_shape: wire_shape.to_owned(),
        initialized_at: now,
    };
    conversation_tool_set::Entity::insert(conversation_tool_set::ActiveModel {
        conversation_id: Set(set.conversation_id.clone()),
        epoch: Set(set.epoch),
        projection: Set(set.projection),
        mode: Set(set.mode.clone()),
        wire_shape: Set(set.wire_shape.clone()),
        initialized_at: Set(set.initialized_at),
    })
    .exec_without_returning(tx.conn()?)
    .await?;
    let rows = initial
        .into_iter()
        .map(|entry| (entry.tool, true, entry.is_deferred))
        .collect();
    let tools = insert_tools(tx, conversation_id, epoch, 0, rows, now).await?;
    Ok((set, tools))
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

/// Every declaration under one of `wire_names`, in any epoch, newest first:
/// the latest definition a name was declared with comes before older ones.
pub async fn list_by_wire_names_newest_first(
    db: &impl Read,
    conversation_id: &str,
    wire_names: &[&str],
) -> Result<Vec<conversation_tool::Model>, DbErr> {
    conversation_tool::Entity::find()
        .filter(conversation_tool::Column::ConversationId.eq(conversation_id))
        .filter(conversation_tool::Column::WireName.is_in(wire_names.iter().copied()))
        .order_by_desc(conversation_tool::Column::Epoch)
        .order_by_desc(conversation_tool::Column::Seq)
        .all(db.conn()?)
        .await
}

/// Appends `tools` to the end of an existing epoch as deferred declarations,
/// in the order given, and returns the rows written. Sequence numbers continue
/// from the last declaration; allocating them here, inside the caller's write
/// transaction, is what keeps them contiguous — the primary key only backs
/// that up.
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
    let rows = tools.into_iter().map(|tool| (tool, false, true)).collect();
    insert_tools(tx, conversation_id, epoch, last.unwrap_or(0), rows, now).await
}

async fn insert_tools(
    tx: &WriteTx,
    conversation_id: &str,
    epoch: i32,
    after: i32,
    rows: Vec<(ConversationToolInsert, bool, bool)>,
    now: EpochMs,
) -> Result<Vec<conversation_tool::Model>, DbErr> {
    let mut written = Vec::with_capacity(rows.len());
    for (seq, (tool, is_initial, is_deferred)) in (after + 1..).zip(rows) {
        // A helper's name is only ever the helper itself: anything else
        // declared as `call_tool` would be routed to the gateway, for ever.
        if RESERVED.contains(&tool.wire_name.as_str()) && tool.wire_name != tool.definition.name {
            return Err(DbErr::Custom(format!(
                "tool wire name `{}` is reserved for the disclosure helper of that name",
                tool.wire_name
            )));
        }
        if !is_valid_wire_name(&tool.wire_name) {
            return Err(DbErr::Custom(format!("invalid tool wire name `{}`", tool.wire_name)));
        }
        let model = conversation_tool::Model {
            conversation_id: conversation_id.to_owned(),
            epoch,
            seq,
            wire_name: tool.wire_name,
            tool_name: tool.definition.name.clone(),
            definition: Json(tool.definition),
            is_initial: SqlBool::from(is_initial),
            is_deferred: SqlBool::from(is_deferred),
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

    fn tool(name: &str) -> ConversationToolInsert {
        ConversationToolInsert {
            wire_name: name.into(),
            definition: definition(name, "d"),
        }
    }

    fn initial(name: &str, is_deferred: bool) -> InitialToolInsert {
        InitialToolInsert {
            tool: tool(name),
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
        let (set, tools) = db
            .write(async |tx| insert_set(tx, "c1", ToolProjection::ClientGateway, "work", "", vec![], 5).await)
            .await
            .unwrap();
        assert_eq!(set.epoch, 1);
        assert!(tools.is_empty());
        assert_eq!(get_latest_set(&db, "c1").await.unwrap(), Some(set));
        assert!(list_tools(&db, "c1", 1).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_snapshot_is_initial_and_later_declarations_are_deferred() {
        let db = conversation().await;
        db.write(async |tx| {
            insert_set(
                tx,
                "c1",
                ToolProjection::ClientGateway,
                "work",
                "",
                vec![initial("a", false), initial("b", true)],
                1,
            )
            .await?;
            append_tools(tx, "c1", 1, vec![tool("c")], 2).await?;
            insert_set(
                tx,
                "c1",
                ToolProjection::ResponsesClientSearch,
                "work",
                "",
                vec![initial("a", false)],
                3,
            )
            .await
        })
        .await
        .unwrap();
        let first = list_tools(&db, "c1", 1).await.unwrap();
        let rows: Vec<_> = first
            .iter()
            .map(|t| (t.seq, t.wire_name.as_str(), t.is_initial.get(), t.is_deferred.get()))
            .collect();
        assert_eq!(
            rows,
            [(1, "a", true, false), (2, "b", true, true), (3, "c", false, true)]
        );
        assert_eq!(first[0].definition.0, definition("a", "d"));
        assert_eq!(first[2].tool_name, "c", "the logical name is the definition's");
        assert_eq!(list_tools(&db, "c1", 2).await.unwrap()[0].seq, 1);
        assert_eq!(get_latest_set(&db, "c1").await.unwrap().unwrap().epoch, 2);
    }

    #[tokio::test]
    async fn after_an_empty_snapshot_a_new_tool_is_still_deferred() {
        let db = conversation().await;
        let written = db
            .write(async |tx| {
                insert_set(tx, "c1", ToolProjection::ClientGateway, "work", "", vec![], 1).await?;
                append_tools(tx, "c1", 1, vec![tool("late")], 2).await
            })
            .await
            .unwrap();
        assert!(!written[0].is_initial.get() && written[0].is_deferred.get());
    }

    #[tokio::test]
    async fn a_reloaded_definition_serialises_to_the_bytes_that_were_sent() {
        let db = conversation().await;
        let sent = ToolDefinition {
            name: "a".into(),
            description: "d".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "z": {"type": "number", "minimum": 1.0000000000000007_f64},
                    "a": {"type": "string", "x-vendor": {"nested": [1, 2.5]}},
                },
            }),
        };
        let entry = InitialToolInsert {
            tool: ConversationToolInsert {
                wire_name: "a".into(),
                definition: sent.clone(),
            },
            is_deferred: false,
        };
        db.write(async |tx| insert_set(tx, "c1", ToolProjection::ClientGateway, "work", "", vec![entry], 1).await)
            .await
            .unwrap();
        let reloaded = list_tools(&db, "c1", 1).await.unwrap().remove(0).definition.0;
        assert_eq!(
            serde_json::to_string(&reloaded).unwrap(),
            serde_json::to_string(&sent).unwrap()
        );
    }

    #[tokio::test]
    async fn a_stored_definition_with_an_unknown_field_fails_to_load() {
        let db = conversation().await;
        db.write(async |tx| insert_set(tx, "c1", ToolProjection::ClientGateway, "work", "", vec![], 1).await)
            .await
            .unwrap();
        execute_for_tests(
            &db,
            "INSERT INTO conversation_tools \
             (conversation_id, epoch, seq, wire_name, tool_name, definition, is_initial, is_deferred, declared_at) \
             VALUES ('c1', 1, 1, 'a', 'a', '{\"name\":\"a\",\"description\":\"d\",\"parameters\":{},\"strict\":true}', 1, 0, 1);",
        )
        .await
        .unwrap();
        assert!(
            list_tools(&db, "c1", 1).await.is_err(),
            "a field the type does not know would be dropped on replay"
        );
    }

    #[tokio::test]
    async fn an_invalid_wire_name_is_refused_and_nothing_is_kept() {
        let db = conversation().await;
        let bad = db
            .write(async |tx| {
                insert_set(
                    tx,
                    "c1",
                    ToolProjection::ClientGateway,
                    "work",
                    "",
                    vec![initial("1bad", false)],
                    1,
                )
                .await
            })
            .await;
        assert!(bad.is_err());
        assert_eq!(
            get_latest_set(&db, "c1").await.unwrap(),
            None,
            "the whole write rolled back"
        );
    }

    #[tokio::test]
    async fn a_helper_name_cannot_carry_another_tool() {
        let db = conversation().await;
        let disguised = ConversationToolInsert {
            wire_name: "call_tool".into(),
            definition: definition("read_file", "d"),
        };
        let bad = db
            .write(async |tx| {
                insert_set(
                    tx,
                    "c1",
                    ToolProjection::ClientGateway,
                    "work",
                    "",
                    vec![InitialToolInsert {
                        tool: disguised,
                        is_deferred: false,
                    }],
                    1,
                )
                .await
            })
            .await;
        assert!(bad.is_err());
        assert_eq!(
            get_latest_set(&db, "c1").await.unwrap(),
            None,
            "the whole write rolled back"
        );
        db.write(async |tx| {
            insert_set(
                tx,
                "c1",
                ToolProjection::ClientGateway,
                "work",
                "",
                vec![initial("call_tool", false)],
                1,
            )
            .await
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_later_version_keeps_its_logical_name() {
        let db = conversation().await;
        let written = db
            .write(async |tx| {
                insert_set(
                    tx,
                    "c1",
                    ToolProjection::ClientGateway,
                    "work",
                    "",
                    vec![initial("read_file", false)],
                    1,
                )
                .await?;
                let v2 = ConversationToolInsert {
                    wire_name: "read_file_v2".into(),
                    definition: definition("read_file", "changed"),
                };
                append_tools(tx, "c1", 1, vec![v2], 2).await
            })
            .await
            .unwrap();
        assert_eq!(
            (written[0].wire_name.as_str(), written[0].tool_name.as_str()),
            ("read_file_v2", "read_file")
        );
    }

    #[tokio::test]
    async fn the_database_refuses_to_rewrite_a_declaration() {
        let db = conversation().await;
        db.write(async |tx| {
            insert_set(
                tx,
                "c1",
                ToolProjection::ClientGateway,
                "work",
                "",
                vec![initial("a", false)],
                1,
            )
            .await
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
    async fn the_database_refuses_a_later_eager_declaration() {
        let db = conversation().await;
        db.write(async |tx| insert_set(tx, "c1", ToolProjection::ClientGateway, "work", "", vec![], 1).await)
            .await
            .unwrap();
        let late_eager = execute_for_tests(
            &db,
            "INSERT INTO conversation_tools \
             (conversation_id, epoch, seq, wire_name, tool_name, definition, is_initial, is_deferred, declared_at) \
             VALUES ('c1', 1, 1, 'late', 'late', '{\"name\":\"late\",\"description\":\"d\",\"parameters\":{}}', 0, 0, 1);",
        )
        .await;
        assert!(late_eager.is_err());
    }

    #[tokio::test]
    async fn declarations_go_with_their_conversation() {
        let db = conversation().await;
        db.write(async |tx| {
            insert_set(
                tx,
                "c1",
                ToolProjection::ClientGateway,
                "work",
                "",
                vec![initial("a", false)],
                1,
            )
            .await?;
            crate::db::sea::ops::conversation::delete(tx, "c1").await
        })
        .await
        .unwrap();
        assert_eq!(get_latest_set(&db, "c1").await.unwrap(), None);
        assert!(list_tools(&db, "c1", 1).await.unwrap().is_empty());
    }
}
