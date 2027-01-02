//! Shared multi-domain image & video generation (`Studio` and gallery) commands.
//!
//! Enforces R11 (passing `ctx.cell_lease.clone()` into the spawned background
//! media job) and R14 (dual-mode export: base64 return works on all hosts while
//! writing to a caller-supplied `destination_path` requires
//! `ctx.capabilities.allow_local_file_write`).

use base64::Engine;

use crate::commands::CommandCtx;
use crate::db::entity::media_generation::MediaGenerationSource;
use crate::ipc::media_gen::{
    MediaGenerationCancelRequest, MediaGenerationCreateRequest, MediaGenerationDeleteRequest,
    MediaGenerationExportRequest, MediaGenerationExportResponse, MediaGenerationInfoResponse,
    MediaGenerationListRequest, MediaGenerationListResponse, MediaGenerationReadRequest,
};
use crate::media::{
    ExportWatermarkMode, ExportWatermarkPolicy, MediaGenerationJobSpec, MediaGenerationParams, MediaReference,
};

pub async fn create_media_generation(
    ctx: &CommandCtx,
    request: MediaGenerationCreateRequest,
) -> Result<MediaGenerationInfoResponse, String> {
    let runner = &ctx.media_runner;

    let mut reference_images = Vec::with_capacity(request.reference_images.len());
    for item in request.reference_images {
        if let Some(gen_id) = item.existing_generation_id.0 {
            let idx = item.existing_asset_index.0.unwrap_or(0) as usize;
            let existing = runner
                .get(&gen_id)
                .await?
                .ok_or_else(|| format!("referenced generation `{gen_id}` not found"))?;
            let asset = existing
                .assets
                .get(idx)
                .ok_or_else(|| format!("referenced asset index {idx} out of range for `{gen_id}`"))?;
            let abs_path = runner.store().resolve_relative(&asset.relative_path)?;
            let bytes = tokio::fs::read(&abs_path)
                .await
                .map_err(|err| format!("failed to read referenced clean original: {err}"))?;
            reference_images.push(MediaReference {
                mime_type: asset.mime_type.clone(),
                bytes,
                role: item.role,
            });
        } else if let Some(b64) = item.base64_data.0 {
            let raw = b64.split_once(",").map(|(_, data)| data).unwrap_or(b64.as_str()).trim();
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(raw)
                .map_err(|err| format!("invalid base64 reference image: {err}"))?;
            reference_images.push(MediaReference {
                mime_type: item.mime_type,
                bytes,
                role: item.role,
            });
        } else {
            return Err("reference image must specify either base64_data or existing_generation_id".into());
        }
    }

    let spec = MediaGenerationJobSpec {
        domain: request.capability_domain,
        logical_model_id: request.logical_model_id.0,
        prompt: request.prompt,
        reference_images,
        params: MediaGenerationParams {
            aspect_ratio: request.aspect_ratio.0,
            size: request.size.0,
            quality: request.quality.0,
            count: request.count.0,
            resolution: request.resolution.0,
            duration_seconds: request.duration_seconds.0,
            seed: request.seed.0.map(Into::into),
            generate_audio: request.generate_audio.0,
        },
        source: MediaGenerationSource::Studio,
        conversation_id: request.conversation_id.0,
    };

    let record = runner
        .submit_background_with_lease(spec, ctx.cell_lease.clone())
        .await?;
    record.try_into()
}

pub async fn list_media_generations(
    ctx: &CommandCtx,
    request: MediaGenerationListRequest,
) -> Result<MediaGenerationListResponse, String> {
    // domain-default: Studio gallery pagination size when caller omits explicit page size.
    let limit = request.limit.0.unwrap_or(50).min(200);
    let offset = request.offset.0.unwrap_or(0);
    let rows = ctx
        .media_runner
        .list(request.capability_domain.0, limit, offset)
        .await?;
    rows.into_iter().map(TryInto::try_into).collect()
}

pub async fn get_media_generation(
    ctx: &CommandCtx,
    request: MediaGenerationReadRequest,
) -> Result<Option<MediaGenerationInfoResponse>, String> {
    let row = ctx.media_runner.get(&request.id).await?;
    row.map(TryInto::try_into).transpose()
}

pub async fn cancel_media_generation(ctx: &CommandCtx, request: MediaGenerationCancelRequest) -> Result<bool, String> {
    ctx.media_runner.cancel(&request.id).await
}

pub async fn delete_media_generation(ctx: &CommandCtx, request: MediaGenerationDeleteRequest) -> Result<bool, String> {
    ctx.media_runner.delete(&request.id).await
}

pub async fn export_media_generation(
    ctx: &CommandCtx,
    request: MediaGenerationExportRequest,
) -> Result<MediaGenerationExportResponse, String> {
    let dest = request.destination_path.0.filter(|p| !p.trim().is_empty());
    if dest.is_some() && !ctx.capabilities.allow_local_file_write {
        return Err(
            "exporting media to a host filesystem path is only permitted on the local host; omit destination_path to receive base64_data"
                .into(),
        );
    }

    let (bytes, asset) = ctx
        .media_runner
        .export_asset(
            &request.id,
            request.asset_index as usize,
            ExportWatermarkPolicy {
                mode: ExportWatermarkMode::CleanOriginal,
            },
        )
        .await?;

    let bytes_len = bytes.len() as u64;
    if let Some(dest) = dest {
        tokio::fs::write(&dest, &bytes)
            .await
            .map_err(|err| format!("failed to write exported media to `{dest}`: {err}"))?;
        Ok(MediaGenerationExportResponse {
            generation_id: request.id,
            asset_index: request.asset_index,
            mime_type: asset.mime_type,
            bytes_len,
            produce_id: asset.produce_id,
            written_path: Some(dest),
            base64_data: None,
        })
    } else {
        let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
        Ok(MediaGenerationExportResponse {
            generation_id: request.id,
            asset_index: request.asset_index,
            mime_type: asset.mime_type,
            bytes_len,
            produce_id: asset.produce_id,
            written_path: None,
            base64_data: Some(encoded),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use tokio::sync::Notify;

    use super::*;
    use crate::commands::CommandCapabilities;
    use crate::db::entity::media_generation::{self, MediaGenerationDomain, MediaGenerationStatus};
    use crate::db::sea::ops::media_generation as media_ops;
    use crate::ipc::{I64String, RequiredNullable};
    use crate::media::{MediaRunner, StoredMediaAsset};
    use crate::services::bare_services;

    #[tokio::test]
    async fn export_media_generation_refuses_destination_path_when_remote_or_server_and_allows_base64() {
        let tmp = tempfile::tempdir().unwrap();
        let services = bare_services(tmp.path()).await;

        let (_abs, relative_path, file_uri) = services
            .media_runner
            .store()
            .write_original("gen-1", 0, "image/png", b"png-bytes")
            .await
            .unwrap();
        let asset = StoredMediaAsset {
            file_uri,
            relative_path,
            mime_type: "image/png".into(),
            bytes_len: b"png-bytes".len() as u64,
            width: None,
            height: None,
            duration_seconds: None,
            revised_prompt: None,
            produce_id: "p-1".into(),
            is_ai_generated: true,
            watermark_snapshot: None,
        };
        let row = media_generation::Model {
            id: "gen-1".into(),
            capability_domain: MediaGenerationDomain::ImageGen,
            logical_model_id: None,
            deployment_id: None,
            provider_id: None,
            remote_model_id: None,
            protocol_id: None,
            prompt: "a cat".into(),
            params_json: "{}".into(),
            status: MediaGenerationStatus::Succeeded,
            progress_pct: Some(100),
            upstream_job_id: None,
            result_files_json: Some(serde_json::to_string(&vec![asset]).unwrap()),
            error_message: None,
            conversation_id: None,
            source: MediaGenerationSource::Studio,
            created_at: 1,
            updated_at: 1,
            completed_at: Some(1),
        };
        services
            .db
            .write(async |tx| media_ops::insert(tx, row).await)
            .await
            .unwrap();

        let dest = tmp.path().join("out.png");
        let dest_str = dest.to_string_lossy().into_owned();

        // Remote refuses writing to host disk path.
        let remote_ctx = services.command_ctx(CommandCapabilities::desktop_remote());
        assert!(
            export_media_generation(
                &remote_ctx,
                MediaGenerationExportRequest {
                    id: "gen-1".into(),
                    asset_index: 0,
                    destination_path: RequiredNullable(Some(dest_str.clone())),
                }
            )
            .await
            .is_err()
        );
        assert!(!dest.exists());

        // Remote allows base64 return mode.
        let b64_resp = export_media_generation(
            &remote_ctx,
            MediaGenerationExportRequest {
                id: "gen-1".into(),
                asset_index: 0,
                destination_path: RequiredNullable(None),
            },
        )
        .await
        .unwrap();
        assert_eq!(b64_resp.written_path, None);
        assert_eq!(
            b64_resp.base64_data.as_deref(),
            Some(base64::engine::general_purpose::STANDARD.encode(b"png-bytes").as_str())
        );

        // Desktop local allows writing to host disk path.
        let local_ctx = services.command_ctx(CommandCapabilities::desktop());
        let file_resp = export_media_generation(
            &local_ctx,
            MediaGenerationExportRequest {
                id: "gen-1".into(),
                asset_index: 0,
                destination_path: RequiredNullable(Some(dest_str.clone())),
            },
        )
        .await
        .unwrap();
        assert_eq!(file_resp.written_path.as_deref(), Some(dest_str.as_str()));
        assert_eq!(file_resp.base64_data, None);
        assert_eq!(std::fs::read(&dest).unwrap(), b"png-bytes");
    }

    #[tokio::test]
    async fn create_media_generation_holds_cell_lease_for_background_job_lifetime_and_preserves_seed() {
        struct DropFlag(Arc<AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let services = bare_services(tmp.path()).await;
        let started = Arc::new(Notify::new());
        let gate = Arc::new(Notify::new());
        let observed_seed = Arc::new(std::sync::Mutex::new(None));
        let observed_cancel = Arc::new(AtomicBool::new(false));

        let started_c = Arc::clone(&started);
        let gate_c = Arc::clone(&gate);
        let seed_c = Arc::clone(&observed_seed);
        let cancel_c = Arc::clone(&observed_cancel);

        let runner = Arc::new(
            MediaRunner::new(
                services.db.clone(),
                Arc::clone(&services.secrets),
                services.events.clone(),
                tmp.path(),
            )
            .with_test_executor(Arc::new(move |_id, spec, token| {
                let started_c = Arc::clone(&started_c);
                let gate_c = Arc::clone(&gate_c);
                let seed_c = Arc::clone(&seed_c);
                let cancel_c = Arc::clone(&cancel_c);
                Box::pin(async move {
                    *seed_c.lock().unwrap() = spec.params.seed;
                    started_c.notify_one();
                    tokio::select! {
                        _ = token.cancelled() => {
                            cancel_c.store(true, Ordering::SeqCst);
                        }
                        _ = gate_c.notified() => {}
                    }
                    Ok(())
                })
            })),
        );

        let lease_dropped = Arc::new(AtomicBool::new(false));
        let mut ctx = services.command_ctx(CommandCapabilities::server_member());
        ctx.media_runner = Arc::clone(&runner);
        ctx.cell_lease = Some(Arc::new(DropFlag(Arc::clone(&lease_dropped))));

        let record = create_media_generation(
            &ctx,
            MediaGenerationCreateRequest {
                capability_domain: MediaGenerationDomain::ImageGen,
                logical_model_id: RequiredNullable(None),
                prompt: "sunrise".into(),
                reference_images: vec![],
                aspect_ratio: RequiredNullable(None),
                size: RequiredNullable(None),
                quality: RequiredNullable(None),
                count: RequiredNullable(Some(1)),
                resolution: RequiredNullable(None),
                duration_seconds: RequiredNullable(None),
                seed: RequiredNullable(Some(I64String::new(9_007_199_254_740_993))),
                generate_audio: RequiredNullable(None),
                conversation_id: RequiredNullable(None),
            },
        )
        .await
        .unwrap();
        assert_eq!(record.params.seed, Some(I64String::new(9_007_199_254_740_993)));

        // Drop the request CommandCtx immediately after submission.
        drop(ctx);
        started.notified().await;
        assert_eq!(*observed_seed.lock().unwrap(), Some(9_007_199_254_740_993));
        assert!(
            !lease_dropped.load(Ordering::SeqCst),
            "cell lease must remain held while background media job runs"
        );

        // Cancel via runner -> reaches original job -> releases lease.
        assert!(runner.cancel(&record.id).await.unwrap());
        for _ in 0..50 {
            if lease_dropped.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(observed_cancel.load(Ordering::SeqCst));
        assert!(lease_dropped.load(Ordering::SeqCst));
    }
}
