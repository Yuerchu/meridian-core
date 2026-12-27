use std::collections::BTreeMap;

use super::{
    ChatParams, DeferredToolMode, InterleavedReasoningField, PromptCacheTtl, ProviderCapabilities, ServerToolKind,
    ThinkingStyle,
};
use meridian_provider_sdk::media::MediaCategory;
use serde::{Deserialize, Serialize};

/// Every effort tier we know how to talk about, ascending. The frontend mirrors
/// this list; per-model subsets come from `models.dev` derivation (L2) or user
/// overrides (L3).
pub const EFFORT_LADDER: &[&str] = &["none", "minimal", "low", "medium", "high", "xhigh", "max"];

/// Forbidden HTTP headers that `fast_mode_headers` may never set or overwrite.
const FORBIDDEN_FAST_HEADERS: &[&str] = &[
    "authorization",
    "proxy-authorization",
    "x-api-key",
    "x-goog-api-key",
    "host",
    "content-type",
    "content-length",
    "transfer-encoding",
    "connection",
    "cookie",
];

/// A concrete per-conversation/per-turn reasoning choice. Inheritance is
/// represented by `None` at the request and persistence boundaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StoredThinkingLevel {
    Off,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl StoredThinkingLevel {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }

    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "off" => Ok(Self::Off),
            "minimal" => Ok(Self::Minimal),
            "low" => Ok(Self::Low),
            "medium" => Ok(Self::Medium),
            "high" => Ok(Self::High),
            "xhigh" => Ok(Self::Xhigh),
            "max" => Ok(Self::Max),
            _ => Err(format!("unknown thinking level {value:?}")),
        }
    }
}

// ---------------------------------------------------------------------------
// Layer 1: Protocol-level safe defaults (zero hardcoded model IDs)
// ---------------------------------------------------------------------------
//
// Every cloud chat protocol defaults conservatively so an unknown or future
// model never triggers an HTTP 400 from an unverified wire parameter:
// - `supports_thinking = false`, `thinking_style = ThinkingStyle::None`
//   (never emits `thinking: {"type":"disabled"}`, `budget_tokens`, or an
//   invalid `reasoning_effort` tier by guess).
// - `supports_temperature = false`, `supports_top_p = false`
//   (never injects sampling params onto reasoning models that reject them).
// - `supports_fast = false`, `fast_mode_headers = {}`
//   (never sends stale `anthropic-beta: fast-mode-2026-02-01` by guess).
// - `max_context_tokens = None`, `max_output_tokens = None`
//   (never guesses a token ceiling; filled by `models.dev` or the user).
//
// Per-model capabilities come from L2 (`model_profiles.derived_capabilities`,
// derived from `models.dev`) and L3 (`capability_overrides`, user-owned).

fn anthropic_default() -> ProviderCapabilities {
    ProviderCapabilities {
        supports_tools: true,
        supports_streaming_tools: true,
        supports_thinking: false,
        supports_thinking_off: false,
        readable_mime_types: meridian_provider_sdk::media::vision_and_pdf_mimes(),
        supports_temperature: false,
        supports_top_p: false,
        max_context_tokens: None,
        max_output_tokens: None,
        max_temperature: Some(1.0),
        thinking_style: ThinkingStyle::None,
        supported_cache_ttls: vec![PromptCacheTtl::FiveMinutes, PromptCacheTtl::OneHour],
        default_cache_ttl: Some(PromptCacheTtl::FiveMinutes),
        default_cache_ttl_secs: Some(300),
        deferred_tool_mode: DeferredToolMode::None,
        image_token_estimate: Some(1_600),
        file_token_estimate: Some(8_000),
        ..Default::default()
    }
}

fn openai_responses_default() -> ProviderCapabilities {
    ProviderCapabilities {
        supports_tools: true,
        supports_streaming_tools: true,
        supports_thinking: false,
        supports_thinking_off: true,
        readable_mime_types: meridian_provider_sdk::media::image_mimes(),
        supports_temperature: false,
        supports_top_p: false,
        max_context_tokens: None,
        max_output_tokens: None,
        max_temperature: Some(2.0),
        thinking_style: ThinkingStyle::None,
        default_cache_ttl_secs: Some(300),
        deferred_tool_mode: DeferredToolMode::None,
        image_token_estimate: Some(1_105),
        file_token_estimate: Some(8_000),
        ..Default::default()
    }
}

fn deepseek_default() -> ProviderCapabilities {
    ProviderCapabilities {
        supports_tools: true,
        supports_streaming_tools: true,
        supports_thinking: false,
        supports_thinking_off: false,
        supports_temperature: false,
        supports_top_p: false,
        max_context_tokens: None,
        max_output_tokens: None,
        max_temperature: Some(2.0),
        thinking_style: ThinkingStyle::None,
        default_cache_ttl_secs: Some(300),
        image_token_estimate: Some(1_600),
        file_token_estimate: Some(8_000),
        ..Default::default()
    }
}

fn xai_default() -> ProviderCapabilities {
    ProviderCapabilities {
        supports_tools: true,
        supports_streaming_tools: true,
        supports_thinking: false,
        supports_thinking_off: false,
        readable_mime_types: meridian_provider_sdk::media::image_mimes(),
        supports_temperature: false,
        supports_top_p: false,
        max_context_tokens: None,
        max_output_tokens: None,
        max_temperature: Some(2.0),
        thinking_style: ThinkingStyle::None,
        default_cache_ttl_secs: Some(300),
        image_token_estimate: Some(1_600),
        file_token_estimate: Some(8_000),
        ..Default::default()
    }
}

fn generic_default() -> ProviderCapabilities {
    ProviderCapabilities {
        supports_tools: true,
        supports_streaming_tools: true,
        supports_thinking: false,
        supports_thinking_off: true,
        supports_temperature: false,
        supports_top_p: false,
        max_context_tokens: None,
        max_output_tokens: None,
        max_temperature: Some(2.0),
        thinking_style: ThinkingStyle::None,
        image_token_estimate: Some(1_600),
        file_token_estimate: Some(8_000),
        ..Default::default()
    }
}

/// The gemma_tool format simulates function calling through prompt injection on
/// a plain chat/completions endpoint, so it has no reasoning surface at all.
fn gemma_default() -> ProviderCapabilities {
    ProviderCapabilities {
        supports_tools: true,
        supports_streaming_tools: true,
        supports_thinking: false,
        supports_thinking_off: true,
        supports_temperature: true,
        supports_top_p: true,
        max_temperature: Some(2.0),
        thinking_style: ThinkingStyle::None,
        ..Default::default()
    }
}

fn litert_lm_default() -> ProviderCapabilities {
    ProviderCapabilities {
        supports_tools: true,
        supports_streaming_tools: true,
        supports_thinking: true,
        supports_thinking_off: true,
        ..Default::default()
    }
}

fn google_default() -> ProviderCapabilities {
    ProviderCapabilities {
        supports_tools: true,
        supports_streaming_tools: true,
        supports_thinking: false,
        supports_thinking_off: false,
        readable_mime_types: meridian_provider_sdk::media::ReadableMime::ALL.to_vec(),
        supports_temperature: false,
        supports_top_p: false,
        max_context_tokens: None,
        max_output_tokens: None,
        max_temperature: Some(2.0),
        thinking_style: ThinkingStyle::None,
        image_token_estimate: Some(258),
        file_token_estimate: Some(4_096),
        ..Default::default()
    }
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

pub fn resolve(provider_type: &str, api_format: Option<&str>, model: &str) -> ProviderCapabilities {
    resolve_on(provider_type, api_format, None, model)
}

/// Resolve Layer 1 (protocol-level safe default) for a `(provider_type,
/// api_format, transport_profile)` wire contract.
///
/// Does not inspect any compiled-in per-model catalog. Callers that hold a
/// `model_profiles` / `model_configs` row layer L2 (`derived_capabilities`),
/// L3 (`capability_overrides`), and then call [`narrow_to_wire_protocol`].
pub fn resolve_on(
    provider_type: &str,
    api_format: Option<&str>,
    transport_profile: Option<&str>,
    model: &str,
) -> ProviderCapabilities {
    super::registry::ProviderType::parse(provider_type)
        .unwrap_or_else(|error| panic!("capability resolver received an invalid provider contract: {error}"));
    if let Some(api_format) = api_format {
        super::registry::ApiFormat::parse(api_format)
            .unwrap_or_else(|error| panic!("capability resolver received an invalid API contract: {error}"));
    }
    if let Some(transport_profile) = transport_profile {
        super::registry::TransportProfile::parse(transport_profile)
            .unwrap_or_else(|error| panic!("capability resolver received an invalid transport contract: {error}"));
    }
    let mut caps = resolve_inner(provider_type, api_format);
    narrow_to_wire_protocol(provider_type, api_format, transport_profile, false, model, &mut caps);
    caps
}

/// Narrow capabilities to what a Codex request-shape row (`codex_request_shape`)
/// will actually transmit over an API key.
///
/// `supports_fast` stays, because `service_tier` is the one field Codex itself
/// sends (`model_info.service_tier_for_request`) and an API-key account can buy
/// the priority tier.
pub fn narrow_to_codex_shape(caps: &mut ProviderCapabilities) {
    caps.supports_temperature = false;
    caps.supports_top_p = false;
    caps.supported_cache_ttls.clear();
    caps.default_cache_ttl = None;
}

/// Narrow a Google model's capabilities to what the selected wire adapter can
/// actually put on the wire.
pub fn narrow_to_google_wire(api_format: Option<&str>, model: &str, caps: &mut ProviderCapabilities) {
    match api_format {
        Some("gemini_generate_content") => {
            if caps.thinking_style == ThinkingStyle::Budget {
                caps.supported_efforts.clear();
                caps.default_effort = None;
            }
            caps.server_tools
                .retain(|tool| matches!(tool, ServerToolKind::GoogleSearch | ServerToolKind::UrlContext));
            caps.deferred_tool_mode = DeferredToolMode::None;
        }
        Some("gemini_interactions") => {
            if caps.thinking_style == ThinkingStyle::Budget {
                caps.thinking_style = ThinkingStyle::EffortOnly;
                caps.supports_thinking_off = false;
            }
            if !super::google_generate_content::model_requires_tool_thought_signature(model) {
                // Gemini 2.5 does not accept `thinking_level` on Interactions.
                caps.supported_efforts.clear();
                caps.default_effort = None;
            }
            caps.server_tools
                .retain(|tool| matches!(tool, ServerToolKind::GoogleSearch | ServerToolKind::UrlContext));
            if caps.deferred_tool_mode != DeferredToolMode::GeminiServerSearch {
                caps.deferred_tool_mode = DeferredToolMode::None;
            }
        }
        Some("chat_completions") => {
            if caps.thinking_style == ThinkingStyle::Budget {
                caps.thinking_style = ThinkingStyle::EffortOnly;
                caps.supports_thinking_off = false;
            }
            caps.server_tools.clear();
            caps.deferred_tool_mode = DeferredToolMode::None;
        }
        _ => {
            if caps.thinking_style == ThinkingStyle::Budget {
                caps.thinking_style = ThinkingStyle::EffortOnly;
                caps.supports_thinking_off = false;
            }
            caps.deferred_tool_mode = DeferredToolMode::None;
        }
    }
    caps.fast_mode_headers.clear();
}

/// Unified post-merge wire protocol ceiling narrowing.
///
/// Called after L1 protocol defaults, L2 `models.dev` derived capabilities, and
/// L3 user overrides have been applied. Guarantees that sharing one
/// `model_profile` across different protocols (e.g. Anthropic Messages vs
/// OpenAI Chat relay, or DeepSeek Chat vs DeepSeek Responses) never hands an
/// adapter a thinking style, MIME category, server tool, deferred tool mode, or
/// vendor header that the wire dialect cannot transmit.
pub fn narrow_to_wire_protocol(
    provider_type: &str,
    api_format: Option<&str>,
    transport_profile: Option<&str>,
    codex_request_shape: bool,
    model: &str,
    caps: &mut ProviderCapabilities,
) {
    // Transport-level Codex subscription restrictions.
    if transport_profile == Some("chatgpt_codex") {
        caps.supports_temperature = false;
        caps.supports_top_p = false;
        caps.supports_fast = false;
        caps.fast_mode_headers.clear();
        caps.supported_cache_ttls.clear();
        caps.default_cache_ttl = None;
    }
    if codex_request_shape {
        narrow_to_codex_shape(caps);
    }

    // Gemma prompt-injected tool dialect has no native reasoning or server tools.
    if api_format == Some("gemma_tool") {
        caps.supports_thinking = false;
        caps.supports_thinking_off = true;
        caps.thinking_style = ThinkingStyle::None;
        caps.supported_efforts.clear();
        caps.default_effort = None;
        caps.server_tools.clear();
        caps.supports_remote_compaction = false;
        caps.deferred_tool_mode = DeferredToolMode::None;
        caps.fast_mode_headers.clear();
        caps.interleaved_reasoning_field = None;
        return;
    }

    // Protocol-specific thinking_style, MIME, server tool & header narrowing.
    match (provider_type, api_format) {
        // Legacy Anthropic provider rows carry `api_format = "chat_completions"`
        // even though `provider_type = "anthropic"` always routes to Messages API.
        ("anthropic", None | Some("messages") | Some("chat_completions")) => {
            if caps.supports_thinking {
                caps.thinking_style = match caps.thinking_style {
                    ThinkingStyle::EffortOnly => {
                        if caps.supports_thinking_off {
                            ThinkingStyle::Adaptive
                        } else {
                            ThinkingStyle::AlwaysOn
                        }
                    }
                    ThinkingStyle::ToggleOff => ThinkingStyle::Adaptive,
                    other => other,
                };
            }
            caps.readable_mime_types
                .retain(|mime| matches!(mime.category(), MediaCategory::Image | MediaCategory::Document));
            caps.server_tools
                .retain(|tool| matches!(tool, ServerToolKind::WebSearch));
            caps.supports_remote_compaction = false;
            caps.interleaved_reasoning_field = None;
        }
        ("google", _) => {
            if caps.supports_thinking
                && matches!(
                    caps.thinking_style,
                    ThinkingStyle::Adaptive | ThinkingStyle::AlwaysOn | ThinkingStyle::ToggleOff
                )
            {
                caps.thinking_style = ThinkingStyle::EffortOnly;
            }
            narrow_to_google_wire(api_format, model, caps);
            caps.supports_remote_compaction = false;
            caps.interleaved_reasoning_field = None;
        }
        ("deepseek", Some("responses")) => {
            if caps.supports_thinking {
                // `ToggleOff` exists only in the chat adapter (`thinking: {"type":"disabled"}`).
                caps.supports_thinking_off = false;
                caps.thinking_style = ThinkingStyle::EffortOnly;
            }
            caps.readable_mime_types
                .retain(|mime| matches!(mime.category(), MediaCategory::Image | MediaCategory::Document));
            caps.fast_mode_headers.clear();
            caps.interleaved_reasoning_field = None;
        }
        ("deepseek", None | Some("chat_completions")) => {
            if caps.supports_thinking {
                caps.thinking_style = match caps.thinking_style {
                    ThinkingStyle::Adaptive => {
                        if caps.supports_thinking_off {
                            ThinkingStyle::ToggleOff
                        } else {
                            ThinkingStyle::EffortOnly
                        }
                    }
                    ThinkingStyle::AlwaysOn | ThinkingStyle::Budget => ThinkingStyle::EffortOnly,
                    other => other,
                };
            }
            caps.readable_mime_types
                .retain(|mime| mime.category() == MediaCategory::Image);
            caps.server_tools.clear();
            caps.supports_remote_compaction = false;
            caps.fast_mode_headers.clear();
        }
        ("deepseek", Some("messages")) => {
            if caps.supports_thinking {
                caps.thinking_style = match caps.thinking_style {
                    ThinkingStyle::EffortOnly | ThinkingStyle::ToggleOff => {
                        if caps.supports_thinking_off {
                            ThinkingStyle::Adaptive
                        } else {
                            ThinkingStyle::AlwaysOn
                        }
                    }
                    other => other,
                };
            }
            caps.readable_mime_types
                .retain(|mime| matches!(mime.category(), MediaCategory::Image | MediaCategory::Document));
            caps.supports_remote_compaction = false;
            caps.interleaved_reasoning_field = None;
        }
        (_, Some("responses")) => {
            if caps.supports_thinking
                && matches!(
                    caps.thinking_style,
                    ThinkingStyle::Adaptive
                        | ThinkingStyle::AlwaysOn
                        | ThinkingStyle::Budget
                        | ThinkingStyle::ToggleOff
                )
            {
                caps.thinking_style = ThinkingStyle::EffortOnly;
            }
            caps.readable_mime_types
                .retain(|mime| matches!(mime.category(), MediaCategory::Image | MediaCategory::Document));
            caps.fast_mode_headers.clear();
            caps.interleaved_reasoning_field = None;
        }
        ("litert_lm", _) | (_, Some("litert_lm")) => {
            caps.fast_mode_headers.clear();
            caps.interleaved_reasoning_field = None;
        }
        // Generic `openai_chat` (including xAI chat_completions, OpenRouter, custom relays).
        _ => {
            if caps.supports_thinking
                && matches!(
                    caps.thinking_style,
                    ThinkingStyle::Adaptive
                        | ThinkingStyle::AlwaysOn
                        | ThinkingStyle::Budget
                        | ThinkingStyle::ToggleOff
                )
            {
                caps.thinking_style = ThinkingStyle::EffortOnly;
            }
            caps.readable_mime_types
                .retain(|mime| mime.category() == MediaCategory::Image);
            caps.server_tools.clear();
            caps.supports_remote_compaction = false;
            caps.fast_mode_headers.clear();
        }
    }

    // Protocol gate for native deferred tool loading.
    if provider_type != "google" {
        caps.deferred_tool_mode = match (provider_type, api_format, caps.deferred_tool_mode, caps.responses_lite) {
            (
                "anthropic",
                None | Some("messages") | Some("chat_completions"),
                DeferredToolMode::AnthropicDeferred,
                _,
            ) => DeferredToolMode::AnthropicDeferred,
            (
                "deepseek",
                Some("messages"),
                DeferredToolMode::ResponsesClientSearch | DeferredToolMode::AnthropicDeferred,
                _,
            ) => DeferredToolMode::AnthropicDeferred,
            (_, Some("responses"), DeferredToolMode::ResponsesClientSearch, false) => {
                DeferredToolMode::ResponsesClientSearch
            }
            _ => DeferredToolMode::None,
        };
    }

    // Third-party OpenAI-compatible relays may reject OpenAI's
    // `prompt_cache_retention` parameter; keep it scoped to official OpenAI.
    if !matches!(provider_type, "openai" | "anthropic") {
        caps.supported_cache_ttls
            .retain(|ttl| !matches!(ttl, PromptCacheTtl::InMemory | PromptCacheTtl::TwentyFourHours));
        if let Some(default) = caps.default_cache_ttl
            && !caps.supported_cache_ttls.contains(&default)
        {
            caps.default_cache_ttl = None;
        }
    }
}

fn resolve_inner(provider_type: &str, api_format: Option<&str>) -> ProviderCapabilities {
    let mut caps = match provider_type {
        "anthropic" => anthropic_default(),
        "deepseek" => deepseek_default(),
        "xai" => xai_default(),
        "google" => google_default(),
        "litert_lm" => litert_lm_default(),
        _ => match api_format {
            Some("responses") => openai_responses_default(),
            Some("gemma_tool") => gemma_default(),
            Some("litert_lm") => litert_lm_default(),
            _ => generic_default(),
        },
    };
    caps.server_tools = server_tools_for(provider_type, api_format);
    caps.supports_remote_compaction = remote_compaction_for(provider_type, api_format);
    caps
}

/// Which provider-side tools this dialect offers at all.
fn server_tools_for(provider_type: &str, api_format: Option<&str>) -> Vec<ServerToolKind> {
    let tools: &[ServerToolKind] = match (provider_type, api_format) {
        ("anthropic", None | Some("messages") | Some("chat_completions")) => &[ServerToolKind::WebSearch],
        ("xai", Some("responses")) => &[
            ServerToolKind::WebSearch,
            ServerToolKind::XSearch,
            ServerToolKind::CodeExecution,
        ],
        ("deepseek", Some("responses")) => &[ServerToolKind::WebSearch],
        ("google", Some("gemini_generate_content" | "gemini_interactions")) => {
            &[ServerToolKind::GoogleSearch, ServerToolKind::UrlContext]
        }
        _ => &[],
    };
    tools.to_vec()
}

fn remote_compaction_for(provider_type: &str, api_format: Option<&str>) -> bool {
    matches!(
        (provider_type, api_format),
        ("openai" | "xai" | "deepseek", Some("responses"))
    )
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum OverrideField<T> {
    #[default]
    Unset,
    Set(T),
}

impl<T> OverrideField<T> {
    pub fn is_unset(&self) -> bool {
        matches!(self, Self::Unset)
    }

    pub fn as_option(&self) -> Option<&T> {
        match self {
            Self::Unset => None,
            Self::Set(value) => Some(value),
        }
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
            Self::Unset => serializer.serialize_none(),
            Self::Set(value) => value.serialize(serializer),
        }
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CapabilityEffort {
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl CapabilityEffort {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "minimal" => Some(Self::Minimal),
            "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            "xhigh" => Some(Self::Xhigh),
            "max" => Some(Self::Max),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CapabilityVerbosity {
    Low,
    Medium,
    High,
}

impl CapabilityVerbosity {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }
}

/// Validates a single header name/value pair for `fast_mode_headers`.
pub fn is_safe_fast_mode_header(name: &str, value: &str) -> bool {
    let trimmed_name = name.trim();
    let trimmed_value = value.trim();
    if trimmed_name.is_empty() || trimmed_value.is_empty() {
        return false;
    }
    if FORBIDDEN_FAST_HEADERS
        .iter()
        .any(|forbidden| trimmed_name.eq_ignore_ascii_case(forbidden))
    {
        return false;
    }
    http::header::HeaderName::from_bytes(trimmed_name.as_bytes()).is_ok()
        && http::header::HeaderValue::from_str(trimmed_value).is_ok()
}

/// Closed first-party capability patch used for both L2 (`derived_capabilities`
/// from `models.dev`) and L3 (`capability_overrides`, user-authored).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProviderCapabilityOverrides {
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    pub supports_tools: OverrideField<bool>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    pub supports_streaming_tools: OverrideField<bool>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    pub supports_thinking: OverrideField<bool>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    pub supports_thinking_off: OverrideField<bool>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    pub readable_mime_types: OverrideField<Vec<meridian_provider_sdk::media::ReadableMime>>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    pub supports_temperature: OverrideField<bool>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    pub supports_top_p: OverrideField<bool>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    pub supports_fast: OverrideField<bool>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    pub fast_mode_headers: OverrideField<BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    pub interleaved_reasoning_field: OverrideField<Option<InterleavedReasoningField>>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    pub supports_verbosity: OverrideField<bool>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    pub thinking_style: OverrideField<ThinkingStyle>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    pub supported_efforts: OverrideField<Vec<CapabilityEffort>>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    pub server_tools: OverrideField<Vec<ServerToolKind>>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    pub supports_remote_compaction: OverrideField<bool>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    pub responses_lite: OverrideField<bool>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    pub default_effort: OverrideField<Option<CapabilityEffort>>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    pub default_verbosity: OverrideField<Option<CapabilityVerbosity>>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    pub max_context_tokens: OverrideField<Option<u32>>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    pub max_output_tokens: OverrideField<Option<u32>>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    pub max_temperature: OverrideField<Option<f32>>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    pub supported_cache_ttls: OverrideField<Vec<PromptCacheTtl>>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    pub default_cache_ttl: OverrideField<Option<PromptCacheTtl>>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    pub default_cache_ttl_secs: OverrideField<Option<u32>>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    pub deferred_tool_mode: OverrideField<DeferredToolMode>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    pub image_token_estimate: OverrideField<Option<u32>>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    pub file_token_estimate: OverrideField<Option<u32>>,
}

impl ProviderCapabilityOverrides {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let parsed: Self =
            serde_json::from_str(raw).map_err(|error| format!("invalid capability_overrides: {error}"))?;
        parsed.validate()?;
        Ok(parsed)
    }

    pub fn to_storage_json(&self) -> Result<String, String> {
        self.validate()?;
        serde_json::to_string(self).map_err(|error| format!("cannot encode capability_overrides: {error}"))
    }

    pub fn is_empty(&self) -> bool {
        self.supports_tools.is_unset()
            && self.supports_streaming_tools.is_unset()
            && self.supports_thinking.is_unset()
            && self.supports_thinking_off.is_unset()
            && self.readable_mime_types.is_unset()
            && self.supports_temperature.is_unset()
            && self.supports_top_p.is_unset()
            && self.supports_fast.is_unset()
            && self.fast_mode_headers.is_unset()
            && self.interleaved_reasoning_field.is_unset()
            && self.supports_verbosity.is_unset()
            && self.thinking_style.is_unset()
            && self.supported_efforts.is_unset()
            && self.server_tools.is_unset()
            && self.supports_remote_compaction.is_unset()
            && self.responses_lite.is_unset()
            && self.default_effort.is_unset()
            && self.default_verbosity.is_unset()
            && self.max_context_tokens.is_unset()
            && self.max_output_tokens.is_unset()
            && self.max_temperature.is_unset()
            && self.supported_cache_ttls.is_unset()
            && self.default_cache_ttl.is_unset()
            && self.default_cache_ttl_secs.is_unset()
            && self.deferred_tool_mode.is_unset()
            && self.image_token_estimate.is_unset()
            && self.file_token_estimate.is_unset()
    }

    pub fn validate(&self) -> Result<(), String> {
        if let OverrideField::Set(efforts) = &self.supported_efforts {
            let unique: std::collections::BTreeSet<CapabilityEffort> = efforts.iter().copied().collect();
            if unique.len() != efforts.len() {
                return Err("capability_overrides.supported_efforts cannot contain duplicates".into());
            }
            if let OverrideField::Set(Some(default)) = self.default_effort
                && !efforts.contains(&default)
            {
                return Err(format!(
                    "capability_overrides.default_effort '{}' is not present in supported_efforts",
                    default.as_str()
                ));
            }
        }
        if let OverrideField::Set(tools) = &self.server_tools {
            let unique: std::collections::BTreeSet<ServerToolKind> = tools.iter().copied().collect();
            if unique.len() != tools.len() {
                return Err("capability_overrides.server_tools cannot contain duplicates".into());
            }
        }
        if let OverrideField::Set(mimes) = &self.readable_mime_types {
            let unique: std::collections::BTreeSet<meridian_provider_sdk::media::ReadableMime> =
                mimes.iter().copied().collect();
            if unique.len() != mimes.len() {
                return Err("capability_overrides.readable_mime_types cannot contain duplicates".into());
            }
        }
        if let OverrideField::Set(headers) = &self.fast_mode_headers {
            for (name, value) in headers {
                if !is_safe_fast_mode_header(name, value) {
                    return Err(format!(
                        "capability_overrides.fast_mode_headers contains an invalid or forbidden header `{name}`"
                    ));
                }
            }
        }
        for (field, value) in [
            ("max_context_tokens", &self.max_context_tokens),
            ("max_output_tokens", &self.max_output_tokens),
        ] {
            if matches!(value, OverrideField::Set(Some(0))) {
                return Err(format!("capability_overrides.{field} must be positive or null"));
            }
        }
        if let OverrideField::Set(Some(value)) = self.max_temperature
            && value < 0.0
        {
            return Err("capability_overrides.max_temperature must be non-negative or null".into());
        }
        if let OverrideField::Set(ttls) = &self.supported_cache_ttls {
            let unique: std::collections::BTreeSet<PromptCacheTtl> = ttls.iter().copied().collect();
            if unique.len() != ttls.len() {
                return Err("capability_overrides.supported_cache_ttls cannot contain duplicates".into());
            }
            if let OverrideField::Set(Some(default)) = self.default_cache_ttl
                && !ttls.contains(&default)
            {
                return Err(format!(
                    "capability_overrides.default_cache_ttl '{default}' is not present in supported_cache_ttls"
                ));
            }
        }
        for (field, value) in [
            ("default_cache_ttl_secs", &self.default_cache_ttl_secs),
            ("image_token_estimate", &self.image_token_estimate),
            ("file_token_estimate", &self.file_token_estimate),
        ] {
            if matches!(value, OverrideField::Set(Some(0))) {
                return Err(format!("capability_overrides.{field} must be positive or null"));
            }
        }
        Ok(())
    }
}

pub fn validate_overrides(overrides: Option<&str>) -> Result<(), String> {
    overrides
        .map(ProviderCapabilityOverrides::parse)
        .transpose()
        .map(|_| ())
}

/// Parse and atomically apply a capability patch (L2 derived or L3 manual).
/// Invalid content leaves the capability set untouched.
pub fn apply_overrides(caps: &mut ProviderCapabilities, overrides: Option<&str>) -> Result<(), String> {
    let Some(raw) = overrides else { return Ok(()) };
    let patch = ProviderCapabilityOverrides::parse(raw)?;
    let mut updated = caps.clone();

    macro_rules! apply_value {
        ($field:ident) => {
            if let OverrideField::Set(value) = patch.$field {
                updated.$field = value;
            }
        };
    }
    apply_value!(supports_tools);
    apply_value!(supports_streaming_tools);
    apply_value!(supports_thinking);
    apply_value!(supports_thinking_off);
    apply_value!(readable_mime_types);
    apply_value!(supports_temperature);
    apply_value!(supports_top_p);
    apply_value!(supports_fast);
    apply_value!(fast_mode_headers);
    apply_value!(interleaved_reasoning_field);
    apply_value!(supports_verbosity);
    apply_value!(thinking_style);
    apply_value!(server_tools);
    apply_value!(supports_remote_compaction);
    apply_value!(responses_lite);
    apply_value!(max_context_tokens);
    apply_value!(max_output_tokens);
    apply_value!(max_temperature);
    apply_value!(supported_cache_ttls);
    apply_value!(default_cache_ttl);
    apply_value!(default_cache_ttl_secs);
    apply_value!(deferred_tool_mode);
    apply_value!(image_token_estimate);
    apply_value!(file_token_estimate);

    if let OverrideField::Set(mut efforts) = patch.supported_efforts {
        efforts.sort_unstable();
        updated.supported_efforts = efforts.into_iter().map(|effort| effort.as_str().to_string()).collect();
    }
    if let OverrideField::Set(effort) = patch.default_effort {
        updated.default_effort = effort.map(|value| value.as_str().to_string());
    }
    if let OverrideField::Set(verbosity) = patch.default_verbosity {
        updated.default_verbosity = verbosity.map(|value| value.as_str().to_string());
    }
    if let Some(default) = updated.default_effort.as_deref()
        && !updated.supported_efforts.iter().any(|effort| effort == default)
    {
        return Err(format!(
            "capability_overrides.default_effort '{default}' is not present in supported_efforts"
        ));
    }
    if let Some(default) = updated.default_cache_ttl
        && !updated.supported_cache_ttls.contains(&default)
    {
        return Err(format!(
            "capability_overrides.default_cache_ttl '{default}' is not present in supported_cache_ttls"
        ));
    }
    *caps = updated;
    Ok(())
}

/// Rewrite a stored `capability_overrides` JSON that still has `supports_images`
/// / `supports_pdf` into `readable_mime_types`. `None` means the object did not
/// carry the old keys.
pub fn rewrite_legacy_media_overrides(raw: &str) -> Result<Option<String>, String> {
    let mut value: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(raw).map_err(|error| format!("invalid capability_overrides: {error}"))?;
    let images = value.remove("supports_images");
    let pdf = value.remove("supports_pdf");
    if images.is_none() && pdf.is_none() {
        return Ok(None);
    }
    if !value.contains_key("readable_mime_types") {
        let mut mimes = Vec::new();
        if images.as_ref() != Some(&serde_json::Value::Bool(false)) {
            mimes.extend(
                meridian_provider_sdk::media::ReadableMime::IMAGES
                    .iter()
                    .map(|mime| serde_json::json!(mime.as_str())),
            );
        }
        if pdf.as_ref() == Some(&serde_json::Value::Bool(true)) {
            mimes.push(serde_json::json!("application/pdf"));
        }
        value.insert("readable_mime_types".into(), serde_json::Value::Array(mimes));
    }
    serde_json::to_string(&value)
        .map(Some)
        .map_err(|error| format!("cannot encode capability_overrides: {error}"))
}

/// Resolve the effective thinking triple from an assistant's stored defaults
/// plus an optional per-request tier.
pub fn resolve_thinking(
    assistant_enabled: bool,
    assistant_budget: Option<i32>,
    requested_level: Option<&str>,
) -> Result<(bool, Option<i32>, Option<String>), String> {
    Ok(match requested_level {
        None => (assistant_enabled, assistant_budget, None),
        Some(level) => match StoredThinkingLevel::parse(level)? {
            StoredThinkingLevel::Off => (false, None, None),
            effort => (true, assistant_budget, Some(effort.as_str().to_string())),
        },
    })
}

pub fn filter_params(params: &mut ChatParams, caps: &ProviderCapabilities) -> Result<(), String> {
    if let Some(effort) = params.thinking_effort.as_deref() {
        if !EFFORT_LADDER[1..].contains(&effort) {
            return Err(format!("unknown thinking effort '{effort}'"));
        }
        if !caps.supports_thinking || !caps.supported_efforts.iter().any(|item| item == effort) {
            return Err(format!(
                "thinking effort '{effort}' is not supported by model '{}'",
                params.model
            ));
        }
    }
    params.thinking_style = if caps.supports_thinking {
        caps.thinking_style
    } else {
        ThinkingStyle::None
    };
    params.supports_thinking_off = caps.supports_thinking && caps.supports_thinking_off;
    if !caps.supports_temperature {
        params.temperature = None;
    }
    if !caps.supports_top_p {
        params.top_p = None;
    }
    if !caps.supports_thinking {
        if params.thinking_enabled {
            tracing::info!(
                model = %params.model,
                "thinking was requested but this model has no reasoning support; dropped"
            );
        }
        params.thinking_enabled = false;
        params.thinking_budget = None;
        params.thinking_effort = None;
    } else if !caps.supports_thinking_off && !params.thinking_enabled {
        // Always-thinking models interpret omission as the model default; there
        // is no wire value that disables reasoning.
        params.thinking_enabled = true;
        params.thinking_budget = None;
        params.thinking_effort = None;
    } else if !params.thinking_enabled {
        // When thinking is explicitly disabled on a model that allows turning
        // it off, clear any residual effort/budget knobs so adapters never
        // emit `thinking: disabled` alongside `output_config.effort` (400).
        params.thinking_budget = None;
        params.thinking_effort = None;
    }
    if caps.supports_thinking && params.thinking_enabled && params.thinking_effort.is_none() {
        params.thinking_effort = caps.default_effort.clone();
    }
    // budget_tokens is rejected outright by adaptive/always-on models, and is
    // meaningless where effort is the only knob.
    if matches!(
        caps.thinking_style,
        ThinkingStyle::Adaptive | ThinkingStyle::AlwaysOn | ThinkingStyle::EffortOnly
    ) {
        params.thinking_budget = None;
    }
    if !caps.supports_fast {
        if params.fast {
            tracing::info!(
                model = %params.model,
                "fast mode is not available on this model; dropped"
            );
        }
        params.fast = false;
        params.fast_mode_headers.clear();
    } else if params.fast {
        params.fast_mode_headers = caps.fast_mode_headers.clone();
    } else {
        params.fast_mode_headers.clear();
    }
    params.interleaved_reasoning_field = caps.interleaved_reasoning_field;
    if caps.supports_verbosity {
        if params.verbosity.is_none() {
            params.verbosity = caps.default_verbosity.clone();
        }
    } else {
        params.verbosity = None;
    }
    if let (Some(max_temp), Some(temp)) = (caps.max_temperature, params.temperature)
        && temp > max_temp as f64
    {
        params.temperature = Some(max_temp as f64);
    }
    params.supports_remote_compaction = caps.supports_remote_compaction;
    params.responses_lite = caps.responses_lite;
    params.deferred_tool_mode = caps.deferred_tool_mode;
    if let Some(ttl) = params.cache_ttl
        && !caps.supported_cache_ttls.contains(&ttl)
    {
        tracing::debug!(
            model = %params.model,
            requested = %ttl,
            "requested prompt cache TTL is not supported by this model/protocol; falling back to model default"
        );
        params.cache_ttl = caps.default_cache_ttl;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use meridian_provider_sdk::media::ReadableMime;

    fn has_pdf(caps: &ProviderCapabilities) -> bool {
        caps.readable_mime_types.contains(&ReadableMime::ApplicationPdf)
    }

    #[test]
    fn family_routing_catalog_parses_and_matches_schema() {
        let schema: serde_json::Value = serde_json::from_str(include_str!("model_catalog.schema.json")).unwrap();
        assert_eq!(schema["properties"]["version"]["const"], 1);
        assert_eq!(
            schema["required"],
            serde_json::json!(["version", "family", "origin_vendor", "canonical_protocols", "models"])
        );
        assert_eq!(schema["additionalProperties"], false);
        assert_eq!(schema["$defs"]["modelEntry"]["additionalProperties"], false);
        assert_eq!(schema["$defs"]["modelEntry"]["required"], serde_json::json!(["prefix"]));

        let families = crate::models::all_families();
        assert!(!families.is_empty());
        for family in families {
            assert_eq!(family.version, 1);
            assert!(!family.canonical_protocols.is_empty());
            assert!(!family.models.is_empty());
        }
    }

    #[test]
    fn l1_protocol_defaults_are_strictly_400_safe_for_unknown_models() {
        for (provider, api_format, model) in [
            ("anthropic", None, "claude-opus-6-0"),
            ("openai", Some("responses"), "gpt-7-future"),
            ("openai", Some("chat_completions"), "gpt-7-future"),
            ("google", Some("gemini_generate_content"), "gemini-4-pro"),
            ("deepseek", Some("chat_completions"), "deepseek-v5"),
            ("xai", Some("responses"), "grok-5"),
        ] {
            let caps = resolve(provider, api_format, model);
            assert!(
                !caps.supports_thinking,
                "{provider}/{api_format:?} must not assume thinking"
            );
            assert_eq!(caps.thinking_style, ThinkingStyle::None);
            assert!(caps.supported_efforts.is_empty());
            assert!(
                !caps.supports_temperature,
                "{provider}/{api_format:?} must not emit temperature"
            );
            assert!(!caps.supports_top_p);
            assert!(!caps.supports_fast);
            assert!(caps.fast_mode_headers.is_empty());
            assert_eq!(caps.max_context_tokens, None);
            assert_eq!(caps.max_output_tokens, None);
            assert_eq!(caps.deferred_tool_mode, DeferredToolMode::None);
        }
    }

    #[test]
    fn unknown_anthropic_model_drops_sampling_thinking_and_fast_headers() {
        let caps = resolve("anthropic", None, "claude-opus-5-5");
        assert!(caps.reads_any_image());
        assert!(has_pdf(&caps));
        assert_eq!(caps.server_tools, vec![ServerToolKind::WebSearch]);
        assert_eq!(
            caps.supported_cache_ttls,
            vec![PromptCacheTtl::FiveMinutes, PromptCacheTtl::OneHour]
        );

        let mut params = ChatParams {
            model: "claude-opus-5-5".into(),
            temperature: Some(0.7),
            top_p: Some(0.9),
            thinking_enabled: true,
            thinking_budget: Some(10_000),
            fast: true,
            ..Default::default()
        };
        filter_params(&mut params, &caps).unwrap();
        assert!(params.temperature.is_none());
        assert!(params.top_p.is_none());
        assert!(!params.thinking_enabled);
        assert_eq!(params.thinking_style, ThinkingStyle::None);
        assert!(!params.supports_thinking_off);
        assert!(!params.fast);
        assert!(params.fast_mode_headers.is_empty());
    }

    #[test]
    fn codex_transport_drops_sampling_fast_and_cache_ttls_after_overrides() {
        let mut caps = resolve("openai", Some("responses"), "gpt-5.6");
        apply_overrides(
            &mut caps,
            Some(
                r#"{
                    "supports_thinking": true,
                    "thinking_style": "effort_only",
                    "supported_efforts": ["low", "medium", "high", "xhigh", "max"],
                    "supports_temperature": true,
                    "supports_top_p": true,
                    "supports_fast": true,
                    "supported_cache_ttls": ["24h"],
                    "default_cache_ttl": "24h"
                }"#,
            ),
        )
        .unwrap();

        let mut api = caps.clone();
        narrow_to_wire_protocol(
            "openai",
            Some("responses"),
            Some("standard"),
            false,
            "gpt-5.6",
            &mut api,
        );
        assert!(api.supports_temperature && api.supports_top_p && api.supports_fast);
        assert_eq!(api.default_cache_ttl, Some(PromptCacheTtl::TwentyFourHours));

        let mut codex = caps.clone();
        narrow_to_wire_protocol(
            "openai",
            Some("responses"),
            Some("chatgpt_codex"),
            false,
            "gpt-5.6",
            &mut codex,
        );
        assert!(!codex.supports_temperature && !codex.supports_top_p && !codex.supports_fast);
        assert!(codex.supported_cache_ttls.is_empty());
        assert_eq!(codex.supported_efforts, api.supported_efforts);
    }

    #[test]
    fn cross_protocol_narrowing_adapts_thinking_style_and_wire_ceilings() {
        let mut base = resolve("anthropic", None, "claude-opus-5-5");
        apply_overrides(
            &mut base,
            Some(
                r#"{
                    "supports_thinking": true,
                    "thinking_style": "always_on",
                    "supports_thinking_off": false,
                    "supported_efforts": ["low", "medium", "high", "xhigh", "max"],
                    "supports_fast": true,
                    "fast_mode_headers": {"anthropic-beta": "fast-mode-2026-02-01"},
                    "readable_mime_types": ["image/png", "application/pdf"]
                }"#,
            ),
        )
        .unwrap();

        // Over official Anthropic Messages: keeps AlwaysOn, PDF, and fast beta header.
        let mut anthropic_caps = base.clone();
        narrow_to_wire_protocol(
            "anthropic",
            Some("messages"),
            None,
            false,
            "claude-opus-5-5",
            &mut anthropic_caps,
        );
        assert_eq!(anthropic_caps.thinking_style, ThinkingStyle::AlwaysOn);
        assert!(has_pdf(&anthropic_caps));
        assert_eq!(
            anthropic_caps
                .fast_mode_headers
                .get("anthropic-beta")
                .map(String::as_str),
            Some("fast-mode-2026-02-01")
        );

        // Same profile over generic openai_chat relay: adapts to EffortOnly, drops PDF & anthropic beta header.
        let mut relay_caps = base;
        narrow_to_wire_protocol(
            "openai_compat",
            Some("chat_completions"),
            None,
            false,
            "claude-opus-5-5",
            &mut relay_caps,
        );
        assert_eq!(relay_caps.thinking_style, ThinkingStyle::EffortOnly);
        assert!(!has_pdf(&relay_caps));
        assert!(relay_caps.fast_mode_headers.is_empty());
    }

    #[test]
    fn gemini_wire_narrowing_respects_budget_vs_effort_by_dialect() {
        let patch = r#"{
            "supports_thinking": true,
            "thinking_style": "budget",
            "supports_thinking_off": true,
            "supported_efforts": ["low", "medium", "high"],
            "supports_temperature": true,
            "supports_top_p": true
        }"#;

        let mut native = resolve("google", Some("gemini_generate_content"), "gemini-2.5-flash");
        apply_overrides(&mut native, Some(patch)).unwrap();
        narrow_to_wire_protocol(
            "google",
            Some("gemini_generate_content"),
            None,
            false,
            "gemini-2.5-flash",
            &mut native,
        );
        assert_eq!(native.thinking_style, ThinkingStyle::Budget);
        assert!(native.supports_thinking_off);
        assert!(native.supported_efforts.is_empty());
        assert_eq!(
            native.server_tools,
            vec![ServerToolKind::GoogleSearch, ServerToolKind::UrlContext]
        );

        let mut interactions = resolve("google", Some("gemini_interactions"), "gemini-2.5-flash");
        apply_overrides(&mut interactions, Some(patch)).unwrap();
        narrow_to_wire_protocol(
            "google",
            Some("gemini_interactions"),
            None,
            false,
            "gemini-2.5-flash",
            &mut interactions,
        );
        assert_eq!(interactions.thinking_style, ThinkingStyle::EffortOnly);
        assert!(!interactions.supports_thinking_off);
        assert!(interactions.supported_efforts.is_empty());

        let mut compat = resolve("google", Some("chat_completions"), "gemini-2.5-flash");
        apply_overrides(&mut compat, Some(patch)).unwrap();
        narrow_to_wire_protocol(
            "google",
            Some("chat_completions"),
            None,
            false,
            "gemini-2.5-flash",
            &mut compat,
        );
        assert_eq!(compat.thinking_style, ThinkingStyle::EffortOnly);
        assert!(!compat.supports_thinking_off);
        assert!(compat.server_tools.is_empty());
    }

    #[test]
    fn deepseek_responses_drops_toggle_off_and_keeps_web_search() {
        let mut caps = resolve("deepseek", Some("responses"), "deepseek-v4-flash");
        apply_overrides(
            &mut caps,
            Some(
                r#"{
                    "supports_thinking": true,
                    "supports_thinking_off": true,
                    "thinking_style": "toggle_off",
                    "supported_efforts": ["low", "high", "max"]
                }"#,
            ),
        )
        .unwrap();
        narrow_to_wire_protocol(
            "deepseek",
            Some("responses"),
            None,
            false,
            "deepseek-v4-flash",
            &mut caps,
        );
        assert!(!caps.supports_thinking_off);
        assert_eq!(caps.thinking_style, ThinkingStyle::EffortOnly);
        assert_eq!(caps.server_tools, vec![ServerToolKind::WebSearch]);
    }

    #[test]
    fn server_tools_are_gated_by_protocol_dialect() {
        assert_eq!(
            resolve("xai", Some("responses"), "grok-4.6").server_tools,
            vec![
                ServerToolKind::WebSearch,
                ServerToolKind::XSearch,
                ServerToolKind::CodeExecution,
            ]
        );
        assert!(
            resolve("xai", Some("chat_completions"), "grok-4.6")
                .server_tools
                .is_empty()
        );
        assert_eq!(
            resolve("anthropic", None, "claude-opus-5-5").server_tools,
            vec![ServerToolKind::WebSearch]
        );
        assert_eq!(
            resolve("google", Some("gemini_interactions"), "gemini-3.8-flash").server_tools,
            vec![ServerToolKind::GoogleSearch, ServerToolKind::UrlContext]
        );
        assert!(resolve("openai", Some("responses"), "gpt-5.6").server_tools.is_empty());
    }

    #[test]
    fn filter_params_handles_always_on_adaptive_budget_fast_headers_and_clamping() {
        let mut caps = resolve("anthropic", None, "claude-opus-5-5");
        apply_overrides(
            &mut caps,
            Some(
                r#"{
                    "supports_thinking": true,
                    "thinking_style": "always_on",
                    "supports_thinking_off": false,
                    "supported_efforts": ["low", "medium", "high", "xhigh", "max"],
                    "default_effort": "high",
                    "supports_temperature": false,
                    "supports_top_p": false,
                    "supports_fast": true,
                    "fast_mode_headers": {"anthropic-beta": "fast-mode-2026-02-01"}
                }"#,
            ),
        )
        .unwrap();

        let mut params = ChatParams {
            model: "claude-opus-5-5".into(),
            temperature: Some(0.8),
            top_p: Some(0.9),
            thinking_enabled: false,
            thinking_budget: Some(8192),
            fast: true,
            ..Default::default()
        };
        filter_params(&mut params, &caps).unwrap();
        assert!(params.thinking_enabled, "always_on must force thinking_enabled=true");
        assert!(!params.supports_thinking_off);
        assert_eq!(params.thinking_style, ThinkingStyle::AlwaysOn);
        assert_eq!(params.thinking_budget, None, "budget_tokens dropped on always_on");
        assert_eq!(params.thinking_effort.as_deref(), Some("high"));
        assert_eq!(params.temperature, None);
        assert_eq!(params.top_p, None);
        assert!(params.fast);
        assert_eq!(
            params.fast_mode_headers.get("anthropic-beta").map(String::as_str),
            Some("fast-mode-2026-02-01")
        );

        // Temperature clamping when supported.
        let mut temp_caps = resolve("anthropic", None, "claude-sonnet-4");
        apply_overrides(&mut temp_caps, Some(r#"{"supports_temperature":true}"#)).unwrap();
        let mut temp_params = ChatParams {
            model: "claude-sonnet-4".into(),
            temperature: Some(1.5),
            ..Default::default()
        };
        filter_params(&mut temp_params, &temp_caps).unwrap();
        assert_eq!(temp_params.temperature, Some(1.0));
    }

    #[test]
    fn fast_mode_headers_validation_blocks_auth_and_sensitive_headers() {
        assert!(
            validate_overrides(Some(
                r#"{"fast_mode_headers":{"anthropic-beta":"fast-mode-2026-02-01"}}"#
            ))
            .is_ok()
        );

        for forbidden in [
            r#"{"fast_mode_headers":{"Authorization":"Bearer evil"}}"#,
            r#"{"fast_mode_headers":{"x-api-key":"stolen"}}"#,
            r#"{"fast_mode_headers":{"host":"evil.example"}}"#,
            r#"{"fast_mode_headers":{"":"empty"}}"#,
            r#"{"fast_mode_headers":{"x-ok":"bad\r\nvalue"}}"#,
        ] {
            assert!(validate_overrides(Some(forbidden)).is_err(), "accepted {forbidden}");
        }
    }

    #[test]
    fn malformed_and_unknown_overrides_are_rejected_atomically() {
        let mut caps = resolve("anthropic", None, "claude-opus-5-5");
        let before = caps.clone();
        for raw in [
            "not json at all",
            "[1,2,3]",
            r#"{"future_capability":true}"#,
            r#"{"supports_tools":"yes"}"#,
            r#"{"supports_tools":null}"#,
            r#"{"supported_efforts":["low","future"]}"#,
            r#"{"supported_efforts":["low",7]}"#,
            r#"{"supported_efforts":["low","low"]}"#,
            r#"{"server_tools":["web_search",7]}"#,
            r#"{"server_tools":["future_search"]}"#,
            r#"{"supported_efforts":["low","high"],"default_effort":"medium"}"#,
            r#"{"supported_cache_ttls":["5m"],"default_cache_ttl":"1h"}"#,
            r#"{"interleaved_reasoning_field":"arbitrary_field"}"#,
        ] {
            assert!(apply_overrides(&mut caps, Some(raw)).is_err(), "accepted {raw}");
            assert_eq!(caps.supports_tools, before.supports_tools);
            assert_eq!(caps.supported_efforts, before.supported_efforts);
            assert_eq!(caps.server_tools, before.server_tools);
        }
        apply_overrides(&mut caps, None).unwrap();
    }

    #[test]
    fn overrides_patch_and_roundtrip_serialize() {
        let mut patch = ProviderCapabilityOverrides {
            supports_thinking: OverrideField::Set(true),
            thinking_style: OverrideField::Set(ThinkingStyle::AlwaysOn),
            supports_thinking_off: OverrideField::Set(false),
            supported_efforts: OverrideField::Set(vec![CapabilityEffort::High, CapabilityEffort::Low]),
            responses_lite: OverrideField::Set(true),
            interleaved_reasoning_field: OverrideField::Set(Some(InterleavedReasoningField::ReasoningContent)),
            ..Default::default()
        };
        let raw = patch.to_storage_json().unwrap();
        let parsed = ProviderCapabilityOverrides::parse(&raw).unwrap();
        assert_eq!(parsed, patch);
        patch.fast_mode_headers = OverrideField::Set(BTreeMap::from([(
            "anthropic-beta".into(),
            "fast-mode-2026-02-01".into(),
        )]));
        let mut caps = resolve("anthropic", None, "claude-opus-5");
        apply_overrides(&mut caps, Some(&patch.to_storage_json().unwrap())).unwrap();
        assert_eq!(caps.supported_efforts, vec!["low", "high"]);
        assert!(caps.responses_lite);
        assert_eq!(
            caps.interleaved_reasoning_field,
            Some(InterleavedReasoningField::ReasoningContent)
        );
    }

    #[test]
    fn thinking_request_rejects_unknown_and_non_request_levels() {
        assert_eq!(
            resolve_thinking(true, Some(1024), None).unwrap(),
            (true, Some(1024), None)
        );
        assert_eq!(
            resolve_thinking(true, Some(1024), Some("off")).unwrap(),
            (false, None, None)
        );
        assert_eq!(
            resolve_thinking(false, Some(1024), Some("high")).unwrap(),
            (true, Some(1024), Some("high".into()))
        );
        for level in ["default", "none", "future", " high"] {
            assert!(
                resolve_thinking(true, Some(1024), Some(level)).is_err(),
                "accepted {level}"
            );
        }
    }

    #[test]
    fn rewrite_legacy_media_overrides_freezes_bools_into_a_list() {
        assert_eq!(
            rewrite_legacy_media_overrides(r#"{"supports_fast":true}"#).unwrap(),
            None
        );
        let images_off = rewrite_legacy_media_overrides(r#"{"supports_images":false}"#)
            .unwrap()
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&images_off).unwrap();
        assert_eq!(parsed["readable_mime_types"], serde_json::json!([]));
        assert!(parsed.get("supports_images").is_none());

        let both_on =
            rewrite_legacy_media_overrides(r#"{"supports_images":true,"supports_pdf":true,"supports_fast":true}"#)
                .unwrap()
                .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&both_on).unwrap();
        assert_eq!(
            parsed["readable_mime_types"],
            serde_json::json!(["image/jpeg", "image/png", "image/gif", "image/webp", "application/pdf"])
        );
        assert_eq!(parsed["supports_fast"], true);
        assert!(apply_overrides(&mut resolve("anthropic", None, "claude-opus-5"), Some(&both_on)).is_ok());
    }

    #[test]
    fn filter_params_clears_residual_effort_when_thinking_is_disabled() {
        let caps = ProviderCapabilities {
            supports_thinking: true,
            supports_thinking_off: true,
            thinking_style: ThinkingStyle::Adaptive,
            supported_efforts: vec!["low".into(), "medium".into(), "high".into(), "max".into()],
            default_effort: Some("high".into()),
            ..anthropic_default()
        };
        let mut params = ChatParams {
            model: "claude-opus-5".into(),
            max_tokens: Some(4096),
            thinking_enabled: false,
            thinking_budget: Some(8192),
            thinking_effort: Some("max".into()),
            ..Default::default()
        };
        filter_params(&mut params, &caps).unwrap();
        assert!(!params.thinking_enabled);
        assert_eq!(params.thinking_effort, None);
        assert_eq!(params.thinking_budget, None);
    }
}
