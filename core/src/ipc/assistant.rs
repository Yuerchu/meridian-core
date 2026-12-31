//! Shared IPC contracts for assistant CRUD requests and responses.

use serde::{Deserialize, Serialize};

use crate::agent::cache_warmer::CacheExpiryPolicy;
use crate::db::entity::assistant;
use crate::db::types::Json;
use crate::ipc::{RequiredNullable, double_option};
use crate::provider::PromptCacheTtl;

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantCreateRequest {
    pub name: String,
    pub system_prompt: String,
    pub model_id: RequiredNullable<String>,
    pub temperature: RequiredNullable<f32>,
    pub top_p: RequiredNullable<f32>,
    pub max_tokens: RequiredNullable<i32>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantUpdateRequest {
    pub id: String,
    pub name: Option<String>,
    pub system_prompt: Option<String>,
    #[serde(default, deserialize_with = "double_option")]
    pub provider_id: Option<Option<String>>,
    #[serde(default, deserialize_with = "double_option")]
    pub model_id: Option<Option<String>>,
    #[serde(default, deserialize_with = "double_option")]
    pub temperature: Option<Option<f32>>,
    pub context_limit: Option<i32>,
    #[serde(default, deserialize_with = "double_option")]
    pub enabled_tools: Option<Option<Vec<String>>>,
    pub thinking_enabled: Option<bool>,
    #[serde(default, deserialize_with = "double_option")]
    pub thinking_budget: Option<Option<i32>>,
    pub auto_compact_enabled: Option<bool>,
    #[serde(default, deserialize_with = "double_option")]
    pub cache_ttl: Option<Option<PromptCacheTtl>>,
    pub cache_expiry_policy: Option<CacheExpiryPolicy>,
    pub cache_max_warm_count: Option<i32>,
    pub cache_compact_min_tokens: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantDeleteRequest {
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AssistantInfoResponse {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub avatar: Option<String>,
    pub system_prompt: String,
    pub provider_id: Option<String>,
    pub model_id: Option<String>,
    pub temperature: Option<f32>,
    pub top_p: Option<f32>,
    pub max_tokens: Option<i32>,
    pub is_default: bool,
    pub sort_order: i32,
    pub created_at: i64,
    pub updated_at: i64,
    pub context_limit: i32,
    pub compact_keep_recent_tokens: i32,
    pub enabled_tools: Option<Vec<String>>,
    pub thinking_enabled: bool,
    pub thinking_budget: Option<i32>,
    pub auto_compact_enabled: bool,
    pub cache_ttl: Option<PromptCacheTtl>,
    pub cache_expiry_policy: CacheExpiryPolicy,
    pub cache_max_warm_count: i32,
    pub cache_compact_min_tokens: i32,
    pub logical_model_id: Option<String>,
    pub deployment_id: Option<String>,
}

impl From<assistant::Model> for AssistantInfoResponse {
    fn from(row: assistant::Model) -> Self {
        Self {
            id: row.id,
            name: row.name,
            description: row.description,
            avatar: row.avatar,
            system_prompt: row.system_prompt,
            provider_id: row.provider_id,
            model_id: row.model_id,
            temperature: row.temperature,
            top_p: row.top_p,
            max_tokens: row.max_tokens,
            is_default: row.is_default.get(),
            sort_order: row.sort_order,
            created_at: row.created_at,
            updated_at: row.updated_at,
            context_limit: row.context_limit,
            compact_keep_recent_tokens: row.compact_keep_recent_tokens,
            enabled_tools: row.enabled_tools.map(Json::into_inner),
            thinking_enabled: row.thinking_enabled.get(),
            thinking_budget: row.thinking_budget,
            auto_compact_enabled: row.auto_compact_enabled.get(),
            cache_ttl: row.cache_ttl,
            cache_expiry_policy: row.cache_expiry_policy,
            cache_max_warm_count: row.cache_max_warm_count,
            cache_compact_min_tokens: row.cache_compact_min_tokens,
            logical_model_id: row.logical_model_id,
            deployment_id: row.deployment_id,
        }
    }
}

pub type AssistantListResponse = Vec<AssistantInfoResponse>;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn assistant_update_distinguishes_omitted_and_null_and_rejects_int_booleans() {
        let valid = json!({
            "id": "a-1",
            "thinking_enabled": true,
            "provider_id": null
        });
        let parsed: AssistantUpdateRequest = serde_json::from_value(valid.clone()).unwrap();
        assert_eq!(parsed.provider_id, Some(None));
        assert_eq!(parsed.model_id, None);
        assert_eq!(parsed.thinking_enabled, Some(true));

        let mut int_bool = valid;
        int_bool["thinking_enabled"] = json!(1);
        assert!(serde_json::from_value::<AssistantUpdateRequest>(int_bool).is_err());
    }
}
