//! Shared IPC contracts for provider configuration, catalog discovery,
//! capabilities, balances, and API key management.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::codex_auth;
use crate::db::entity::provider;
use crate::decimal::Decimal;
use crate::files::ReadableMime;
use crate::ipc::{RequiredNullable, patch_nullable};
use crate::provider::registry::{
    ApiFormat, CredentialKind, LocalInferenceBackend, ProviderType, TransportProfile, validate_local_backend,
    validate_stored_contract,
};
use crate::provider::{
    CapabilityDomain, ConfigFieldKind, DeferredToolMode, InterleavedReasoningField, PromptCacheTtl,
    ProviderCapabilities, ServerToolKind, ThinkingStyle, balance, canonical_models, catalog, models,
};

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProviderInfoResponse {
    pub id: String,
    pub name: String,
    pub provider_type: ProviderType,
    pub base_url: String,
    pub is_enabled: bool,
    pub sort_order: i32,
    pub created_at: i64,
    pub updated_at: i64,
    pub api_format: ApiFormat,
    pub catalog_id: Option<String>,
    pub credential_kind: CredentialKind,
    pub transport_profile: TransportProfile,
    /// Which logo to draw, or `None` to derive one from `catalog_id`.
    pub icon: Option<String>,
    /// Whether this row's requests are shaped like Codex CLI under `responses`.
    pub codex_request_shape: bool,
    pub local_backend: Option<LocalInferenceBackend>,
    pub capability_domain: CapabilityDomain,
    pub config_json: Option<BTreeMap<String, serde_json::Value>>,
}

impl TryFrom<provider::Model> for ProviderInfoResponse {
    type Error = String;

    fn try_from(row: provider::Model) -> Result<Self, Self::Error> {
        validate_stored_contract(
            row.provider_type.as_str(),
            row.api_format.as_str(),
            row.transport_profile.as_str(),
            row.credential_kind.as_str(),
        )?;
        validate_local_backend(row.provider_type, row.local_backend)?;
        let config_json = row
            .config_json
            .as_deref()
            .map(|raw| {
                serde_json::from_str::<BTreeMap<String, serde_json::Value>>(raw)
                    .map_err(|error| format!("invalid persisted provider.config_json: {error}"))
            })
            .transpose()?;
        Ok(Self {
            id: row.id,
            name: row.name,
            provider_type: row.provider_type,
            base_url: row.base_url,
            is_enabled: row.is_enabled.get(),
            sort_order: row.sort_order,
            created_at: row.created_at,
            updated_at: row.updated_at,
            api_format: row.api_format,
            catalog_id: row.catalog_id,
            credential_kind: row.credential_kind,
            transport_profile: row.transport_profile,
            icon: row.icon,
            codex_request_shape: row.codex_request_shape.get(),
            local_backend: row.local_backend,
            capability_domain: row.capability_domain,
            config_json,
        })
    }
}

pub type ProviderListResponse = Vec<ProviderInfoResponse>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProviderCatalogWebsitesInfoResponse {
    pub official: Option<String>,
    pub api_key: Option<String>,
    pub docs: Option<String>,
    pub models: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProviderCatalogAuthOptionInfoResponse {
    pub id: String,
    pub credential_kind: CredentialKind,
    pub transport_profile: TransportProfile,
    pub api_formats: Vec<ApiFormat>,
    pub default_base_url: BTreeMap<ApiFormat, String>,
}

impl TryFrom<&catalog::AuthOption> for ProviderCatalogAuthOptionInfoResponse {
    type Error = String;

    fn try_from(value: &catalog::AuthOption) -> Result<Self, Self::Error> {
        let credential_kind = CredentialKind::parse(&value.credential_kind)?;
        let transport_profile = TransportProfile::parse(&value.transport_profile)?;
        let api_formats = value
            .api_formats
            .iter()
            .map(|format| ApiFormat::parse(format))
            .collect::<Result<Vec<_>, _>>()?;
        let default_base_url = value
            .default_base_url
            .iter()
            .map(|(format, url)| {
                let format = ApiFormat::parse(format)?;
                Ok((format, url.clone()))
            })
            .collect::<Result<BTreeMap<_, _>, String>>()?;
        Ok(Self {
            id: value.id.clone(),
            credential_kind,
            transport_profile,
            api_formats,
            default_base_url,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProviderCatalogModelGroupInfoResponse {
    pub family: String,
    pub ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProviderCatalogConfigFieldOptionInfoResponse {
    pub value: String,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProviderCatalogConfigFieldInfoResponse {
    pub key: String,
    pub label: String,
    pub kind: ConfigFieldKind,
    pub required: bool,
    pub secret: bool,
    pub default_value: Option<String>,
    pub placeholder: Option<String>,
    pub options: Vec<ProviderCatalogConfigFieldOptionInfoResponse>,
    pub visible_when_protocol: Option<Vec<String>>,
    pub visible_when_auth: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProviderCatalogEntryInfoResponse {
    pub id: String,
    pub provider_type: ProviderType,
    pub name: String,
    pub icon: String,
    pub domains: Vec<CapabilityDomain>,
    pub balance: bool,
    pub websites: ProviderCatalogWebsitesInfoResponse,
    pub auth: Vec<ProviderCatalogAuthOptionInfoResponse>,
    pub config_fields: Vec<ProviderCatalogConfigFieldInfoResponse>,
    pub models: Vec<ProviderCatalogModelGroupInfoResponse>,
}

impl TryFrom<&catalog::CatalogEntry> for ProviderCatalogEntryInfoResponse {
    type Error = String;

    fn try_from(value: &catalog::CatalogEntry) -> Result<Self, Self::Error> {
        Ok(Self {
            id: value.id.clone(),
            provider_type: ProviderType::parse(&value.provider_type)?,
            name: value.name.clone(),
            icon: value.icon.clone(),
            domains: value.domains.clone(),
            balance: value.balance,
            websites: ProviderCatalogWebsitesInfoResponse {
                official: value.websites.official.clone(),
                api_key: value.websites.api_key.clone(),
                docs: value.websites.docs.clone(),
                models: value.websites.models.clone(),
            },
            auth: value
                .auth
                .iter()
                .map(TryInto::try_into)
                .collect::<Result<Vec<_>, _>>()?,
            config_fields: value
                .config_fields
                .iter()
                .map(|field| ProviderCatalogConfigFieldInfoResponse {
                    key: field.key.clone(),
                    label: field.label.clone(),
                    kind: field.kind,
                    required: field.required,
                    secret: field.secret,
                    default_value: field.default_value.clone(),
                    placeholder: field.placeholder.clone(),
                    options: field
                        .options
                        .iter()
                        .map(|opt| ProviderCatalogConfigFieldOptionInfoResponse {
                            value: opt.value.clone(),
                            label: opt.label.clone(),
                        })
                        .collect(),
                    visible_when_protocol: field.visible_when_protocol.clone(),
                    visible_when_auth: field.visible_when_auth.clone(),
                })
                .collect(),
            models: value
                .models
                .iter()
                .map(|group| ProviderCatalogModelGroupInfoResponse {
                    family: group.family.clone(),
                    ids: group.ids.clone(),
                })
                .collect(),
        })
    }
}

pub type ProviderCatalogEntryListResponse = Vec<ProviderCatalogEntryInfoResponse>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProviderModelInfoResponse {
    pub id: String,
    pub name: String,
    pub suggested_canonical_id: Option<String>,
    pub suggested_protocol: Option<String>,
    pub suggested_domain: CapabilityDomain,
}

impl From<models::ModelInfo> for ProviderModelInfoResponse {
    fn from(value: models::ModelInfo) -> Self {
        let canonical = canonical_models::canonicalize_model_id(&value.id);
        let suggested_domain = canonical
            .as_ref()
            .map(canonical_models::CanonicalModelMatch::capability_domain)
            .unwrap_or(CapabilityDomain::Chat);
        Self {
            id: value.id,
            name: value.name,
            suggested_canonical_id: canonical.as_ref().map(|m| m.canonical_id.clone()),
            suggested_protocol: canonical.and_then(|m| m.canonical_protocols.first().cloned()),
            suggested_domain,
        }
    }
}

pub type ProviderModelListResponse = Vec<ProviderModelInfoResponse>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProviderBalanceAccountInfoResponse {
    pub currency: String,
    pub total_balance: Decimal,
    pub granted_balance: Option<Decimal>,
    pub topped_up_balance: Option<Decimal>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProviderBalanceInfoResponse {
    pub is_available: bool,
    pub accounts: Vec<ProviderBalanceAccountInfoResponse>,
}

impl From<balance::ProviderBalance> for ProviderBalanceInfoResponse {
    fn from(value: balance::ProviderBalance) -> Self {
        Self {
            is_available: value.is_available,
            accounts: value
                .accounts
                .into_iter()
                .map(|account| ProviderBalanceAccountInfoResponse {
                    currency: account.currency,
                    total_balance: account.total_balance,
                    granted_balance: account.granted_balance,
                    topped_up_balance: account.topped_up_balance,
                })
                .collect(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ThinkingEffort {
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl ThinkingEffort {
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "minimal" => Ok(Self::Minimal),
            "low" => Ok(Self::Low),
            "medium" => Ok(Self::Medium),
            "high" => Ok(Self::High),
            "xhigh" => Ok(Self::Xhigh),
            "max" => Ok(Self::Max),
            _ => Err(format!("unknown provider capability effort `{value}`")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CapabilityVerbosity {
    Low,
    Medium,
    High,
}

impl CapabilityVerbosity {
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "low" => Ok(Self::Low),
            "medium" => Ok(Self::Medium),
            "high" => Ok(Self::High),
            _ => Err(format!("unknown provider capability verbosity `{value}`")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProviderCapabilitiesInfoResponse {
    pub supports_tools: bool,
    pub supports_streaming_tools: bool,
    pub supports_thinking: bool,
    pub supports_thinking_off: bool,
    pub readable_mime_types: Vec<ReadableMime>,
    pub max_context_tokens: Option<u32>,
    pub max_output_tokens: Option<u32>,
    pub supports_temperature: bool,
    pub supports_top_p: bool,
    pub max_temperature: Option<f32>,
    pub thinking_style: ThinkingStyle,
    pub supported_efforts: Vec<ThinkingEffort>,
    pub default_effort: Option<ThinkingEffort>,
    pub supports_fast: bool,
    pub fast_mode_headers: BTreeMap<String, String>,
    pub interleaved_reasoning_field: Option<InterleavedReasoningField>,
    pub supports_verbosity: bool,
    pub default_verbosity: Option<CapabilityVerbosity>,
    pub server_tools: Vec<ServerToolKind>,
    pub supports_remote_compaction: bool,
    pub responses_lite: bool,
    pub supported_cache_ttls: Vec<PromptCacheTtl>,
    pub default_cache_ttl: Option<PromptCacheTtl>,
    pub default_cache_ttl_secs: Option<u32>,
    pub deferred_tool_mode: DeferredToolMode,
    pub image_token_estimate: Option<u32>,
    pub file_token_estimate: Option<u32>,
}

impl TryFrom<ProviderCapabilities> for ProviderCapabilitiesInfoResponse {
    type Error = String;

    fn try_from(value: ProviderCapabilities) -> Result<Self, Self::Error> {
        Ok(Self {
            supports_tools: value.supports_tools,
            supports_streaming_tools: value.supports_streaming_tools,
            supports_thinking: value.supports_thinking,
            supports_thinking_off: value.supports_thinking_off,
            readable_mime_types: value.readable_mime_types,
            max_context_tokens: value.max_context_tokens,
            max_output_tokens: value.max_output_tokens,
            supports_temperature: value.supports_temperature,
            supports_top_p: value.supports_top_p,
            max_temperature: value.max_temperature,
            thinking_style: value.thinking_style,
            supported_efforts: value
                .supported_efforts
                .iter()
                .map(|effort| ThinkingEffort::parse(effort))
                .collect::<Result<Vec<_>, _>>()?,
            default_effort: value.default_effort.as_deref().map(ThinkingEffort::parse).transpose()?,
            supports_fast: value.supports_fast,
            fast_mode_headers: value.fast_mode_headers,
            interleaved_reasoning_field: value.interleaved_reasoning_field,
            supports_verbosity: value.supports_verbosity,
            default_verbosity: value
                .default_verbosity
                .as_deref()
                .map(CapabilityVerbosity::parse)
                .transpose()?,
            server_tools: value.server_tools,
            supports_remote_compaction: value.supports_remote_compaction,
            responses_lite: value.responses_lite,
            supported_cache_ttls: value.supported_cache_ttls,
            default_cache_ttl: value.default_cache_ttl,
            default_cache_ttl_secs: value.default_cache_ttl_secs,
            deferred_tool_mode: value.deferred_tool_mode,
            image_token_estimate: value.image_token_estimate,
            file_token_estimate: value.file_token_estimate,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CodexAuthStorage {
    File,
    Keyring,
}

impl CodexAuthStorage {
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "file" => Ok(Self::File),
            "keyring" => Ok(Self::Keyring),
            _ => Err(format!("unknown Codex auth storage `{value}`")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CodexAuthStatusResponse {
    pub logged_in: bool,
    pub email: Option<String>,
    pub plan: Option<String>,
    pub storage: Option<CodexAuthStorage>,
    pub codex_home: Option<String>,
    pub problem: Option<String>,
}

impl TryFrom<codex_auth::AuthStatus> for CodexAuthStatusResponse {
    type Error = String;

    fn try_from(value: codex_auth::AuthStatus) -> Result<Self, Self::Error> {
        Ok(Self {
            logged_in: value.logged_in,
            email: value.email,
            plan: value.plan,
            storage: value.storage.as_deref().map(CodexAuthStorage::parse).transpose()?,
            codex_home: value.codex_home,
            problem: value.problem,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderCreateRequest {
    pub name: String,
    pub provider_type: ProviderType,
    pub base_url: String,
    pub api_format: RequiredNullable<ApiFormat>,
    pub catalog_id: RequiredNullable<String>,
    pub auth_option: RequiredNullable<String>,
    pub local_backend: RequiredNullable<LocalInferenceBackend>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderUpdateRequest {
    pub id: String,
    pub name: Option<String>,
    pub provider_type: Option<ProviderType>,
    pub base_url: Option<String>,
    pub is_enabled: Option<bool>,
    pub api_format: Option<ApiFormat>,
    pub credential_kind: Option<CredentialKind>,
    pub transport_profile: Option<TransportProfile>,
    #[serde(default, deserialize_with = "patch_nullable")]
    pub catalog_id: Option<RequiredNullable<String>>,
    /// Absent leaves the logo alone, `null` resets to catalog default, string selects a mark.
    #[serde(default, deserialize_with = "patch_nullable")]
    pub icon: Option<RequiredNullable<String>>,
    pub codex_request_shape: Option<bool>,
    #[serde(default, deserialize_with = "patch_nullable")]
    pub local_backend: Option<RequiredNullable<LocalInferenceBackend>>,
    #[serde(default, deserialize_with = "patch_nullable")]
    pub config_json: Option<RequiredNullable<BTreeMap<String, serde_json::Value>>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderDeleteRequest {
    pub id: String,
}

#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderKeyUpdateRequest {
    pub provider_id: String,
    pub api_key: String,
}

impl fmt::Debug for ProviderKeyUpdateRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderKeyUpdateRequest")
            .field("provider_id", &self.provider_id)
            .field("api_key", &"[REDACTED]")
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderKeyTestRequest {
    pub provider_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderModelFetchPolicy {
    CacheOnly,
    CacheFirst,
    ForceRemote,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderModelListRequest {
    pub provider_id: String,
    pub fetch_policy: ProviderModelFetchPolicy,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderBalanceReadRequest {
    pub provider_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderCapabilitiesReadRequest {
    pub provider_id: String,
    pub model_id: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn provider_key_update_request_redacts_api_key_in_debug() {
        let sentinel = "sk-SENTINEL_PROVIDER_KEY_77312";
        let req = ProviderKeyUpdateRequest {
            provider_id: "prov-1".into(),
            api_key: sentinel.into(),
        };
        let rendered = format!("{req:?}");
        assert!(!rendered.contains(sentinel));
        assert!(rendered.contains("[REDACTED]"));
        assert!(rendered.contains("prov-1"));
    }

    #[test]
    fn provider_update_distinguishes_omitted_vs_null_patch_nullable_and_rejects_unknown_fields() {
        let valid = json!({
            "id": "prov-1",
            "icon": null,
            "is_enabled": true
        });
        let parsed: ProviderUpdateRequest = serde_json::from_value(valid.clone()).unwrap();
        assert_eq!(parsed.icon, Some(RequiredNullable(None)));
        assert_eq!(parsed.catalog_id, None);
        assert_eq!(parsed.is_enabled, Some(true));

        let mut extra = valid;
        extra["extra"] = json!(1);
        assert!(serde_json::from_value::<ProviderUpdateRequest>(extra).is_err());
    }

    #[test]
    fn provider_balance_serializes_decimal_strings() {
        let balance = ProviderBalanceInfoResponse {
            is_available: true,
            accounts: vec![ProviderBalanceAccountInfoResponse {
                currency: "USD".into(),
                total_balance: "12.5".parse().unwrap(),
                granted_balance: Some("2.5".parse().unwrap()),
                topped_up_balance: None,
            }],
        };
        let encoded = serde_json::to_value(balance).unwrap();
        assert_eq!(encoded["accounts"][0]["total_balance"], "12.5");
        assert_eq!(encoded["accounts"][0]["granted_balance"], "2.5");
        assert_eq!(encoded["accounts"][0]["topped_up_balance"], serde_json::Value::Null);
    }

    #[test]
    fn catalog_auth_option_serializes_api_format_map_keys_as_snake_case() {
        let mut default_base_url = BTreeMap::new();
        default_base_url.insert(ApiFormat::ChatCompletions, "https://api.example.test/v1".into());
        let option = ProviderCatalogAuthOptionInfoResponse {
            id: "api_key".into(),
            credential_kind: CredentialKind::ApiKey,
            transport_profile: TransportProfile::Standard,
            api_formats: vec![ApiFormat::ChatCompletions],
            default_base_url,
        };
        let encoded = serde_json::to_value(option).unwrap();
        assert_eq!(
            encoded["default_base_url"],
            json!({ "chat_completions": "https://api.example.test/v1" })
        );
    }
}
