//! Persistence ops for `remote_agent_sessions` and `remote_message_links`.

use sea_orm::ActiveValue::Set;
use sea_orm::sea_query::OnConflict;
use sea_orm::{ColumnTrait, DbErr, EntityTrait, QueryFilter, QueryOrder};

use crate::db::entity::{remote_agent_session, remote_message_link};
use crate::db::sea::cap::sealed::Access;
use crate::db::sea::cap::{Read, WriteTx};
use crate::db::types::EpochMs;

#[derive(Debug, Clone)]
pub struct RemoteAgentSessionUpsert {
    pub conversation_id: String,
    pub adapter_kind: String,
    pub remote_session_id: String,
    pub remote_agent_id: String,
    pub remote_agent_name: String,
    pub cwd: String,
    pub adapter_state_json: Option<String>,
}

pub async fn get(db: &impl Read, conversation_id: &str) -> Result<Option<remote_agent_session::Model>, DbErr> {
    remote_agent_session::Entity::find_by_id(conversation_id)
        .one(db.conn()?)
        .await
}

pub async fn find_by_remote(
    db: &impl Read,
    adapter_kind: &str,
    remote_session_id: &str,
) -> Result<Option<remote_agent_session::Model>, DbErr> {
    remote_agent_session::Entity::find()
        .filter(remote_agent_session::Column::AdapterKind.eq(adapter_kind))
        .filter(remote_agent_session::Column::RemoteSessionId.eq(remote_session_id))
        .one(db.conn()?)
        .await
}

pub async fn list_by_adapter(db: &impl Read, adapter_kind: &str) -> Result<Vec<remote_agent_session::Model>, DbErr> {
    remote_agent_session::Entity::find()
        .filter(remote_agent_session::Column::AdapterKind.eq(adapter_kind))
        .order_by_desc(remote_agent_session::Column::UpdatedAt)
        .all(db.conn()?)
        .await
}

pub async fn upsert(tx: &WriteTx, input: RemoteAgentSessionUpsert, now: EpochMs) -> Result<(), DbErr> {
    remote_agent_session::Entity::insert(remote_agent_session::ActiveModel {
        conversation_id: Set(input.conversation_id),
        adapter_kind: Set(input.adapter_kind),
        remote_session_id: Set(input.remote_session_id),
        remote_agent_id: Set(input.remote_agent_id),
        remote_agent_name: Set(input.remote_agent_name),
        cwd: Set(input.cwd),
        last_synced_sequence: Set(None),
        last_synced_message_count: Set(0),
        adapter_state_json: Set(input.adapter_state_json),
        created_at: Set(now),
        updated_at: Set(now),
    })
    .on_conflict(
        OnConflict::column(remote_agent_session::Column::ConversationId)
            .update_columns([
                remote_agent_session::Column::AdapterKind,
                remote_agent_session::Column::RemoteSessionId,
                remote_agent_session::Column::RemoteAgentId,
                remote_agent_session::Column::RemoteAgentName,
                remote_agent_session::Column::Cwd,
                remote_agent_session::Column::AdapterStateJson,
                remote_agent_session::Column::UpdatedAt,
            ])
            .to_owned(),
    )
    .exec_without_returning(tx.conn()?)
    .await?;
    Ok(())
}

pub async fn update_sync_watermark(
    tx: &WriteTx,
    conversation_id: &str,
    last_synced_sequence: Option<i64>,
    last_synced_message_count: i64,
    now: EpochMs,
) -> Result<(), DbErr> {
    let Some(existing) = get(tx, conversation_id).await? else {
        return Ok(());
    };
    let mut active: remote_agent_session::ActiveModel = existing.into();
    active.last_synced_sequence = Set(last_synced_sequence);
    active.last_synced_message_count = Set(last_synced_message_count);
    active.updated_at = Set(now);
    remote_agent_session::Entity::update(active).exec(tx.conn()?).await?;
    Ok(())
}

pub async fn update_cwd(tx: &WriteTx, conversation_id: &str, cwd: &str, now: EpochMs) -> Result<(), DbErr> {
    let Some(existing) = get(tx, conversation_id).await? else {
        return Ok(());
    };
    let mut active: remote_agent_session::ActiveModel = existing.into();
    active.cwd = Set(cwd.to_owned());
    active.updated_at = Set(now);
    remote_agent_session::Entity::update(active).exec(tx.conn()?).await?;
    Ok(())
}

pub async fn get_link(
    db: &impl Read,
    conversation_id: &str,
    remote_message_id: &str,
) -> Result<Option<remote_message_link::Model>, DbErr> {
    remote_message_link::Entity::find_by_id((conversation_id.to_owned(), remote_message_id.to_owned()))
        .one(db.conn()?)
        .await
}

pub async fn list_links(db: &impl Read, conversation_id: &str) -> Result<Vec<remote_message_link::Model>, DbErr> {
    remote_message_link::Entity::find()
        .filter(remote_message_link::Column::ConversationId.eq(conversation_id))
        .order_by_asc(remote_message_link::Column::RemoteSequence)
        .all(db.conn()?)
        .await
}

pub async fn upsert_link(
    tx: &WriteTx,
    conversation_id: &str,
    remote_message_id: &str,
    remote_sequence: Option<i64>,
    meridian_message_id: &str,
    now: EpochMs,
) -> Result<(), DbErr> {
    remote_message_link::Entity::insert(remote_message_link::ActiveModel {
        conversation_id: Set(conversation_id.to_owned()),
        remote_message_id: Set(remote_message_id.to_owned()),
        remote_sequence: Set(remote_sequence),
        meridian_message_id: Set(meridian_message_id.to_owned()),
        updated_at: Set(now),
    })
    .on_conflict(
        OnConflict::columns([
            remote_message_link::Column::ConversationId,
            remote_message_link::Column::RemoteMessageId,
        ])
        .update_columns([
            remote_message_link::Column::RemoteSequence,
            remote_message_link::Column::MeridianMessageId,
            remote_message_link::Column::UpdatedAt,
        ])
        .to_owned(),
    )
    .exec_without_returning(tx.conn()?)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::sea::{execute_for_tests, sea_test_db};

    #[tokio::test]
    async fn session_and_links_roundtrip_and_cascade_on_delete() {
        let db = sea_test_db().await;
        execute_for_tests(
            &db,
            "INSERT INTO conversations (id, agent_kind, created_at, updated_at) VALUES ('c1', 'remote_agent', 1, 1);
             INSERT INTO messages (id, conversation_id, role, content, created_at) VALUES ('m1', 'c1', 'user', 'hi', 1);",
        )
        .await
        .unwrap();

        db.write(async |tx| {
            upsert(
                tx,
                RemoteAgentSessionUpsert {
                    conversation_id: "c1".into(),
                    adapter_kind: "demo".into(),
                    remote_session_id: "rs-1".into(),
                    remote_agent_id: "agent-1".into(),
                    remote_agent_name: "Demo".into(),
                    cwd: "/repo".into(),
                    adapter_state_json: Some(r#"{"k":"v"}"#.into()),
                },
                10,
            )
            .await?;
            update_sync_watermark(tx, "c1", Some(5), 6, 20).await?;
            upsert_link(tx, "c1", "rm-1", Some(1), "m1", 20).await
        })
        .await
        .unwrap();

        let sess = get(&db, "c1").await.unwrap().unwrap();
        assert_eq!(sess.adapter_kind, "demo");
        assert_eq!(sess.last_synced_sequence, Some(5));
        assert_eq!(sess.last_synced_message_count, 6);
        assert_eq!(
            find_by_remote(&db, "demo", "rs-1")
                .await
                .unwrap()
                .unwrap()
                .conversation_id,
            "c1"
        );
        assert_eq!(
            get_link(&db, "c1", "rm-1").await.unwrap().unwrap().meridian_message_id,
            "m1"
        );

        db.write(async |tx| crate::db::sea::ops::conversation::delete(tx, "c1").await)
            .await
            .unwrap();
        assert_eq!(get(&db, "c1").await.unwrap(), None);
        assert!(list_links(&db, "c1").await.unwrap().is_empty());
    }
}
