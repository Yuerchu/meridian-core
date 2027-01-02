//! Shared Auto-Dream background memory consolidation commands.

use crate::agent::dream::{self, DreamConfig, DreamModelSelection};
use crate::commands::CommandCtx;
use crate::db::entity::dream_run::DreamTrigger;
use crate::db::entity::memory::{GLOBAL_SCOPE_ID, MemoryScope};
use crate::db::sea::ops::dream as dream_ops;
use crate::ipc::dream::{
    DreamConfigInfoResponse, DreamConfigUpdateRequest, DreamRunInfoResponse, DreamRunListRequest, DreamRunListResponse,
    DreamRunRestoreInfoResponse, DreamRunRestoreRequest, DreamRunStartRequest,
};
use crate::util::now_ms;

pub async fn get_dream_config(ctx: &CommandCtx) -> Result<DreamConfigInfoResponse, String> {
    let cfg = dream::read_config(&ctx.db).await?;
    Ok(cfg.into())
}

pub async fn set_dream_config(
    ctx: &CommandCtx,
    request: DreamConfigUpdateRequest,
) -> Result<DreamConfigInfoResponse, String> {
    let next = DreamConfig {
        enabled: request.enabled,
        model: request.model.0.map(|m| DreamModelSelection {
            provider_id: m.provider_id,
            model_id: m.model_id,
        }),
        cooldown_hours: request.cooldown_hours,
        min_turns: request.min_turns,
        daily_budget_usd: request.daily_budget_usd,
    };
    next.validate()?;
    let now = now_ms();
    ctx.db
        .write({
            let cfg = next.clone();
            async move |tx| {
                dream::write_config(tx, &cfg, now)
                    .await
                    .map_err(crate::db::sea::DbErr::Custom)
            }
        })
        .await
        .map_err(|e| e.to_string())?;
    Ok(next.into())
}

pub async fn list_dream_runs(ctx: &CommandCtx, request: DreamRunListRequest) -> Result<DreamRunListResponse, String> {
    let scope_filter = match (request.scope.0, request.scope_id.0) {
        (Some(scope), Some(scope_id)) => Some((scope, scope_id)),
        (Some(scope @ (MemoryScope::ClientGlobal | MemoryScope::ChannelGlobal)), None) => {
            Some((scope, GLOBAL_SCOPE_ID.to_string()))
        }
        (None, None) => None,
        (Some(_), None) => return Err("scope_id is required when filtering by project or external_subject".into()),
        (None, Some(_)) => return Err("scope is required when scope_id is provided".into()),
    };
    // domain-default: optional dream run history page size when omitted by the caller
    let limit = request.limit.0.unwrap_or(20).clamp(1, 200);
    let rows = dream_ops::list_runs(&ctx.db, scope_filter.as_ref().map(|(s, id)| (*s, id.as_str())), limit)
        .await
        .map_err(|e| e.to_string())?;
    Ok(rows.into_iter().map(Into::into).collect())
}

pub async fn start_dream_run(ctx: &CommandCtx, request: DreamRunStartRequest) -> Result<DreamRunInfoResponse, String> {
    let scope_id = match request.scope {
        MemoryScope::ClientGlobal | MemoryScope::ChannelGlobal => GLOBAL_SCOPE_ID.to_string(),
        MemoryScope::Project | MemoryScope::ExternalSubject => {
            let trimmed = request.scope_id.trim();
            if trimmed.is_empty() {
                return Err("scope_id must not be empty".to_string());
            }
            trimmed.to_string()
        }
    };
    let run = Box::pin(ctx.dream.run_scope(request.scope, &scope_id, DreamTrigger::Manual)).await?;
    Ok(run.into())
}

pub async fn restore_dream_run(
    ctx: &CommandCtx,
    request: DreamRunRestoreRequest,
) -> Result<DreamRunRestoreInfoResponse, String> {
    let run_id = request.run_id.trim().to_string();
    if run_id.is_empty() {
        return Err("run_id must not be empty".to_string());
    }
    let now = now_ms();
    let restored_count = ctx
        .db
        .write({
            let run_id = run_id.clone();
            async move |tx| dream_ops::undo_pruned_memories(tx, &run_id, now).await
        })
        .await
        .map_err(|e| e.to_string())??;
    Ok(DreamRunRestoreInfoResponse { run_id, restored_count })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::CommandCapabilities;
    use crate::ipc::RequiredNullable;
    use crate::services::bare_services;

    #[tokio::test]
    async fn list_and_restore_validate_scope_and_run_id() {
        let tmp = tempfile::tempdir().unwrap();
        let services = bare_services(tmp.path()).await;
        let ctx = services.command_ctx(CommandCapabilities::server_member());

        assert!(
            list_dream_runs(
                &ctx,
                DreamRunListRequest {
                    scope: RequiredNullable(Some(MemoryScope::Project)),
                    scope_id: RequiredNullable(None),
                    limit: RequiredNullable(None),
                }
            )
            .await
            .is_err()
        );
        assert!(
            list_dream_runs(
                &ctx,
                DreamRunListRequest {
                    scope: RequiredNullable(None),
                    scope_id: RequiredNullable(Some("proj-1".into())),
                    limit: RequiredNullable(None),
                }
            )
            .await
            .is_err()
        );
        assert!(
            list_dream_runs(
                &ctx,
                DreamRunListRequest {
                    scope: RequiredNullable(Some(MemoryScope::ClientGlobal)),
                    scope_id: RequiredNullable(None),
                    limit: RequiredNullable(None),
                }
            )
            .await
            .is_ok()
        );
        assert!(
            restore_dream_run(&ctx, DreamRunRestoreRequest { run_id: "   ".into() })
                .await
                .is_err()
        );
    }
}
