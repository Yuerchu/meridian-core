//! Shared unsent composer draft commands.
//!
//! Enforces R18's four-way host filesystem policy:
//! - Desktop local (`allow_new_local_file_paths = true`,
//!   `allow_draft_attachment_stat = true`): accepts absolute paths, probes disk
//!   existence outside the read snapshot.
//! - Desktop remote (`allow_new_local_file_paths = false`,
//!   `allow_existing_draft_attachments = true`, `allow_draft_attachment_stat = true`):
//!   preserves already-stored attachment references on cross-device edits and
//!   accurately reports their host existence, while rejecting brand-new
//!   caller-supplied host paths.
//! - Multi-tenant server (`allow_new_local_file_paths = false`,
//!   `allow_existing_draft_attachments = false`, `allow_draft_attachment_stat = false`):
//!   rejects all local filesystem attachment paths and never probes host disk.

use std::collections::HashSet;

use crate::commands::{CommandCapabilities, CommandCtx};
use crate::db::entity::composer_draft::DraftAttachment;
use crate::db::sea::DbErr;
use crate::db::sea::cap::{Db, Snapshot};
use crate::db::sea::ops::composer_draft as ops;
use crate::db::sea::ops::composer_draft::{ComposerDraftContent, DraftSlot, DraftWriteOutcome};
use crate::db::sea::ops::conversation;
use crate::ipc::RequiredNullable;
use crate::ipc::composer_draft::{
    ComposerDraftAttachmentInfoResponse, ComposerDraftAttachmentRequest, ComposerDraftConversationRefInfoResponse,
    ComposerDraftDeleteRequest, ComposerDraftInfoResponse, ComposerDraftReadRequest, ComposerDraftUpsertRequest,
    ComposerDraftWriteResponse,
};
use crate::util::now_ms;

fn write_response(outcome: DraftWriteOutcome, revision: i64) -> ComposerDraftWriteResponse {
    match outcome {
        DraftWriteOutcome::Applied => ComposerDraftWriteResponse {
            applied: true,
            revision,
        },
        DraftWriteOutcome::Stale { current_revision } => ComposerDraftWriteResponse {
            applied: false,
            revision: current_revision,
        },
    }
}

fn validate_revision(revision: i64) -> Result<(), String> {
    if revision <= 0 {
        return Err(format!("composer draft revision must be positive, got {revision}"));
    }
    Ok(())
}

/// Validate attachment path format and non-empty names. Refused rather than
/// silently filtered so clients never lose an attachment without notice.
fn validate_attachments_shape(
    attachments: Vec<ComposerDraftAttachmentRequest>,
) -> Result<Vec<DraftAttachment>, String> {
    attachments
        .into_iter()
        .map(|a| {
            if !std::path::Path::new(&a.path).is_absolute() {
                return Err(format!(
                    "composer draft attachment `{}` is not an absolute path and cannot be kept",
                    a.name
                ));
            }
            if a.name.is_empty() {
                return Err("composer draft attachment has an empty name".to_string());
            }
            Ok(DraftAttachment {
                path: a.path,
                name: a.name,
            })
        })
        .collect()
}

struct StoredDraft {
    conversation_id: Option<String>,
    revision: i64,
    updated_at: i64,
    content: ComposerDraftContent,
    conversation_refs: Vec<ComposerDraftConversationRefInfoResponse>,
}

/// Read the draft and its referenced conversation titles inside one snapshot so
/// a concurrent deletion cannot produce `exists: true` with no title.
async fn read_stored(db: &impl Snapshot, slot: &DraftSlot) -> Result<Option<StoredDraft>, DbErr> {
    let Some(row) = ops::get(db, slot).await? else {
        return Ok(None);
    };
    let (conversation_id, revision, updated_at) = (row.conversation_id.clone(), row.revision, row.updated_at);
    let content = ComposerDraftContent::from(row);

    let mut conversation_refs = Vec::with_capacity(content.conversation_refs.len());
    for id in &content.conversation_refs {
        let found = conversation::get(db, id).await?;
        conversation_refs.push(ComposerDraftConversationRefInfoResponse {
            id: id.clone(),
            exists: found.is_some(),
            title: found.and_then(|c| c.title),
        });
    }

    Ok(Some(StoredDraft {
        conversation_id,
        revision,
        updated_at,
        content,
        conversation_refs,
    }))
}

async fn read_draft(
    db: &Db,
    slot: &DraftSlot,
    capabilities: CommandCapabilities,
) -> Result<Option<ComposerDraftInfoResponse>, String> {
    let Some(stored) = db
        .read(async |tx| read_stored(tx, slot).await)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Ok(None);
    };

    let mut attachments = Vec::with_capacity(stored.content.attachments.len());
    for a in stored.content.attachments {
        let exists = if capabilities.allow_draft_attachment_stat {
            tokio::fs::metadata(&a.path).await.is_ok_and(|m| m.is_file())
        } else {
            false
        };
        attachments.push(ComposerDraftAttachmentInfoResponse {
            path: a.path,
            name: a.name,
            exists,
        });
    }

    Ok(Some(ComposerDraftInfoResponse {
        conversation_id: stored.conversation_id,
        body: stored.content.body,
        attachments,
        conversation_refs: stored.conversation_refs,
        revision: stored.revision,
        updated_at: stored.updated_at,
    }))
}

/// The draft a composer should open with, or `None` when absent.
pub async fn get_composer_draft(
    ctx: &CommandCtx,
    request: ComposerDraftReadRequest,
) -> Result<Option<ComposerDraftInfoResponse>, String> {
    let RequiredNullable(conversation_id) = request.conversation_id;
    read_draft(&ctx.db, &DraftSlot::for_conversation(conversation_id), ctx.capabilities).await
}

/// Store what a composer holds. An empty draft removes the row.
pub async fn set_composer_draft(
    ctx: &CommandCtx,
    request: ComposerDraftUpsertRequest,
) -> Result<ComposerDraftWriteResponse, String> {
    let ComposerDraftUpsertRequest {
        conversation_id: RequiredNullable(conversation_id),
        body,
        attachments,
        conversation_refs,
        revision,
    } = request;
    validate_revision(revision)?;

    let caps = ctx.capabilities;
    if !attachments.is_empty() && !caps.allow_new_local_file_paths && !caps.allow_existing_draft_attachments {
        return Err("local filesystem draft attachments are not permitted on this host".to_string());
    }
    let validated_attachments = validate_attachments_shape(attachments)?;
    let slot = DraftSlot::for_conversation(conversation_id);
    let content = ComposerDraftContent {
        body,
        attachments: validated_attachments,
        conversation_refs,
        sticker_id: None,
    };
    let now = now_ms();

    let result = ctx
        .db
        .write(async |tx| {
            // When new host paths are disallowed (e.g. desktop remote client),
            // allow preserving attachment references that were ALREADY stored
            // in this draft row, while refusing any brand-new path.
            if !content.attachments.is_empty() && !caps.allow_new_local_file_paths {
                let existing_paths: HashSet<String> = match ops::get(tx, &slot).await? {
                    Some(row) => ComposerDraftContent::from(row)
                        .attachments
                        .into_iter()
                        .map(|a| a.path)
                        .collect(),
                    None => HashSet::new(),
                };
                if let Some(rejected) = content.attachments.iter().find(|a| !existing_paths.contains(&a.path)) {
                    return Ok::<_, DbErr>(Err(format!(
                        "remote callers cannot attach new host file path `{}`; keep existing attachments or attach on the host",
                        rejected.name
                    )));
                }
            }
            let outcome = ops::save(tx, &slot, &content, revision, now).await?;
            Ok(Ok(outcome))
        })
        .await
        .map_err(|e| e.to_string())??;
    Ok(write_response(result, revision))
}

/// Forget a draft once what it held has been sent.
pub async fn delete_composer_draft(
    ctx: &CommandCtx,
    request: ComposerDraftDeleteRequest,
) -> Result<ComposerDraftWriteResponse, String> {
    let ComposerDraftDeleteRequest {
        conversation_id: RequiredNullable(conversation_id),
        revision,
    } = request;
    validate_revision(revision)?;
    let slot = DraftSlot::for_conversation(conversation_id);
    let now = now_ms();
    let outcome = ctx
        .db
        .write(async |tx| ops::clear(tx, &slot, revision, now).await)
        .await
        .map_err(|e| e.to_string())?;
    Ok(write_response(outcome, revision))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::bare_services;

    #[tokio::test]
    async fn desktop_remote_preserves_existing_attachments_and_rejects_new_paths_while_server_rejects_all() {
        let tmp = tempfile::tempdir().unwrap();
        let file_path = tmp.path().join("notes.txt");
        std::fs::write(&file_path, b"hello").unwrap();
        let abs_path = file_path.to_string_lossy().into_owned();
        let other_path = tmp.path().join("injected.txt").to_string_lossy().into_owned();

        let services = bare_services(tmp.path()).await;
        let local_ctx = services.command_ctx(CommandCapabilities::desktop());
        let remote_ctx = services.command_ctx(CommandCapabilities::desktop_remote());
        let server_ctx = services.command_ctx(CommandCapabilities::server_member());

        // 1. Desktop local saves a draft carrying a host file attachment.
        let saved = set_composer_draft(
            &local_ctx,
            ComposerDraftUpsertRequest {
                conversation_id: RequiredNullable(None),
                body: "initial".into(),
                attachments: vec![ComposerDraftAttachmentRequest {
                    path: abs_path.clone(),
                    name: "notes.txt".into(),
                }],
                conversation_refs: vec![],
                revision: 1,
            },
        )
        .await
        .unwrap();
        assert!(saved.applied);

        // 2. Desktop remote reads the draft and accurately sees `exists == true`.
        let fetched_remote = get_composer_draft(
            &remote_ctx,
            ComposerDraftReadRequest {
                conversation_id: RequiredNullable(None),
            },
        )
        .await
        .unwrap()
        .expect("draft exists");
        assert_eq!(fetched_remote.attachments.len(), 1);
        assert!(fetched_remote.attachments[0].exists);

        // 3. Desktop remote edits body while preserving the existing attachment -> ALLOWED.
        let updated = set_composer_draft(
            &remote_ctx,
            ComposerDraftUpsertRequest {
                conversation_id: RequiredNullable(None),
                body: "edited from phone".into(),
                attachments: vec![ComposerDraftAttachmentRequest {
                    path: abs_path.clone(),
                    name: "notes.txt".into(),
                }],
                conversation_refs: vec![],
                revision: 2,
            },
        )
        .await
        .unwrap();
        assert!(updated.applied);

        // 4. Desktop remote attempts to inject a NEW host path -> REJECTED.
        let err = set_composer_draft(
            &remote_ctx,
            ComposerDraftUpsertRequest {
                conversation_id: RequiredNullable(None),
                body: "try inject".into(),
                attachments: vec![
                    ComposerDraftAttachmentRequest {
                        path: abs_path.clone(),
                        name: "notes.txt".into(),
                    },
                    ComposerDraftAttachmentRequest {
                        path: other_path,
                        name: "injected.txt".into(),
                    },
                ],
                conversation_refs: vec![],
                revision: 3,
            },
        )
        .await
        .unwrap_err();
        assert!(err.contains("cannot attach new host file path"), "{err}");

        // 5. Server member never probes host disk and rejects any local attachment path.
        let fetched_server = get_composer_draft(
            &server_ctx,
            ComposerDraftReadRequest {
                conversation_id: RequiredNullable(None),
            },
        )
        .await
        .unwrap()
        .expect("draft exists");
        assert!(!fetched_server.attachments[0].exists);

        assert!(
            set_composer_draft(
                &server_ctx,
                ComposerDraftUpsertRequest {
                    conversation_id: RequiredNullable(None),
                    body: "server try".into(),
                    attachments: vec![ComposerDraftAttachmentRequest {
                        path: abs_path,
                        name: "notes.txt".into(),
                    }],
                    conversation_refs: vec![],
                    revision: 3,
                },
            )
            .await
            .is_err()
        );
    }
}
