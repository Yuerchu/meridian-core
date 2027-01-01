//! Shared IPC contracts for multi-domain image and video generation.

use serde::{Deserialize, Serialize};

use crate::db::entity::media_generation::{MediaGenerationDomain, MediaGenerationSource, MediaGenerationStatus};
use crate::ipc::{I64String, RequiredNullable};
use crate::media::{MediaGenerationParams, MediaGenerationRecord, MediaReferenceRole, StoredMediaAsset};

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
    pub seed: RequiredNullable<I64String>,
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

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct MediaGenerationParamsInfoResponse {
    pub aspect_ratio: Option<String>,
    pub size: Option<String>,
    pub quality: Option<String>,
    pub count: Option<u32>,
    pub resolution: Option<String>,
    pub duration_seconds: Option<u32>,
    pub seed: Option<I64String>,
    pub generate_audio: Option<bool>,
}

impl From<MediaGenerationParams> for MediaGenerationParamsInfoResponse {
    fn from(params: MediaGenerationParams) -> Self {
        Self {
            aspect_ratio: params.aspect_ratio,
            size: params.size,
            quality: params.quality,
            count: params.count,
            resolution: params.resolution,
            duration_seconds: params.duration_seconds,
            seed: params.seed.map(I64String::new),
            generate_audio: params.generate_audio,
        }
    }
}

/// Strict boundary decoder for persisted `media_generations.params_json` rows.
///
/// Persisted snapshots may omit optional keys (for example `"{}"` or rows
/// written before a newer parameter was added), so omitted keys default to
/// `None`, while malformed JSON, wrong field types, and unknown fields are
/// rejected.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredMediaGenerationParams {
    #[serde(default)]
    aspect_ratio: Option<String>,
    #[serde(default)]
    size: Option<String>,
    #[serde(default)]
    quality: Option<String>,
    #[serde(default)]
    count: Option<u32>,
    #[serde(default)]
    resolution: Option<String>,
    #[serde(default)]
    duration_seconds: Option<u32>,
    #[serde(default)]
    seed: Option<i64>,
    #[serde(default)]
    generate_audio: Option<bool>,
}

impl From<StoredMediaGenerationParams> for MediaGenerationParamsInfoResponse {
    fn from(params: StoredMediaGenerationParams) -> Self {
        Self {
            aspect_ratio: params.aspect_ratio,
            size: params.size,
            quality: params.quality,
            count: params.count,
            resolution: params.resolution,
            duration_seconds: params.duration_seconds,
            seed: params.seed.map(I64String::new),
            generate_audio: params.generate_audio,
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
    pub params: MediaGenerationParamsInfoResponse,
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
        let raw_params: serde_json::Value = serde_json::from_str(&record.params_json)
            .map_err(|err| format!("media generation `{}` has invalid params_json: {err}", record.id))?;
        if !raw_params.is_object() {
            return Err(format!(
                "media generation `{}` has invalid params_json: expected a JSON object",
                record.id
            ));
        }
        let params: StoredMediaGenerationParams = serde_json::from_value(raw_params)
            .map_err(|err| format!("media generation `{}` has invalid params_json: {err}", record.id))?;
        Ok(Self {
            id: record.id,
            capability_domain: MediaGenerationDomain::parse(&record.capability_domain)?,
            logical_model_id: record.logical_model_id,
            deployment_id: record.deployment_id,
            provider_id: record.provider_id,
            remote_model_id: record.remote_model_id,
            protocol_id: record.protocol_id,
            prompt: record.prompt,
            params: params.into(),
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

    fn sample_record(params_json: &str) -> MediaGenerationRecord {
        MediaGenerationRecord {
            id: "gen-1".into(),
            capability_domain: "image_gen".into(),
            logical_model_id: None,
            deployment_id: None,
            provider_id: None,
            remote_model_id: None,
            protocol_id: None,
            prompt: "a cat".into(),
            params_json: params_json.into(),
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
        }
    }

    #[test]
    fn media_generation_info_response_rejects_unknown_enum_values() {
        let record = sample_record("{}");
        let ok = MediaGenerationInfoResponse::try_from(record.clone()).unwrap();
        assert_eq!(ok.capability_domain, MediaGenerationDomain::ImageGen);
        assert_eq!(ok.status, MediaGenerationStatus::Succeeded);
        assert_eq!(ok.source, MediaGenerationSource::Studio);
        assert_eq!(ok.params, MediaGenerationParamsInfoResponse::default());

        let mut bad_status = record;
        bad_status.status = "bogus".into();
        assert!(MediaGenerationInfoResponse::try_from(bad_status).is_err());
    }

    #[test]
    fn media_generation_info_response_decodes_typed_params_and_serializes_all_keys() {
        let record =
            sample_record(r#"{"aspect_ratio":"16:9","count":2,"duration_seconds":8,"seed":42,"generate_audio":true}"#);
        let response = MediaGenerationInfoResponse::try_from(record).unwrap();
        assert_eq!(
            response.params,
            MediaGenerationParamsInfoResponse {
                aspect_ratio: Some("16:9".into()),
                size: None,
                quality: None,
                count: Some(2),
                resolution: None,
                duration_seconds: Some(8),
                seed: Some(I64String::new(42)),
                generate_audio: Some(true),
            }
        );

        let serialized = serde_json::to_value(&response).unwrap();
        assert!(serialized.get("params_json").is_none());
        assert_eq!(
            serialized["params"],
            json!({
                "aspect_ratio": "16:9",
                "size": null,
                "quality": null,
                "count": 2,
                "resolution": null,
                "duration_seconds": 8,
                "seed": "42",
                "generate_audio": true,
            })
        );
    }

    #[test]
    fn media_generation_seed_is_lossless_across_create_request_and_response() {
        let cases: &[(Option<i64>, serde_json::Value, &str)] = &[
            (
                Some(i64::MIN),
                json!("-9223372036854775808"),
                r#""seed":"-9223372036854775808""#,
            ),
            (
                Some(i64::MAX),
                json!("9223372036854775807"),
                r#""seed":"9223372036854775807""#,
            ),
            (
                Some((1_i64 << 53) + 1),
                json!("9007199254740993"),
                r#""seed":"9007199254740993""#,
            ),
            (Some(42), json!("42"), r#""seed":"42""#),
            (Some(0), json!("0"), r#""seed":"0""#),
            (None, serde_json::Value::Null, r#""seed":null"#),
        ];

        for (expected_i64, wire_seed, expected_wire_fragment) in cases {
            let create_payload = json!({
                "capability_domain": "image_gen",
                "logical_model_id": null,
                "prompt": "a cat",
                "reference_images": [],
                "aspect_ratio": null,
                "size": null,
                "quality": null,
                "count": null,
                "resolution": null,
                "duration_seconds": null,
                "seed": wire_seed,
                "generate_audio": null,
                "conversation_id": null,
            });
            let req: MediaGenerationCreateRequest = serde_json::from_value(create_payload).unwrap();
            let internal_seed: Option<i64> = req.seed.into_option().map(Into::into);
            assert_eq!(internal_seed, *expected_i64);

            // Persist internal i64 via MediaGenerationParams and decode back at IPC boundary.
            let persisted = serde_json::to_string(&MediaGenerationParams {
                seed: internal_seed,
                ..MediaGenerationParams::default()
            })
            .unwrap();
            let response = MediaGenerationInfoResponse::try_from(sample_record(&persisted)).unwrap();
            assert_eq!(response.params.seed, expected_i64.map(I64String::new));

            let wire_json = serde_json::to_string(&response).unwrap();
            assert!(
                wire_json.contains(expected_wire_fragment),
                "expected wire JSON to contain `{expected_wire_fragment}`, got: {wire_json}"
            );
            let wire_val: serde_json::Value = serde_json::from_str(&wire_json).unwrap();
            assert_eq!(&wire_val["params"]["seed"], wire_seed);
        }

        // Create request must reject raw JSON numbers, non-canonical strings, out-of-range values, and omitted key.
        let base_create = json!({
            "capability_domain": "image_gen",
            "logical_model_id": null,
            "prompt": "a cat",
            "reference_images": [],
            "aspect_ratio": null,
            "size": null,
            "quality": null,
            "count": null,
            "resolution": null,
            "duration_seconds": null,
            "seed": "42",
            "generate_audio": null,
            "conversation_id": null,
        });
        for bad_seed in [
            json!(42),
            json!(9_007_199_254_740_993_i64),
            json!(i64::MAX),
            json!("01"),
            json!("-0"),
            json!("+42"),
            json!("9223372036854775808"),
            json!("-9223372036854775809"),
        ] {
            let mut bad = base_create.clone();
            bad["seed"] = bad_seed.clone();
            assert!(
                serde_json::from_value::<MediaGenerationCreateRequest>(bad).is_err(),
                "create request must reject invalid seed {bad_seed}"
            );
        }
        let mut omitted = base_create;
        omitted.as_object_mut().unwrap().remove("seed");
        assert!(serde_json::from_value::<MediaGenerationCreateRequest>(omitted).is_err());

        // Persisted params_json boundary must reject out-of-range / float / string seeds.
        for bad_persisted in [r#"{"seed":9223372036854775808}"#, r#"{"seed":1.5}"#, r#"{"seed":"42"}"#] {
            assert!(
                MediaGenerationInfoResponse::try_from(sample_record(bad_persisted)).is_err(),
                "TryFrom must reject invalid persisted params_json {bad_persisted}"
            );
        }
    }

    #[test]
    fn media_generation_info_response_rejects_invalid_params_json() {
        // Malformed JSON
        let err = MediaGenerationInfoResponse::try_from(sample_record("{")).unwrap_err();
        assert!(err.contains("invalid params_json"), "unexpected error: {err}");

        // Wrong field type
        let err = MediaGenerationInfoResponse::try_from(sample_record(r#"{"count":"wrong"}"#)).unwrap_err();
        assert!(err.contains("invalid params_json"), "unexpected error: {err}");

        // Unknown field
        let err = MediaGenerationInfoResponse::try_from(sample_record(r#"{"unexpected":true}"#)).unwrap_err();
        assert!(err.contains("invalid params_json"), "unexpected error: {err}");

        // Non-object JSON (arrays would otherwise match serde's derived seq visitor)
        for non_object in ["[]", "null", "42", r#""16:9""#] {
            let err = MediaGenerationInfoResponse::try_from(sample_record(non_object)).unwrap_err();
            assert!(
                err.contains("expected a JSON object"),
                "unexpected error for {non_object}: {err}"
            );
        }
    }
}
