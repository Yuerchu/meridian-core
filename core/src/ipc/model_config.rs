//! Shared IPC contracts for model profiles, provider model configs, logical
//! models, deployments, and typed capability overrides.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::agent::model_config as agent_model_config;
use crate::agent::pricing::{PriceTier, parse_tiers, validate_tiers};
use crate::db::entity::model_config;
use crate::db::entity::model_profile::{self, CapabilitySource};
use crate::decimal::Decimal;
use crate::files::ReadableMime;
use crate::ipc::provider::{CapabilityVerbosity, ThinkingEffort};
use crate::ipc::{RequiredNullable, patch_nullable};
use crate::provider::capabilities as core_capabilities;
use crate::provider::{
    CapabilityDomain, DeferredToolMode, InterleavedReasoningField, PromptCacheTtl, ProtocolCompliance, RoutingPolicy,
    ServerToolKind, ThinkingStyle, protocols,
};

#[derive(Debug, Clone, PartialEq, Default)]
enum OverrideField<T> {
    #[default]
    Unset,
    Set(T),
}

impl<T> OverrideField<T> {
    fn is_unset(&self) -> bool {
        matches!(self, Self::Unset)
    }
}

impl<'de, T> Deserialize<'de> for OverrideField<T>
where
    T: Deserialize<'de>,
{
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        T::deserialize(deserializer).map(Self::Set)
    }
}

impl<T> Serialize for OverrideField<T>
where
    T: Serialize,
{
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            Self::Set(value) => value.serialize(serializer),
            Self::Unset => Err(serde::ser::Error::custom("unset override field was not skipped")),
        }
    }
}

/// The closed first-party object carried by `model_configs.capability_overrides`.
///
/// `OverrideField` preserves the distinction between an omitted patch member
/// and an explicitly-null nullable member. It also makes `null` invalid for
/// boolean and enum fields instead of letting `Option<T>` reinterpret it as an
/// omitted override.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProviderCapabilityOverrides {
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    supports_tools: OverrideField<bool>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    supports_streaming_tools: OverrideField<bool>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    supports_thinking: OverrideField<bool>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    supports_thinking_off: OverrideField<bool>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    readable_mime_types: OverrideField<Vec<ReadableMime>>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    supports_temperature: OverrideField<bool>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    supports_top_p: OverrideField<bool>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    supports_fast: OverrideField<bool>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    fast_mode_headers: OverrideField<BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    interleaved_reasoning_field: OverrideField<Option<InterleavedReasoningField>>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    supports_verbosity: OverrideField<bool>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    thinking_style: OverrideField<ThinkingStyle>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    supported_efforts: OverrideField<Vec<ThinkingEffort>>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    server_tools: OverrideField<Vec<ServerToolKind>>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    supports_remote_compaction: OverrideField<bool>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    responses_lite: OverrideField<bool>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    default_effort: OverrideField<Option<ThinkingEffort>>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    default_verbosity: OverrideField<Option<CapabilityVerbosity>>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    max_context_tokens: OverrideField<Option<u32>>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    max_output_tokens: OverrideField<Option<u32>>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    max_temperature: OverrideField<Option<f32>>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    supported_cache_ttls: OverrideField<Vec<PromptCacheTtl>>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    default_cache_ttl: OverrideField<Option<PromptCacheTtl>>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    default_cache_ttl_secs: OverrideField<Option<u32>>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    deferred_tool_mode: OverrideField<DeferredToolMode>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    image_token_estimate: OverrideField<Option<u32>>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    file_token_estimate: OverrideField<Option<u32>>,
}

impl ProviderCapabilityOverrides {
    pub fn from_core(value: &core_capabilities::ProviderCapabilityOverrides) -> Result<Self, String> {
        let raw = value.to_storage_json()?;
        Self::from_storage_json(&raw)
    }

    pub fn from_storage_json(raw: &str) -> Result<Self, String> {
        let value: Self = serde_json::from_str(raw)
            .map_err(|error| format!("invalid persisted model_config.capability_overrides: {error}"))?;
        value.storage_json()?;
        Ok(value)
    }

    pub fn storage_json(&self) -> Result<String, String> {
        let raw = serde_json::to_string(self)
            .map_err(|error| format!("cannot encode model_config.capability_overrides: {error}"))?;
        core_capabilities::validate_overrides(Some(&raw))?;
        Ok(raw)
    }
}

pub fn validate_model_server_tools(tools: &[ServerToolKind]) -> Result<(), String> {
    let unique: BTreeSet<ServerToolKind> = tools.iter().copied().collect();
    if unique.len() != tools.len() {
        return Err("server_tools cannot contain duplicate names".into());
    }
    Ok(())
}

pub fn validate_protocol_id(protocol: &str) -> Result<(), String> {
    if protocols::BUILTIN_PROTOCOLS.iter().any(|p| p.id == protocol) {
        Ok(())
    } else {
        Err(format!("unknown wire protocol `{protocol}`"))
    }
}

fn parse_model_server_tools(raw: &str) -> Result<Vec<ServerToolKind>, String> {
    let tools: Vec<ServerToolKind> =
        serde_json::from_str(raw).map_err(|error| format!("invalid persisted model_config.server_tools: {error}"))?;
    validate_model_server_tools(&tools)?;
    Ok(tools)
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ModelProfileInfoResponse {
    pub id: String,
    pub name: String,
    pub canonical_id: Option<String>,
    pub capability_domain: CapabilityDomain,
    pub family: Option<String>,
    pub icon: Option<String>,
    pub routing_policy: RoutingPolicy,
    pub is_archived: bool,
    pub context_window: i32,
    pub compact_threshold: i32,
    pub max_output_tokens: Option<i32>,
    pub input_price: Option<Decimal>,
    pub output_price: Option<Decimal>,
    pub cache_read_price: Option<Decimal>,
    pub cache_write_price: Option<Decimal>,
    pub cache_write_1h_price: Option<Decimal>,
    pub cache_ttl: Option<PromptCacheTtl>,
    pub pricing_tiers: Vec<PriceTier>,
    pub derived_capabilities: Option<ProviderCapabilityOverrides>,
    pub capability_source: Option<CapabilitySource>,
    pub capability_overrides: Option<ProviderCapabilityOverrides>,
    pub model_count: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

impl ModelProfileInfoResponse {
    pub fn from_row(row: model_profile::Model, model_count: i64) -> Result<Self, String> {
        let pricing_tiers = parse_tiers(row.pricing_tiers.as_deref()).map_err(|error| error.to_string())?;
        let derived_capabilities = row
            .derived_capabilities
            .as_deref()
            .map(ProviderCapabilityOverrides::from_storage_json)
            .transpose()?;
        let capability_overrides = row
            .capability_overrides
            .as_deref()
            .map(ProviderCapabilityOverrides::from_storage_json)
            .transpose()?;
        Ok(Self {
            id: row.id,
            name: row.name,
            canonical_id: row.canonical_id,
            capability_domain: row.capability_domain,
            family: row.family,
            icon: row.icon,
            routing_policy: row.routing_policy,
            is_archived: row.is_archived.get(),
            context_window: row.context_window,
            compact_threshold: row.compact_threshold,
            max_output_tokens: row.max_output_tokens,
            input_price: row.input_price,
            output_price: row.output_price,
            cache_read_price: row.cache_read_price,
            cache_write_price: row.cache_write_price,
            cache_write_1h_price: row.cache_write_1h_price,
            cache_ttl: row.cache_ttl,
            pricing_tiers,
            derived_capabilities,
            capability_source: row.capability_source,
            capability_overrides,
            model_count,
            created_at: row.created_at,
            updated_at: row.updated_at,
        })
    }
}

pub type ModelProfileListResponse = Vec<ModelProfileInfoResponse>;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ModelPricingInfoResponse {
    pub input_price: Option<Decimal>,
    pub output_price: Option<Decimal>,
    pub cache_read_price: Option<Decimal>,
    pub cache_write_price: Option<Decimal>,
    pub cache_write_1h_price: Option<Decimal>,
    pub pricing_tiers: Vec<PriceTier>,
    pub server_tool_price: Option<Decimal>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ModelConfigInfoResponse {
    pub id: String,
    pub provider_id: String,
    pub model_id: String,
    pub profile: ModelProfileInfoResponse,
    pub protocol_override: Option<String>,
    pub is_enabled: bool,
    pub priority: i32,
    pub capability_overrides: Option<ProviderCapabilityOverrides>,
    pub overrides_pricing: bool,
    pub input_price: Option<Decimal>,
    pub output_price: Option<Decimal>,
    pub cache_read_price: Option<Decimal>,
    pub cache_write_price: Option<Decimal>,
    pub cache_write_1h_price: Option<Decimal>,
    pub pricing_tiers: Vec<PriceTier>,
    pub server_tools: Option<Vec<ServerToolKind>>,
    pub server_tool_price: Option<Decimal>,
    pub effective_pricing: ModelPricingInfoResponse,
    pub created_at: i64,
    pub updated_at: i64,
}

impl ModelConfigInfoResponse {
    pub fn from_rows(
        row: model_config::Model,
        profile: model_profile::Model,
        model_count: i64,
    ) -> Result<Self, String> {
        let resolved = agent_model_config::effective(&row, &profile);
        let effective_pricing = ModelPricingInfoResponse {
            input_price: resolved.input_price,
            output_price: resolved.output_price,
            cache_read_price: resolved.cache_read_price,
            cache_write_price: resolved.cache_write_price,
            cache_write_1h_price: resolved.cache_write_1h_price,
            pricing_tiers: parse_tiers(resolved.pricing_tiers.as_deref()).map_err(|error| error.to_string())?,
            server_tool_price: resolved.server_tool_price,
        };
        let pricing_tiers = parse_tiers(row.pricing_tiers.as_deref()).map_err(|error| error.to_string())?;
        let server_tools = row.server_tools.as_deref().map(parse_model_server_tools).transpose()?;
        let capability_overrides = row
            .capability_overrides
            .as_deref()
            .map(ProviderCapabilityOverrides::from_storage_json)
            .transpose()?;
        Ok(Self {
            id: row.id,
            provider_id: row.provider_id,
            model_id: row.model_id,
            profile: ModelProfileInfoResponse::from_row(profile, model_count)?,
            protocol_override: row.protocol_override,
            is_enabled: row.is_enabled.get(),
            priority: row.priority,
            capability_overrides,
            overrides_pricing: row.overrides_pricing.get(),
            input_price: row.input_price,
            output_price: row.output_price,
            cache_read_price: row.cache_read_price,
            cache_write_price: row.cache_write_price,
            cache_write_1h_price: row.cache_write_1h_price,
            pricing_tiers,
            server_tools,
            server_tool_price: row.server_tool_price,
            effective_pricing,
            created_at: row.created_at,
            updated_at: row.updated_at,
        })
    }
}

pub type ModelConfigListResponse = Vec<ModelConfigInfoResponse>;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ModelDeploymentInfoResponse {
    pub id: String,
    pub provider_id: String,
    pub provider_name: String,
    pub provider_icon: Option<String>,
    pub provider_catalog_id: Option<String>,
    pub provider_enabled: bool,
    pub model_id: String,
    pub profile_id: String,
    pub effective_protocol: String,
    pub protocol_override: Option<String>,
    pub compliance: ProtocolCompliance,
    pub is_enabled: bool,
    pub priority: i32,
    pub overrides_pricing: bool,
    pub effective_pricing: ModelPricingInfoResponse,
    pub capability_overrides: Option<ProviderCapabilityOverrides>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LogicalModelInfoResponse {
    pub profile: ModelProfileInfoResponse,
    pub deployments: Vec<ModelDeploymentInfoResponse>,
}

pub type LogicalModelListResponse = Vec<LogicalModelInfoResponse>;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PriceTierRequest {
    min_prompt_tokens: i64,
    input_price: Decimal,
    output_price: Decimal,
    cache_read_price: RequiredNullable<Decimal>,
    cache_write_price: RequiredNullable<Decimal>,
    cache_write_1h_price: RequiredNullable<Decimal>,
}

impl From<PriceTierRequest> for PriceTier {
    fn from(value: PriceTierRequest) -> Self {
        Self {
            min_prompt_tokens: value.min_prompt_tokens,
            input_price: value.input_price,
            output_price: value.output_price,
            cache_read_price: value.cache_read_price.0,
            cache_write_price: value.cache_write_price.0,
            cache_write_1h_price: value.cache_write_1h_price.0,
        }
    }
}

fn deserialize_price_tiers<'de, D>(deserializer: D) -> Result<Vec<PriceTier>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let requests = <Vec<PriceTierRequest> as serde::Deserialize>::deserialize(deserializer)?;
    Ok(requests.into_iter().map(Into::into).collect())
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelProfileUpsertRequest {
    pub id: RequiredNullable<String>,
    pub name: String,
    pub capability_domain: CapabilityDomain,
    pub context_window: i32,
    pub compact_threshold: i32,
    pub max_output_tokens: RequiredNullable<i32>,
    pub input_price: RequiredNullable<Decimal>,
    pub output_price: RequiredNullable<Decimal>,
    pub cache_read_price: RequiredNullable<Decimal>,
    pub cache_write_price: RequiredNullable<Decimal>,
    pub cache_write_1h_price: RequiredNullable<Decimal>,
    pub cache_ttl: RequiredNullable<PromptCacheTtl>,
    #[serde(deserialize_with = "deserialize_price_tiers")]
    pub pricing_tiers: Vec<PriceTier>,
    pub derived_capabilities: RequiredNullable<ProviderCapabilityOverrides>,
    pub capability_source: RequiredNullable<CapabilitySource>,
    pub capability_overrides: RequiredNullable<ProviderCapabilityOverrides>,
}

impl ModelProfileUpsertRequest {
    pub fn validate(mut self) -> Result<Self, String> {
        if self.name.trim().is_empty() {
            return Err("profile.name is required".into());
        }
        if self.capability_domain == CapabilityDomain::Chat {
            if self.context_window <= 0 {
                return Err("context_window must be positive".into());
            }
            if self.compact_threshold <= 0 || self.compact_threshold >= self.context_window {
                return Err("compact_threshold must be positive and smaller than context_window".into());
            }
        } else if self.context_window < 0 || self.compact_threshold < 0 {
            return Err("context_window and compact_threshold must be non-negative".into());
        }
        if self.max_output_tokens.0.is_some_and(|value| value <= 0) {
            return Err("max_output_tokens must be positive".into());
        }
        if self.input_price.0.is_some() != self.output_price.0.is_some() {
            return Err("input_price and output_price must be configured together".into());
        }
        for (field, value) in [
            ("input_price", self.input_price.0.as_ref()),
            ("output_price", self.output_price.0.as_ref()),
            ("cache_read_price", self.cache_read_price.0.as_ref()),
            ("cache_write_price", self.cache_write_price.0.as_ref()),
            ("cache_write_1h_price", self.cache_write_1h_price.0.as_ref()),
        ] {
            if value.is_some_and(Decimal::is_negative) {
                return Err(format!("profile.{field} must be non-negative"));
            }
        }
        if !self.pricing_tiers.is_empty() && self.input_price.0.is_none() {
            return Err("pricing_tiers requires configured input_price and output_price".into());
        }
        self.pricing_tiers = validate_tiers(self.pricing_tiers).map_err(|error| error.to_string())?;
        if let Some(derived) = self.derived_capabilities.0.as_ref() {
            derived.storage_json()?;
        }
        if let Some(overrides) = self.capability_overrides.0.as_ref() {
            overrides.storage_json()?;
        }
        Ok(self)
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelConfigUpsertRequest {
    pub provider_id: String,
    pub model_id: String,
    pub profile: ModelProfileUpsertRequest,
    pub protocol_override: RequiredNullable<String>,
    pub overrides_pricing: bool,
    pub input_price: RequiredNullable<Decimal>,
    pub output_price: RequiredNullable<Decimal>,
    pub cache_read_price: RequiredNullable<Decimal>,
    pub cache_write_price: RequiredNullable<Decimal>,
    pub cache_write_1h_price: RequiredNullable<Decimal>,
    #[serde(deserialize_with = "deserialize_price_tiers")]
    pub pricing_tiers: Vec<PriceTier>,
    pub server_tools: RequiredNullable<Vec<ServerToolKind>>,
    pub server_tool_price: RequiredNullable<Decimal>,
}

impl ModelConfigUpsertRequest {
    pub fn validate(mut self) -> Result<Self, String> {
        if self.provider_id.trim().is_empty() || self.model_id.trim().is_empty() {
            return Err("provider_id and model_id are required".into());
        }
        if let Some(protocol) = self.protocol_override.0.as_deref() {
            validate_protocol_id(protocol)?;
        }
        self.profile = self.profile.validate()?;

        if !self.overrides_pricing {
            let carried = self.input_price.0.is_some()
                || self.output_price.0.is_some()
                || self.cache_read_price.0.is_some()
                || self.cache_write_price.0.is_some()
                || self.cache_write_1h_price.0.is_some()
                || !self.pricing_tiers.is_empty();
            if carried {
                return Err("overrides_pricing is off, so the provider price fields must be null".into());
            }
        }
        if self.input_price.0.is_some() != self.output_price.0.is_some() {
            return Err("input_price and output_price must be configured together".into());
        }
        for (field, value) in [
            ("input_price", self.input_price.0.as_ref()),
            ("output_price", self.output_price.0.as_ref()),
            ("cache_read_price", self.cache_read_price.0.as_ref()),
            ("cache_write_price", self.cache_write_price.0.as_ref()),
            ("cache_write_1h_price", self.cache_write_1h_price.0.as_ref()),
            ("server_tool_price", self.server_tool_price.0.as_ref()),
        ] {
            if value.is_some_and(Decimal::is_negative) {
                return Err(format!("{field} must be non-negative"));
            }
        }

        if !self.pricing_tiers.is_empty() && self.input_price.0.is_none() {
            return Err("pricing_tiers requires configured input_price and output_price".into());
        }
        self.pricing_tiers = validate_tiers(self.pricing_tiers).map_err(|error| error.to_string())?;

        if let Some(tools) = self.server_tools.0.as_ref() {
            validate_model_server_tools(tools)?;
            if tools.is_empty() {
                self.server_tools.0 = None;
            }
        }
        Ok(self)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelConfigListRequest {
    pub provider_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelConfigReadRequest {
    pub provider_id: String,
    pub model_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelConfigDeleteRequest {
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LogicalModelCreateRequest {
    pub name: String,
    pub canonical_id: RequiredNullable<String>,
    pub capability_domain: CapabilityDomain,
    pub family: RequiredNullable<String>,
    pub icon: RequiredNullable<String>,
    pub routing_policy: RoutingPolicy,
    pub context_window: i32,
    pub compact_threshold: i32,
    pub max_output_tokens: RequiredNullable<i32>,
    pub input_price: RequiredNullable<Decimal>,
    pub output_price: RequiredNullable<Decimal>,
    pub cache_read_price: RequiredNullable<Decimal>,
    pub cache_write_price: RequiredNullable<Decimal>,
    pub cache_write_1h_price: RequiredNullable<Decimal>,
    pub cache_ttl: RequiredNullable<PromptCacheTtl>,
    #[serde(deserialize_with = "deserialize_price_tiers")]
    pub pricing_tiers: Vec<PriceTier>,
    pub derived_capabilities: RequiredNullable<ProviderCapabilityOverrides>,
    pub capability_source: RequiredNullable<CapabilitySource>,
    pub capability_overrides: RequiredNullable<ProviderCapabilityOverrides>,
}

impl LogicalModelCreateRequest {
    pub fn validate(mut self) -> Result<Self, String> {
        if self.name.trim().is_empty() {
            return Err("logical model name is required".into());
        }
        if self.capability_domain == CapabilityDomain::Chat {
            if self.context_window <= 0 {
                return Err("context_window must be positive".into());
            }
            if self.compact_threshold <= 0 || self.compact_threshold >= self.context_window {
                return Err("compact_threshold must be positive and smaller than context_window".into());
            }
        } else if self.context_window < 0 || self.compact_threshold < 0 {
            return Err("context_window and compact_threshold must be non-negative".into());
        }
        if self.max_output_tokens.0.is_some_and(|v| v <= 0) {
            return Err("max_output_tokens must be positive".into());
        }
        if self.input_price.0.is_some() != self.output_price.0.is_some() {
            return Err("input_price and output_price must be configured together".into());
        }
        for (field, value) in [
            ("input_price", self.input_price.0.as_ref()),
            ("output_price", self.output_price.0.as_ref()),
            ("cache_read_price", self.cache_read_price.0.as_ref()),
            ("cache_write_price", self.cache_write_price.0.as_ref()),
            ("cache_write_1h_price", self.cache_write_1h_price.0.as_ref()),
        ] {
            if value.is_some_and(Decimal::is_negative) {
                return Err(format!("{field} must be non-negative"));
            }
        }
        if !self.pricing_tiers.is_empty() && self.input_price.0.is_none() {
            return Err("pricing_tiers requires configured input_price and output_price".into());
        }
        self.pricing_tiers = validate_tiers(self.pricing_tiers).map_err(|error| error.to_string())?;
        if let Some(derived) = self.derived_capabilities.0.as_ref() {
            derived.storage_json()?;
        }
        if let Some(overrides) = self.capability_overrides.0.as_ref() {
            overrides.storage_json()?;
        }
        Ok(self)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LogicalModelUpdateRequest {
    pub id: String,
    pub name: Option<String>,
    #[serde(default, deserialize_with = "patch_nullable")]
    pub canonical_id: Option<RequiredNullable<String>>,
    pub capability_domain: Option<CapabilityDomain>,
    #[serde(default, deserialize_with = "patch_nullable")]
    pub family: Option<RequiredNullable<String>>,
    #[serde(default, deserialize_with = "patch_nullable")]
    pub icon: Option<RequiredNullable<String>>,
    pub routing_policy: Option<RoutingPolicy>,
    pub is_archived: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LogicalModelDeleteRequest {
    pub id: String,
    pub cascade_deployments: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelDeploymentAttachRequest {
    pub provider_id: String,
    pub model_id: String,
    pub display_name: RequiredNullable<String>,
    pub profile_id: RequiredNullable<String>,
    pub protocol_override: RequiredNullable<String>,
    pub priority: RequiredNullable<i32>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelDeploymentUpdateRequest {
    pub id: String,
    pub is_enabled: Option<bool>,
    pub priority: Option<i32>,
    #[serde(default, deserialize_with = "patch_nullable")]
    pub protocol_override: Option<RequiredNullable<String>>,
    #[serde(default, deserialize_with = "patch_nullable")]
    pub capability_overrides: Option<RequiredNullable<ProviderCapabilityOverrides>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelDeploymentProfileSwitchRequest {
    pub deployment_id: String,
    pub target_profile_id: RequiredNullable<String>,
    pub new_profile_name: RequiredNullable<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelDeploymentDeleteRequest {
    pub id: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn provider_capability_overrides_distinguishes_omitted_vs_null_and_rejects_null_booleans() {
        let parsed: ProviderCapabilityOverrides = serde_json::from_value(json!({
            "supports_tools": false,
            "default_effort": null
        }))
        .unwrap();
        let encoded = serde_json::to_value(&parsed).unwrap();
        assert_eq!(encoded, json!({ "supports_tools": false, "default_effort": null }));

        assert!(serde_json::from_value::<ProviderCapabilityOverrides>(json!({ "supports_tools": null })).is_err());
        assert!(serde_json::from_value::<ProviderCapabilityOverrides>(json!({ "unknown_flag": true })).is_err());
    }

    #[test]
    fn model_profile_upsert_enforces_strict_price_tiers_and_required_nullables() {
        let valid = json!({
            "id": null,
            "name": "Claude Sonnet",
            "capability_domain": "chat",
            "context_window": 200_000,
            "compact_threshold": 160_000,
            "max_output_tokens": 8192,
            "input_price": "3",
            "output_price": "15",
            "cache_read_price": "0.3",
            "cache_write_price": "3.75",
            "cache_write_1h_price": null,
            "cache_ttl": null,
            "pricing_tiers": [{
                "min_prompt_tokens": 128_000,
                "input_price": "6",
                "output_price": "30",
                "cache_read_price": null,
                "cache_write_price": null,
                "cache_write_1h_price": null
            }],
            "derived_capabilities": null,
            "capability_source": null,
            "capability_overrides": null
        });
        assert!(serde_json::from_value::<ModelProfileUpsertRequest>(valid.clone()).is_ok());

        let mut numeric_tier_price = valid.clone();
        numeric_tier_price["pricing_tiers"][0]["input_price"] = json!(6);
        assert!(serde_json::from_value::<ModelProfileUpsertRequest>(numeric_tier_price).is_err());

        let mut omitted_tier_nullable = valid.clone();
        omitted_tier_nullable["pricing_tiers"][0]
            .as_object_mut()
            .unwrap()
            .remove("cache_write_1h_price");
        assert!(serde_json::from_value::<ModelProfileUpsertRequest>(omitted_tier_nullable).is_err());

        let mut extra_tier_field = valid;
        extra_tier_field["pricing_tiers"][0]["extra"] = json!(1);
        assert!(serde_json::from_value::<ModelProfileUpsertRequest>(extra_tier_field).is_err());
    }

    #[test]
    fn logical_model_and_deployment_updates_support_patch_nullable() {
        let logical: LogicalModelUpdateRequest = serde_json::from_value(json!({
            "id": "profile-1",
            "icon": null,
            "is_archived": true
        }))
        .unwrap();
        assert_eq!(logical.icon, Some(RequiredNullable(None)));
        assert_eq!(logical.family, None);
        assert_eq!(logical.is_archived, Some(true));

        let dep: ModelDeploymentUpdateRequest = serde_json::from_value(json!({
            "id": "dep-1",
            "protocol_override": null,
            "priority": 50
        }))
        .unwrap();
        assert_eq!(dep.protocol_override, Some(RequiredNullable(None)));
        assert_eq!(dep.capability_overrides, None);
        assert_eq!(dep.priority, Some(50));
    }
}
