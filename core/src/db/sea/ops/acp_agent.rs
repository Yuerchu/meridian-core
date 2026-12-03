//! Reading and writing configured ACP agent profiles (`acp_agents`).

use std::collections::BTreeMap;

use sea_orm::ActiveValue::Set;
use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait, DbErr, EntityTrait, PaginatorTrait, QueryFilter, QueryOrder, QuerySelect};

use crate::db::entity::acp_agent::{self, AcpBuiltinKind};
use crate::db::entity::acp_session;
use crate::db::sea::cap::sealed::Access;
use crate::db::sea::cap::{Read, WriteTx};
use crate::db::types::{EpochMs, Json, SqlBool};

pub const BUILTIN_CLAUDE_CODE_ID: &str = "claude_code";
pub const BUILTIN_ANTIGRAVITY_ID: &str = "antigravity";

pub struct AcpAgentInsert<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub builtin_kind: Option<AcpBuiltinKind>,
    pub command: &'a str,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub registry_id: Option<&'a str>,
    pub enabled: bool,
    pub is_default: bool,
    pub now: EpochMs,
}

pub struct AcpAgentChangeset<'a> {
    pub name: Option<&'a str>,
    pub command: Option<&'a str>,
    pub args: Option<Vec<String>>,
    pub env: Option<BTreeMap<String, String>>,
    pub registry_id: Option<Option<&'a str>>,
    pub enabled: Option<bool>,
    pub is_default: Option<bool>,
    pub sort_order: Option<i32>,
    pub now: EpochMs,
}

pub async fn list(db: &impl Read) -> Result<Vec<acp_agent::Model>, DbErr> {
    acp_agent::Entity::find()
        .order_by_asc(acp_agent::Column::SortOrder)
        .order_by_asc(acp_agent::Column::CreatedAt)
        .order_by_asc(acp_agent::Column::Id)
        .all(db.conn()?)
        .await
}

pub async fn get(db: &impl Read, id: &str) -> Result<Option<acp_agent::Model>, DbErr> {
    acp_agent::Entity::find_by_id(id).one(db.conn()?).await
}

/// The default enabled ACP agent, falling back to the first enabled agent (or
/// the first agent overall if all are disabled).
pub async fn get_default(db: &impl Read) -> Result<Option<acp_agent::Model>, DbErr> {
    let all = list(db).await?;
    if let Some(found) = all.iter().find(|a| a.is_default.get() && a.enabled.get()) {
        return Ok(Some(found.clone()));
    }
    if let Some(found) = all.iter().find(|a| a.enabled.get()) {
        return Ok(Some(found.clone()));
    }
    Ok(all.into_iter().next())
}

async fn next_sort_order(tx: &WriteTx) -> Result<i32, DbErr> {
    let max: Option<i32> = acp_agent::Entity::find()
        .select_only()
        .column_as(acp_agent::Column::SortOrder.max(), "sort_order")
        .into_tuple::<Option<i32>>()
        .one(tx.conn()?)
        .await?
        .flatten();
    // domain-default: sort_order starts at 0 when acp_agents has no rows yet.
    Ok(max.map_or(0, |m| m + 1))
}

async fn clear_other_defaults(tx: &WriteTx, except_id: &str, now: EpochMs) -> Result<(), DbErr> {
    acp_agent::Entity::update_many()
        .col_expr(acp_agent::Column::IsDefault, Expr::value(SqlBool::from(false)))
        .col_expr(acp_agent::Column::UpdatedAt, Expr::value(now))
        .filter(acp_agent::Column::Id.ne(except_id))
        .filter(acp_agent::Column::IsDefault.eq(SqlBool::from(true)))
        .exec(tx.conn()?)
        .await?;
    Ok(())
}

pub async fn insert(tx: &WriteTx, row: AcpAgentInsert<'_>) -> Result<acp_agent::Model, DbErr> {
    let sort_order = next_sort_order(tx).await?;
    if row.is_default {
        clear_other_defaults(tx, row.id, row.now).await?;
    }
    let model = acp_agent::ActiveModel {
        id: Set(row.id.to_owned()),
        name: Set(row.name.to_owned()),
        builtin_kind: Set(row.builtin_kind),
        command: Set(row.command.to_owned()),
        args_json: Set(Json(row.args)),
        env_json: Set(Json(row.env)),
        registry_id: Set(row.registry_id.map(str::to_owned)),
        enabled: Set(row.enabled.into()),
        is_default: Set(row.is_default.into()),
        sort_order: Set(sort_order),
        created_at: Set(row.now),
        updated_at: Set(row.now),
    };
    acp_agent::Entity::insert(model).exec_with_returning(tx.conn()?).await
}

pub async fn update(tx: &WriteTx, id: &str, change: AcpAgentChangeset<'_>) -> Result<Option<acp_agent::Model>, DbErr> {
    if get(tx, id).await?.is_none() {
        return Ok(None);
    }
    if change.is_default == Some(true) {
        clear_other_defaults(tx, id, change.now).await?;
    }
    let mut query = acp_agent::Entity::update_many().col_expr(acp_agent::Column::UpdatedAt, Expr::value(change.now));
    if let Some(name) = change.name {
        query = query.col_expr(acp_agent::Column::Name, Expr::value(name.to_owned()));
    }
    if let Some(command) = change.command {
        query = query.col_expr(acp_agent::Column::Command, Expr::value(command.to_owned()));
    }
    if let Some(args) = change.args {
        query = query.col_expr(acp_agent::Column::ArgsJson, Expr::value(Json(args)));
    }
    if let Some(env) = change.env {
        query = query.col_expr(acp_agent::Column::EnvJson, Expr::value(Json(env)));
    }
    if let Some(registry_id) = change.registry_id {
        query = query.col_expr(
            acp_agent::Column::RegistryId,
            Expr::value(registry_id.map(str::to_owned)),
        );
    }
    if let Some(enabled) = change.enabled {
        query = query.col_expr(acp_agent::Column::Enabled, Expr::value(SqlBool::from(enabled)));
    }
    if let Some(is_default) = change.is_default {
        query = query.col_expr(acp_agent::Column::IsDefault, Expr::value(SqlBool::from(is_default)));
    }
    if let Some(sort_order) = change.sort_order {
        query = query.col_expr(acp_agent::Column::SortOrder, Expr::value(sort_order));
    }
    query.filter(acp_agent::Column::Id.eq(id)).exec(tx.conn()?).await?;
    get(tx, id).await
}

pub async fn count_sessions_for_agent(db: &impl Read, agent_id: &str) -> Result<u64, DbErr> {
    acp_session::Entity::find()
        .filter(acp_session::Column::AgentId.eq(agent_id))
        .count(db.conn()?)
        .await
}

pub async fn delete(tx: &WriteTx, id: &str) -> Result<bool, DbErr> {
    let res = acp_agent::Entity::delete_by_id(id).exec(tx.conn()?).await?;
    Ok(res.rows_affected > 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::sea::sea_test_db;

    #[tokio::test]
    async fn seeds_builtin_profiles_and_manages_default_exclusively() {
        let db = sea_test_db().await;
        let seeded = list(&db).await.unwrap();
        assert_eq!(seeded.len(), 2);
        assert_eq!(seeded[0].id, BUILTIN_CLAUDE_CODE_ID);
        assert!(seeded[0].is_default.get());
        assert_eq!(seeded[1].id, BUILTIN_ANTIGRAVITY_ID);
        assert!(!seeded[1].is_default.get());

        let created = db
            .write(async |tx| {
                insert(
                    tx,
                    AcpAgentInsert {
                        id: "custom-codex",
                        name: "Codex",
                        builtin_kind: None,
                        command: "npx",
                        args: vec!["-y".into(), "@agentclientprotocol/codex-acp".into()],
                        env: BTreeMap::new(),
                        registry_id: Some("codex-acp"),
                        enabled: true,
                        is_default: true,
                        now: 100,
                    },
                )
                .await
            })
            .await
            .unwrap();
        assert!(created.is_default.get());

        let default = get_default(&db).await.unwrap().unwrap();
        assert_eq!(default.id, "custom-codex");
        let cc = get(&db, BUILTIN_CLAUDE_CODE_ID).await.unwrap().unwrap();
        assert!(!cc.is_default.get());

        assert!(db.write(async |tx| delete(tx, "custom-codex").await).await.unwrap());
        assert!(get(&db, "custom-codex").await.unwrap().is_none());
    }
}
