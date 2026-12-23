//! Reading and writing Kanban card review tracks (`board_task_reviews`) and
//! global / per-project review configurations (`board_review_configs`).

use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait, DbErr, EntityTrait, QueryFilter, QueryOrder, Set};

use crate::db::entity::board_review_config::{self, GLOBAL_CONFIG_ID};
use crate::db::entity::board_task::BoardAgentKind;
use crate::db::entity::board_task_review::{self, BoardReviewKind, BoardReviewStatus};
use crate::db::sea::cap::sealed::Access;
use crate::db::sea::cap::{Read, WriteTx};
use crate::db::types::{EpochMs, SqlBool};

pub struct BoardTaskReviewInsert<'a> {
    pub id: &'a str,
    pub task_id: &'a str,
    pub conversation_id: &'a str,
    pub kind: BoardReviewKind,
    pub generation: i32,
    pub status: BoardReviewStatus,
    pub agent_kind: BoardAgentKind,
    pub acp_agent_id: Option<&'a str>,
    pub provider_id: Option<&'a str>,
    pub model_id: Option<&'a str>,
    pub worktree_path: &'a str,
    pub mutation_worktree_path: Option<&'a str>,
    pub summary: Option<&'a str>,
    pub now: EpochMs,
}

pub struct BoardReviewConfigUpsert<'a> {
    pub project_id: Option<&'a str>,
    pub pair_agent_kind: Option<BoardAgentKind>,
    pub pair_acp_agent_id: Option<&'a str>,
    pub pair_provider_id: Option<&'a str>,
    pub pair_model: Option<&'a str>,
    pub final_agent_kind: Option<BoardAgentKind>,
    pub final_acp_agent_id: Option<&'a str>,
    pub final_provider_id: Option<&'a str>,
    pub final_model: Option<&'a str>,
    pub lark_notify_enabled: bool,
    pub lark_notify_receive_id: Option<&'a str>,
    pub lark_notify_after_secs: i32,
    pub now: EpochMs,
}

/// Effective runner selected for a review track after merging project override
/// over global default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveReviewRunner {
    pub agent_kind: BoardAgentKind,
    pub acp_agent_id: Option<String>,
    pub provider_id: Option<String>,
    pub model: Option<String>,
}

/// Merged configuration for a project (project override wins field-by-field
/// over the global default).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveBoardReviewConfig {
    pub pair: EffectiveReviewRunner,
    pub final_gate: EffectiveReviewRunner,
    pub lark_notify_enabled: bool,
    pub lark_notify_receive_id: Option<String>,
    pub lark_notify_after_secs: i32,
}

pub async fn insert_review(tx: &WriteTx, row: &BoardTaskReviewInsert<'_>) -> Result<board_task_review::Model, DbErr> {
    let model = board_task_review::ActiveModel {
        id: Set(row.id.to_owned()),
        task_id: Set(row.task_id.to_owned()),
        conversation_id: Set(row.conversation_id.to_owned()),
        kind: Set(row.kind),
        generation: Set(row.generation),
        status: Set(row.status),
        agent_kind: Set(row.agent_kind),
        acp_agent_id: Set(row.acp_agent_id.map(str::to_owned)),
        provider_id: Set(row.provider_id.map(str::to_owned)),
        model_id: Set(row.model_id.map(str::to_owned)),
        worktree_path: Set(row.worktree_path.to_owned()),
        mutation_worktree_path: Set(row.mutation_worktree_path.map(str::to_owned)),
        summary: Set(row.summary.map(str::to_owned)),
        created_at: Set(row.now),
        updated_at: Set(row.now),
    };
    board_task_review::Entity::insert(model)
        .exec_with_returning(tx.conn()?)
        .await
}

pub async fn get_review(db: &impl Read, id: &str) -> Result<Option<board_task_review::Model>, DbErr> {
    board_task_review::Entity::find_by_id(id).one(db.conn()?).await
}

pub async fn for_conversation(
    db: &impl Read,
    conversation_id: &str,
) -> Result<Option<board_task_review::Model>, DbErr> {
    board_task_review::Entity::find()
        .filter(board_task_review::Column::ConversationId.eq(conversation_id))
        .one(db.conn()?)
        .await
}

pub async fn list_for_task(db: &impl Read, task_id: &str) -> Result<Vec<board_task_review::Model>, DbErr> {
    board_task_review::Entity::find()
        .filter(board_task_review::Column::TaskId.eq(task_id))
        .order_by_asc(board_task_review::Column::CreatedAt)
        .all(db.conn()?)
        .await
}

pub async fn list_all(db: &impl Read) -> Result<Vec<board_task_review::Model>, DbErr> {
    board_task_review::Entity::find()
        .order_by_asc(board_task_review::Column::CreatedAt)
        .all(db.conn()?)
        .await
}

pub async fn next_generation(db: &impl Read, task_id: &str, kind: BoardReviewKind) -> Result<i32, DbErr> {
    let rows = board_task_review::Entity::find()
        .filter(board_task_review::Column::TaskId.eq(task_id))
        .filter(board_task_review::Column::Kind.eq(kind))
        .all(db.conn()?)
        .await?;
    Ok(rows.iter().map(|r| r.generation).max().unwrap_or(0) + 1)
}

pub async fn set_status(
    tx: &WriteTx,
    id: &str,
    status: BoardReviewStatus,
    summary: Option<&str>,
    now: EpochMs,
) -> Result<u64, DbErr> {
    let mut update = board_task_review::Entity::update_many()
        .col_expr(board_task_review::Column::Status, Expr::value(status))
        .col_expr(board_task_review::Column::UpdatedAt, Expr::value(now));
    if let Some(summary) = summary {
        update = update.col_expr(board_task_review::Column::Summary, Expr::value(summary.to_owned()));
    }
    let done = update
        .filter(board_task_review::Column::Id.eq(id))
        .exec(tx.conn()?)
        .await?;
    Ok(done.rows_affected)
}

pub async fn clear_mutation_worktree(tx: &WriteTx, id: &str, now: EpochMs) -> Result<u64, DbErr> {
    let done = board_task_review::Entity::update_many()
        .col_expr(
            board_task_review::Column::MutationWorktreePath,
            Expr::value(Option::<String>::None),
        )
        .col_expr(board_task_review::Column::UpdatedAt, Expr::value(now))
        .filter(board_task_review::Column::Id.eq(id))
        .exec(tx.conn()?)
        .await?;
    Ok(done.rows_affected)
}

pub async fn get_config(db: &impl Read, project_id: Option<&str>) -> Result<Option<board_review_config::Model>, DbErr> {
    let id = project_id.unwrap_or(GLOBAL_CONFIG_ID);
    board_review_config::Entity::find_by_id(id).one(db.conn()?).await
}

pub async fn upsert_config(
    tx: &WriteTx,
    row: &BoardReviewConfigUpsert<'_>,
) -> Result<board_review_config::Model, DbErr> {
    let id = row.project_id.unwrap_or(GLOBAL_CONFIG_ID);
    let existing = board_review_config::Entity::find_by_id(id).one(tx.conn()?).await?;
    if existing.is_some() {
        board_review_config::Entity::update_many()
            .col_expr(
                board_review_config::Column::PairAgentKind,
                Expr::value(row.pair_agent_kind),
            )
            .col_expr(
                board_review_config::Column::PairAcpAgentId,
                Expr::value(row.pair_acp_agent_id.map(str::to_owned)),
            )
            .col_expr(
                board_review_config::Column::PairProviderId,
                Expr::value(row.pair_provider_id.map(str::to_owned)),
            )
            .col_expr(
                board_review_config::Column::PairModel,
                Expr::value(row.pair_model.map(str::to_owned)),
            )
            .col_expr(
                board_review_config::Column::FinalAgentKind,
                Expr::value(row.final_agent_kind),
            )
            .col_expr(
                board_review_config::Column::FinalAcpAgentId,
                Expr::value(row.final_acp_agent_id.map(str::to_owned)),
            )
            .col_expr(
                board_review_config::Column::FinalProviderId,
                Expr::value(row.final_provider_id.map(str::to_owned)),
            )
            .col_expr(
                board_review_config::Column::FinalModel,
                Expr::value(row.final_model.map(str::to_owned)),
            )
            .col_expr(
                board_review_config::Column::LarkNotifyEnabled,
                Expr::value(SqlBool::from(row.lark_notify_enabled)),
            )
            .col_expr(
                board_review_config::Column::LarkNotifyReceiveId,
                Expr::value(row.lark_notify_receive_id.map(str::to_owned)),
            )
            .col_expr(
                board_review_config::Column::LarkNotifyAfterSecs,
                Expr::value(row.lark_notify_after_secs),
            )
            .col_expr(board_review_config::Column::UpdatedAt, Expr::value(row.now))
            .filter(board_review_config::Column::Id.eq(id))
            .exec(tx.conn()?)
            .await?;
        board_review_config::Entity::find_by_id(id)
            .one(tx.conn()?)
            .await?
            .ok_or_else(|| DbErr::RecordNotFound(format!("board_review_config `{id}` disappeared")))
    } else {
        let model = board_review_config::ActiveModel {
            id: Set(id.to_owned()),
            project_id: Set(row.project_id.map(str::to_owned)),
            pair_agent_kind: Set(row.pair_agent_kind),
            pair_acp_agent_id: Set(row.pair_acp_agent_id.map(str::to_owned)),
            pair_provider_id: Set(row.pair_provider_id.map(str::to_owned)),
            pair_model: Set(row.pair_model.map(str::to_owned)),
            final_agent_kind: Set(row.final_agent_kind),
            final_acp_agent_id: Set(row.final_acp_agent_id.map(str::to_owned)),
            final_provider_id: Set(row.final_provider_id.map(str::to_owned)),
            final_model: Set(row.final_model.map(str::to_owned)),
            lark_notify_enabled: Set(SqlBool::from(row.lark_notify_enabled)),
            lark_notify_receive_id: Set(row.lark_notify_receive_id.map(str::to_owned)),
            lark_notify_after_secs: Set(row.lark_notify_after_secs),
            updated_at: Set(row.now),
        };
        board_review_config::Entity::insert(model)
            .exec_with_returning(tx.conn()?)
            .await
    }
}

pub async fn delete_project_override(tx: &WriteTx, project_id: &str) -> Result<u64, DbErr> {
    let done = board_review_config::Entity::delete_by_id(project_id)
        .exec(tx.conn()?)
        .await?;
    Ok(done.rows_affected)
}

fn pair_runner_of(row: &board_review_config::Model) -> Option<EffectiveReviewRunner> {
    row.pair_agent_kind.map(|agent_kind| EffectiveReviewRunner {
        agent_kind,
        acp_agent_id: row.pair_acp_agent_id.clone(),
        provider_id: row.pair_provider_id.clone(),
        model: row.pair_model.clone(),
    })
}

fn final_runner_of(row: &board_review_config::Model) -> Option<EffectiveReviewRunner> {
    row.final_agent_kind.map(|agent_kind| EffectiveReviewRunner {
        agent_kind,
        acp_agent_id: row.final_acp_agent_id.clone(),
        provider_id: row.final_provider_id.clone(),
        model: row.final_model.clone(),
    })
}

fn default_runner() -> EffectiveReviewRunner {
    EffectiveReviewRunner {
        agent_kind: BoardAgentKind::Native,
        acp_agent_id: None,
        provider_id: None,
        model: None,
    }
}

/// Resolve the effective global default configuration from the optional
/// `global` row (`project_id IS NULL`).
pub fn resolve_global_config(global: Option<&board_review_config::Model>) -> EffectiveBoardReviewConfig {
    let pair = global.and_then(pair_runner_of).unwrap_or_else(default_runner);
    let final_gate = global
        .and_then(final_runner_of)
        .or_else(|| global.and_then(pair_runner_of))
        .unwrap_or_else(default_runner);
    EffectiveBoardReviewConfig {
        pair,
        final_gate,
        lark_notify_enabled: global.is_some_and(|g| bool::from(g.lark_notify_enabled)),
        lark_notify_receive_id: global.and_then(|g| g.lark_notify_receive_id.clone()),
        lark_notify_after_secs: global.map_or(180, |g| g.lark_notify_after_secs),
    }
}

/// Resolve the effective reviewer & Lark notification config for a project:
/// each runner (`pair` / `final_gate`) is selected as one atomic unit so a
/// provider id and model name from different layers can never be mixed.
pub async fn resolve_effective_config(db: &impl Read, project_id: &str) -> Result<EffectiveBoardReviewConfig, DbErr> {
    let global = get_config(db, None).await?;
    let project = get_config(db, Some(project_id)).await?;

    let pair = project
        .as_ref()
        .and_then(pair_runner_of)
        .or_else(|| global.as_ref().and_then(pair_runner_of))
        .unwrap_or_else(default_runner);

    let final_gate = project
        .as_ref()
        .and_then(final_runner_of)
        .or_else(|| global.as_ref().and_then(final_runner_of))
        .or_else(|| project.as_ref().and_then(pair_runner_of))
        .or_else(|| global.as_ref().and_then(pair_runner_of))
        .unwrap_or_else(default_runner);

    let (lark_notify_enabled, lark_notify_receive_id, lark_notify_after_secs) = if let Some(proj) = &project {
        (
            bool::from(proj.lark_notify_enabled),
            proj.lark_notify_receive_id
                .clone()
                .or_else(|| global.as_ref().and_then(|g| g.lark_notify_receive_id.clone())),
            proj.lark_notify_after_secs,
        )
    } else if let Some(glob) = &global {
        (
            bool::from(glob.lark_notify_enabled),
            glob.lark_notify_receive_id.clone(),
            glob.lark_notify_after_secs,
        )
    } else {
        (false, None, 180)
    };

    Ok(EffectiveBoardReviewConfig {
        pair,
        final_gate,
        lark_notify_enabled,
        lark_notify_receive_id,
        lark_notify_after_secs,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::entity::project::{self, ProjectSource};
    use crate::db::sea::ops::{project as project_ops, provider as provider_ops};
    use crate::db::sea::sea_test_db;

    #[tokio::test]
    async fn project_override_wins_over_global_default_and_can_disable_lark() {
        let db = sea_test_db().await;
        db.write(async |tx| {
            provider_ops::create(tx, provider_ops::tests::provider_row("prov-a", 0)).await?;
            provider_ops::create(tx, provider_ops::tests::provider_row("prov-b", 1)).await?;
            project_ops::create(
                tx,
                project::Model {
                    id: "p1".into(),
                    name: "repo".into(),
                    path: Some("/repo".into()),
                    source_type: ProjectSource::Local,
                    source_id: None,
                    channel_kind: None,
                    assistant_id: None,
                    description: None,
                    created_at: 1,
                    updated_at: 1,
                },
            )
            .await?;
            upsert_config(
                tx,
                &BoardReviewConfigUpsert {
                    project_id: None,
                    pair_agent_kind: Some(BoardAgentKind::Native),
                    pair_acp_agent_id: None,
                    pair_provider_id: Some("prov-a"),
                    pair_model: Some("global-pair"),
                    final_agent_kind: Some(BoardAgentKind::Native),
                    final_acp_agent_id: None,
                    final_provider_id: Some("prov-b"),
                    final_model: Some("global-final"),
                    lark_notify_enabled: true,
                    lark_notify_receive_id: Some("ou_global"),
                    lark_notify_after_secs: 180,
                    now: 1,
                },
            )
            .await?;
            Ok::<_, DbErr>(())
        })
        .await
        .unwrap();

        let eff = resolve_effective_config(&db, "p1").await.unwrap();
        assert_eq!(eff.pair.provider_id.as_deref(), Some("prov-a"));
        assert_eq!(eff.pair.model.as_deref(), Some("global-pair"));
        assert_eq!(eff.final_gate.provider_id.as_deref(), Some("prov-b"));
        assert_eq!(eff.final_gate.model.as_deref(), Some("global-final"));
        assert!(eff.lark_notify_enabled);
        assert_eq!(eff.lark_notify_receive_id.as_deref(), Some("ou_global"));

        // Project overrides pair runner while inheriting global final_gate
        // cleanly (never mixing project pair's provider/model into final_gate).
        db.write(async |tx| {
            upsert_config(
                tx,
                &BoardReviewConfigUpsert {
                    project_id: Some("p1"),
                    pair_agent_kind: Some(BoardAgentKind::Native),
                    pair_acp_agent_id: None,
                    pair_provider_id: Some("prov-b"),
                    pair_model: Some("proj-pair"),
                    final_agent_kind: None,
                    final_acp_agent_id: None,
                    final_provider_id: None,
                    final_model: None,
                    lark_notify_enabled: false,
                    lark_notify_receive_id: None,
                    lark_notify_after_secs: 60,
                    now: 2,
                },
            )
            .await?;
            Ok::<_, DbErr>(())
        })
        .await
        .unwrap();

        let eff2 = resolve_effective_config(&db, "p1").await.unwrap();
        assert_eq!(eff2.pair.provider_id.as_deref(), Some("prov-b"));
        assert_eq!(eff2.pair.model.as_deref(), Some("proj-pair"));
        assert_eq!(eff2.final_gate.provider_id.as_deref(), Some("prov-b"));
        assert_eq!(eff2.final_gate.model.as_deref(), Some("global-final"));
        assert!(!eff2.lark_notify_enabled);
        assert_eq!(eff2.lark_notify_after_secs, 60);

        // Deleting project override restores global default.
        db.write(async |tx| delete_project_override(tx, "p1").await)
            .await
            .unwrap();
        let eff3 = resolve_effective_config(&db, "p1").await.unwrap();
        assert_eq!(eff3.pair.provider_id.as_deref(), Some("prov-a"));
        assert_eq!(eff3.pair.model.as_deref(), Some("global-pair"));
        assert!(eff3.lark_notify_enabled);
    }
}
