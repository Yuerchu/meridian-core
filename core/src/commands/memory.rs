//! Shared layered memory and memory-subject commands.

use crate::commands::CommandCtx;
use crate::db::entity::memory::{
    self, DeletedBy, GLOBAL_SCOPE_ID, MAX_PINNED_SUBJECTS, MemoryChangeset, MemoryScope, MemoryType, Origin, Visibility,
};
use crate::db::sea::ops::memory as mem_ops;
use crate::ipc::memory::{
    MemoryCreateRequest, MemoryDeleteRequest, MemoryEnumsResponse, MemoryInfoResponse, MemoryListFilter,
    MemoryListRequest, MemoryListResponse, MemoryRestoreRequest, MemorySubjectDeleteRequest, MemorySubjectListResponse,
    MemorySubjectUpdateRequest, MemoryUpdateRequest,
};
use crate::util::now_ms;

/// Resolve the `(scope, scope_id)` pair addressed by the caller so frontends
/// never invent raw scope strings.
fn resolve_scope(
    scope: MemoryScope,
    project_id: Option<&str>,
    subject_scope_id: Option<&str>,
) -> Result<(MemoryScope, String), String> {
    let id = match scope {
        MemoryScope::Project => project_id
            .ok_or("A project must be selected for project-scoped memories")?
            .to_string(),
        MemoryScope::ClientGlobal | MemoryScope::ChannelGlobal => GLOBAL_SCOPE_ID.to_string(),
        MemoryScope::ExternalSubject => subject_scope_id
            .ok_or("A person must be selected for per-person memories")?
            .to_string(),
    };
    Ok((scope, id))
}

/// Build the row a scoped save writes, before quota validation.
fn scoped_memory(request: MemoryCreateRequest, now: i64) -> Result<memory::Model, String> {
    let (scope, scope_id) = resolve_scope(
        request.scope,
        request.project_id.0.as_deref(),
        request.subject_scope_id.0.as_deref(),
    )?;
    let visibility = if request.owner_only.0.unwrap_or(false) {
        Visibility::OwnerOnly
    } else {
        Visibility::Normal
    };
    let subject = match scope {
        MemoryScope::ExternalSubject => Some(scope_id.clone()),
        _ => request.subject_scope_id.0,
    };
    // `Desktop` is not in `Origin::group_visible()`, so channel layers use
    // `Admin` while client layers use `Desktop`.
    let origin = match scope {
        MemoryScope::Project | MemoryScope::ClientGlobal => Origin::Desktop,
        MemoryScope::ChannelGlobal | MemoryScope::ExternalSubject => Origin::Admin,
    };
    Ok(memory::Model {
        id: uuid::Uuid::new_v4().to_string(),
        scope_type: scope,
        scope_id,
        key: request.key,
        content: request.content,
        memory_type: request.memory_type.0.unwrap_or(MemoryType::General),
        subject_scope_id: subject,
        origin,
        visibility,
        source_session_id: None,
        deleted_at: None,
        deleted_by: None,
        created_at: now,
        updated_at: now,
    })
}

pub async fn list_memories(ctx: &CommandCtx, request: MemoryListRequest) -> Result<MemoryListResponse, String> {
    let rows = match request.filter {
        MemoryListFilter::All {} => mem_ops::list_all(&ctx.db).await.map_err(|e| e.to_string())?,
        MemoryListFilter::Project { project_id } => mem_ops::list_by_scope(&ctx.db, MemoryScope::Project, &project_id)
            .await
            .map_err(|e| e.to_string())?,
        MemoryListFilter::Trash { limit } => {
            // domain-default: a page size the caller did not ask about, not a fact about a model
            let limit =
                u64::try_from(limit.0.unwrap_or(200)).map_err(|_| "the trash page size must not be negative")?;
            mem_ops::list_trash(&ctx.db, limit).await.map_err(|e| e.to_string())?
        }
    };
    Ok(rows.into_iter().map(Into::into).collect())
}

pub async fn create_memory(ctx: &CommandCtx, request: MemoryCreateRequest) -> Result<MemoryInfoResponse, String> {
    let row = scoped_memory(request, now_ms())?;
    ctx.db
        .write(async |tx| mem_ops::remember(tx, row).await)
        .await
        .map_err(|e| e.to_string())?
        .map(Into::into)
}

pub async fn update_memory(ctx: &CommandCtx, request: MemoryUpdateRequest) -> Result<MemoryInfoResponse, String> {
    let MemoryUpdateRequest {
        id,
        content,
        memory_type,
        owner_only,
    } = request;
    let changeset = MemoryChangeset {
        content,
        memory_type,
        visibility: owner_only.map(|o| if o { Visibility::OwnerOnly } else { Visibility::Normal }),
        updated_at: Some(now_ms()),
    };
    ctx.db
        .write(async |tx| {
            // The length check reads the row it guards in the same write.
            if let Some(content) = &changeset.content {
                let Some(existing) = mem_ops::get(tx, &id).await? else {
                    return Ok(Err(format!("memory `{id}` not found")));
                };
                let checked =
                    mem_ops::validate(tx, existing.scope_type, &existing.scope_id, &existing.key, content).await?;
                if let Err(refused) = checked {
                    return Ok(Err(refused));
                }
            }
            mem_ops::update(tx, &id, changeset).await.map(Ok)
        })
        .await
        .map_err(|e| e.to_string())?
        .map(Into::into)
}

/// Soft-delete (default) or permanently purge memories.
pub async fn delete_memories(ctx: &CommandCtx, request: MemoryDeleteRequest) -> Result<usize, String> {
    let MemoryDeleteRequest { ids, permanent } = request;
    if permanent {
        ctx.db
            .write(async |tx| mem_ops::purge(tx, &ids).await)
            .await
            .map(|n| n as usize)
            .map_err(|e| e.to_string())
    } else {
        ctx.db
            .write(async |tx| mem_ops::soft_delete(tx, &ids, DeletedBy::Admin, now_ms()).await)
            .await
            .map(|n| n as usize)
            .map_err(|e| e.to_string())
    }
}

pub async fn list_memory_subjects(ctx: &CommandCtx) -> Result<MemorySubjectListResponse, String> {
    let rows = mem_ops::list_subjects(&ctx.db).await.map_err(|e| e.to_string())?;
    Ok(rows.into_iter().map(Into::into).collect())
}

pub async fn delete_memory_subject(ctx: &CommandCtx, request: MemorySubjectDeleteRequest) -> Result<usize, String> {
    ctx.db
        .write(async |tx| {
            mem_ops::forget_subject(tx, &request.subject_scope_id, true, DeletedBy::Admin, now_ms()).await
        })
        .await
        .map(|n| n as usize)
        .map_err(|e| e.to_string())
}

pub async fn update_memory_subject(ctx: &CommandCtx, request: MemorySubjectUpdateRequest) -> Result<(), String> {
    let MemorySubjectUpdateRequest {
        subject_scope_id,
        is_pinned,
        opted_out,
    } = request;
    ctx.db
        .write(async |tx| mem_ops::set_subject_flags(tx, &subject_scope_id, is_pinned.0, opted_out.0).await)
        .await
        .map_err(|e| e.to_string())?
        .map_err(|_| format!("Cannot pin more than {MAX_PINNED_SUBJECTS} people"))
}

pub async fn restore_memories(ctx: &CommandCtx, request: MemoryRestoreRequest) -> Result<usize, String> {
    ctx.db
        .write(async |tx| mem_ops::restore(tx, &request.ids, now_ms()).await)
        .await
        .map(|n| n as usize)
        .map_err(|e| e.to_string())
}

pub fn get_memory_enums() -> MemoryEnumsResponse {
    MemoryEnumsResponse::all()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::CommandCapabilities;
    use crate::ipc::RequiredNullable;
    use crate::services::bare_services;

    #[tokio::test]
    async fn memory_origin_mapping_soft_delete_restore_and_negative_trash_limit() {
        let tmp = tempfile::tempdir().unwrap();
        let services = bare_services(tmp.path()).await;
        let ctx = services.command_ctx(CommandCapabilities::server_member());

        let client_mem = create_memory(
            &ctx,
            MemoryCreateRequest {
                scope: MemoryScope::ClientGlobal,
                project_id: RequiredNullable(None),
                subject_scope_id: RequiredNullable(None),
                key: "style".into(),
                content: "concise".into(),
                memory_type: RequiredNullable(Some(MemoryType::Preference)),
                owner_only: RequiredNullable(Some(false)),
            },
        )
        .await
        .unwrap();
        assert_eq!(client_mem.origin, Origin::Desktop);

        let channel_mem = create_memory(
            &ctx,
            MemoryCreateRequest {
                scope: MemoryScope::ChannelGlobal,
                project_id: RequiredNullable(None),
                subject_scope_id: RequiredNullable(None),
                key: "rule".into(),
                content: "polite".into(),
                memory_type: RequiredNullable(None),
                owner_only: RequiredNullable(Some(true)),
            },
        )
        .await
        .unwrap();
        assert_eq!(channel_mem.origin, Origin::Admin);
        assert_eq!(channel_mem.visibility, Visibility::OwnerOnly);

        assert_eq!(
            delete_memories(
                &ctx,
                MemoryDeleteRequest {
                    ids: vec![client_mem.id.clone()],
                    permanent: false,
                }
            )
            .await
            .unwrap(),
            1
        );
        assert!(
            list_memories(
                &ctx,
                MemoryListRequest {
                    filter: MemoryListFilter::Trash {
                        limit: RequiredNullable(Some(-1)),
                    }
                }
            )
            .await
            .is_err()
        );
        assert_eq!(
            restore_memories(
                &ctx,
                MemoryRestoreRequest {
                    ids: vec![client_mem.id],
                }
            )
            .await
            .unwrap(),
            1
        );
    }
}
