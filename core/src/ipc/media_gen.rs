//! Shared IPC contracts for multi-domain image and video generation.

use serde::{Deserialize, Serialize};

use crate::db::entity::media_generation::{MediaGenerationDomain, MediaGenerationSource, MediaGenerationStatus};
use crate::ipc::RequiredNullable;
use crate::media::{MediaGenerationRecord, MediaReferenceRole, StoredMediaAsset};

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MediaReferenceImageRequest {
    pub mime_type: String,
    pub base64_data: RequiredNullable<String>,
    pub existing_generation_id: RequiredNullable<String>,
    pub existing_asset_index: RequiredNullable<u32>,
    pub role: MediaReferenceRole,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MediaGenerationCreateRequest {
    pub capability_domain: MediaGenerationDomain,
    pub logical_model_id: RequiredNullable<String>,
    pub prompt: String,
    pub reference_images: Vec<MediaReferenceImageRequest>,
    pub aspect_ratio: RequiredNullable<String>,
    pub size: RequiredNullable<String>,
    pub quality: RequiredNullable<String>,
    pub count: RequiredNullable<u32>,
    pub resolution: RequiredNullable<String>,
    pub duration_seconds: RequiredNullable<u32>,
    pub seed: RequiredNullable<i64>,
    pub generate_audio: RequiredNullable<bool>,
    pub conversation_id: RequiredNullable<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MediaGenerationListRequest {
    pub capability_domain: RequiredNullable<MediaGenerationDomain>,
    pub limit: RequiredNullable<u64>,
    pub offset: RequiredNullable<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MediaGenerationReadRequest {
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MediaGenerationCancelRequest {
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MediaGenerationDeleteRequest {
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MediaGenerationExportRequest {
    pub id: String,
    pub asset_index: u32,
    pub destination_path: RequiredNullable<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MediaAssetInfoResponse {
    pub file_uri: String,
    pub relative_path: String,
    pub mime_type: String,
    pub bytes_len: u64,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub duration_seconds: Option<f64>,
    pub revised_prompt: Option<String>,
    pub produce_id: String,
    pub is_ai_generated: bool,
    pub watermark_snapshot: Option<String>,
}

impl From<StoredMediaAsset> for MediaAssetInfoResponse {
    fn from(asset: StoredMediaAsset) -> Self {
        Self {
            file_uri: asset.file_uri,
            relative_path: asset.relative_path,
            mime_type: asset.mime_type,
            bytes_len: asset.bytes_len,
            width: asset.width,
            height: asset.height,
            duration_seconds: asset.duration_seconds,
            revised_prompt: asset.revised_prompt,
            produce_id: asset.produce_id,
            is_ai_generated: asset.is_ai_generated,
            watermark_snapshot: asset.watermark_snapshot,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MediaGenerationInfoResponse {
    pub id: String,
    pub capability_domain: MediaGenerationDomain,
    pub logical_model_id: Option<String>,
    pub deployment_id: Option<String>,
    pub provider_id: Option<String>,
    pub remote_model_id: Option<String>,
    pub protocol_id: Option<String>,
    pub prompt: String,
    pub params_json: String,
    pub status: MediaGenerationStatus,
    pub progress_pct: Option<i32>,
    pub upstream_job_id: Option<String>,
    pub assets: Vec<MediaAssetInfoResponse>,
    pub error_message: Option<String>,
    pub conversation_id: Option<String>,
    pub source: MediaGenerationSource,
    pub created_at: i64,
    pub updated_at: i64,
    pub completed_at: Option<i64>,
}

pub type MediaGenerationListResponse = Vec<MediaGenerationInfoResponse>;

impl TryFrom<MediaGenerationRecord> for MediaGenerationInfoResponse {
    type Error = String;

    fn try_from(record: MediaGenerationRecord) -> Result<Self, Self::Error> {
        Ok(Self {
            id: record.id,
            capability_domain: MediaGenerationDomain::parse(&record.capability_domain)?,
            logical_model_id: record.logical_model_id,
            deployment_id: record.deployment_id,
            provider_id: record.provider_id,
            remote_model_id: record.remote_model_id,
            protocol_id: record.protocol_id,
            prompt: record.prompt,
            params_json: record.params_json,
            status: MediaGenerationStatus::parse(&record.status)?,
            progress_pct: record.progress_pct,
            upstream_job_id: record.upstream_job_id,
            assets: record.assets.into_iter().map(Into::into).collect(),
            error_message: record.error_message,
            conversation_id: record.conversation_id,
            source: MediaGenerationSource::parse(&record.source)?,
            created_at: record.created_at,
            updated_at: record.updated_at,
            completed_at: record.completed_at,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MediaGenerationExportResponse {
    pub generation_id: String,
    pub asset_index: u32,
    pub mime_type: String,
    pub bytes_len: u64,
    pub produce_id: String,
    pub written_path: Option<String>,
    pub base64_data: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn media_generation_list_request_requires_nullable_keys_and_rejects_unknown_fields() {
        let valid = json!({
            "capability_domain": null,
            "limit": 20,
            "offset": null
        });
        assert!(serde_json::from_value::<MediaGenerationListRequest>(valid.clone()).is_ok());

        let mut omitted = valid.clone();
        omitted.as_object_mut().unwrap().remove("offset");
        assert!(serde_json::from_value::<MediaGenerationListRequest>(omitted).is_err());

        let mut extra = valid;
        extra["extra"] = json!(true);
        assert!(serde_json::from_value::<MediaGenerationListRequest>(extra).is_err());
    }

    #[test]
    fn media_generation_info_response_rejects_unknown_enum_values() {
        let record = MediaGenerationRecord {
            id: "gen-1".into(),
            capability_domain: "image_gen".into(),
            logical_model_id: None,
            deployment_id: None,
            provider_id: None,
            remote_model_id: None,
            protocol_id: None,
            prompt: "a cat".into(),
            params_json: "{}".into(),
            status: "succeeded".into(),
            progress_pct: Some(100),
            upstream_job_id: None,
            assets: Vec::new(),
            error_message: None,
            conversation_id: None,
            source: "studio".into(),
            created_at: 1,
            updated_at: 2,
            completed_at: Some(2),
        };
        let ok = MediaGenerationInfoResponse::try_from(record.clone()).unwrap();
        assert_eq!(ok.capability_domain, MediaGenerationDomain::ImageGen);
        assert_eq!(ok.status, MediaGenerationStatus::Succeeded);
        assert_eq!(ok.source, MediaGenerationSource::Studio);

        let mut bad_status = record;
        bad_status.status = "bogus".into();
        assert!(MediaGenerationInfoResponse::try_from(bad_status).is_err());
    }
}
