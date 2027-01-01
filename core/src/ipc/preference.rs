//! Shared IPC contracts for the closed public preferences surface.
//!
//! Storage remains string K/V because many headless subsystems read it without
//! a Tauri shell. IPC does not: every reachable key and every value shape is a
//! closed contract here, so adding an internal preference cannot silently add
//! a remote write API for it.

use serde::{Deserialize, Serialize};

use crate::agent::auto_review::DenyAskScope;
use crate::ipc::RequiredNullable;
use crate::provider::AnthropicToolSearchStrategy;
use crate::tools::ShellType;

/// Cross-platform public preference spelling for sandbox execution mode.
///
/// Desktop maps directly to [`crate::sandbox::ExecutionMode`]; Android keeps
/// the same closed wire contract without pulling in desktop-only sandbox
/// machinery.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxMode {
    Off,
    Auto,
    Container,
}

impl SandboxMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Auto => "auto",
            Self::Container => "container",
        }
    }

    pub fn parse(raw: Option<&str>) -> Result<Self, String> {
        match raw {
            None | Some("auto") => Ok(Self::Auto),
            Some("off") => Ok(Self::Off),
            Some("container") => Ok(Self::Container),
            Some(value) => Err(format!("unknown execution mode `{value}`")),
        }
    }
}

#[cfg(not(target_os = "android"))]
impl From<crate::sandbox::ExecutionMode> for SandboxMode {
    fn from(mode: crate::sandbox::ExecutionMode) -> Self {
        match mode {
            crate::sandbox::ExecutionMode::Off => Self::Off,
            crate::sandbox::ExecutionMode::Auto => Self::Auto,
            crate::sandbox::ExecutionMode::Container => Self::Container,
        }
    }
}

#[cfg(not(target_os = "android"))]
impl From<SandboxMode> for crate::sandbox::ExecutionMode {
    fn from(mode: SandboxMode) -> Self {
        match mode {
            SandboxMode::Off => Self::Off,
            SandboxMode::Auto => Self::Auto,
            SandboxMode::Container => Self::Container,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub enum PreferenceKey {
    #[serde(rename = "shell")]
    Shell,
    #[serde(rename = "sandbox.enabled")]
    SandboxMode,
    #[serde(rename = "search_provider")]
    SearchProvider,
    #[serde(rename = "voice.filter_level")]
    VoiceFilterLevel,
    #[serde(rename = "voice.download_url")]
    VoiceDownloadUrl,
    #[serde(rename = "android.manage_storage_enabled")]
    AndroidManageStorageEnabled,
    #[serde(rename = "autoreview.enabled")]
    AutoReviewEnabled,
    #[serde(rename = "autoreview.model")]
    AutoReviewModel,
    #[serde(rename = "autoreview.escalate")]
    AutoReviewEscalate,
    #[serde(rename = "autoreview.ask_user_on_deny")]
    AutoReviewAskUserOnDeny,
    #[serde(rename = "autoreview.ask_user_on_deny_scopes")]
    AutoReviewAskUserOnDenyScopes,
    #[serde(rename = "autoreview.allow_rules")]
    AutoReviewAllowRules,
    #[serde(rename = "autoreview.deny_rules")]
    AutoReviewDenyRules,
    #[serde(rename = "autoreview.environment")]
    AutoReviewEnvironment,
    #[serde(rename = "approvals.ttl_minutes")]
    ApprovalsTtlMinutes,
    /// `agent::auxiliary`: the model compaction and titles use instead of the
    /// conversation's own.
    #[serde(rename = "auxiliary.model")]
    AuxiliaryModel,
    #[serde(rename = "sub_agent.explore.model")]
    SubAgentExploreModel,
    #[serde(rename = "sub_agent.agent.model")]
    SubAgentAgentModel,
    /// Which Codex release this install claims to be, under `codex_request_shape`.
    #[serde(rename = "codex.client_version")]
    CodexClientVersion,
    /// How Google's OpenAI-compatible chat-completions adapter encodes thinking
    /// parameters (`auto`, `google_thinking_config`, or `reasoning_effort`).
    #[serde(rename = "google.compat_thinking_mode")]
    GoogleCompatThinkingMode,
    /// Whether `gemini_generate_content` keeps `includeThoughts: true` when
    /// `thinking_enabled` is false (e.g. background summary/title passes).
    #[serde(rename = "google.include_thoughts_when_off")]
    GoogleIncludeThoughtsWhenOff,
    /// Default logical model ID for `image_gen` (Studio & `generate_image` tool).
    #[serde(rename = "media.default_image_model_id")]
    MediaDefaultImageModelId,
    /// Default logical model ID for `video_gen` (Studio & `generate_video` tool).
    #[serde(rename = "media.default_video_model_id")]
    MediaDefaultVideoModelId,
    /// Deferred tool search strategy used on Anthropic Messages API
    /// (`server_bm25`, `server_regex`, or `client_tool_reference`).
    #[serde(rename = "tools.anthropic_search_strategy")]
    ToolsAnthropicSearchStrategy,
}

impl PreferenceKey {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Shell => "shell",
            Self::SandboxMode => "sandbox.enabled",
            Self::SearchProvider => "search_provider",
            Self::VoiceFilterLevel => "voice.filter_level",
            Self::VoiceDownloadUrl => "voice.download_url",
            Self::AndroidManageStorageEnabled => "android.manage_storage_enabled",
            Self::AutoReviewEnabled => "autoreview.enabled",
            Self::AutoReviewModel => "autoreview.model",
            Self::AutoReviewEscalate => "autoreview.escalate",
            Self::AutoReviewAskUserOnDeny => "autoreview.ask_user_on_deny",
            Self::AutoReviewAskUserOnDenyScopes => "autoreview.ask_user_on_deny_scopes",
            Self::AutoReviewAllowRules => "autoreview.allow_rules",
            Self::AutoReviewDenyRules => "autoreview.deny_rules",
            Self::AutoReviewEnvironment => "autoreview.environment",
            Self::ApprovalsTtlMinutes => "approvals.ttl_minutes",
            Self::AuxiliaryModel => "auxiliary.model",
            Self::SubAgentExploreModel => "sub_agent.explore.model",
            Self::SubAgentAgentModel => "sub_agent.agent.model",
            Self::CodexClientVersion => "codex.client_version",
            Self::GoogleCompatThinkingMode => "google.compat_thinking_mode",
            Self::GoogleIncludeThoughtsWhenOff => "google.include_thoughts_when_off",
            Self::MediaDefaultImageModelId => "media.default_image_model_id",
            Self::MediaDefaultVideoModelId => "media.default_video_model_id",
            Self::ToolsAnthropicSearchStrategy => "tools.anthropic_search_strategy",
        }
    }

    /// These values control code execution or who answers an approval. A
    /// remote client may use the typed command for ordinary preferences, but
    /// must change these on the host that will execute the result.
    pub const fn is_server_owned(self) -> bool {
        matches!(
            self,
            Self::SandboxMode
                | Self::AutoReviewEnabled
                | Self::AutoReviewModel
                | Self::AutoReviewEscalate
                | Self::AutoReviewAskUserOnDeny
                | Self::AutoReviewAskUserOnDenyScopes
                | Self::AutoReviewAllowRules
                | Self::AutoReviewDenyRules
                | Self::AutoReviewEnvironment
                // Pointing it at another provider sends every later summary
                // there — the whole transcript — so it is set on the machine.
                | Self::AuxiliaryModel
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchProvider {
    Tavily,
    Zhipu,
}

impl SearchProvider {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tavily => "tavily",
            Self::Zhipu => "zhipu",
        }
    }

    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "tavily" => Ok(Self::Tavily),
            "zhipu" => Ok(Self::Zhipu),
            _ => Err(format!("preference `search_provider` has unknown value {value:?}")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VoiceFilterLevel {
    Off,
    Standard,
    Aggressive,
}

impl VoiceFilterLevel {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Standard => "standard",
            Self::Aggressive => "aggressive",
        }
    }

    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "off" => Ok(Self::Off),
            "standard" => Ok(Self::Standard),
            "aggressive" => Ok(Self::Aggressive),
            _ => Err(format!("preference `voice.filter_level` has unknown value {value:?}")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GoogleCompatThinkingMode {
    Auto,
    GoogleThinkingConfig,
    ReasoningEffort,
}

impl GoogleCompatThinkingMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::GoogleThinkingConfig => "google_thinking_config",
            Self::ReasoningEffort => "reasoning_effort",
        }
    }

    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "auto" => Ok(Self::Auto),
            "google_thinking_config" => Ok(Self::GoogleThinkingConfig),
            "reasoning_effort" => Ok(Self::ReasoningEffort),
            _ => Err(format!(
                "preference `google.compat_thinking_mode` has unknown value {value:?}"
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreferenceReadRequest {
    pub key: PreferenceKey,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreferenceModelSelectionRequest {
    pub provider_id: String,
    pub model_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PreferenceModelSelectionInfoResponse {
    pub provider_id: String,
    pub model_id: String,
}

/// A tagged union rather than a generic `{ key, value: string }`: serde checks
/// the value against the selected key before anything reaches storage.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "key", deny_unknown_fields)]
pub enum PreferenceUpdateRequest {
    #[serde(rename = "shell")]
    Shell { value: ShellType },
    #[serde(rename = "sandbox.enabled")]
    SandboxMode { value: SandboxMode },
    #[serde(rename = "search_provider")]
    SearchProvider { value: SearchProvider },
    #[serde(rename = "voice.filter_level")]
    VoiceFilterLevel { value: VoiceFilterLevel },
    #[serde(rename = "voice.download_url")]
    VoiceDownloadUrl { value: RequiredNullable<String> },
    #[serde(rename = "android.manage_storage_enabled")]
    AndroidManageStorageEnabled { value: bool },
    #[serde(rename = "autoreview.enabled")]
    AutoReviewEnabled { value: bool },
    #[serde(rename = "autoreview.model")]
    AutoReviewModel {
        value: RequiredNullable<PreferenceModelSelectionRequest>,
    },
    #[serde(rename = "autoreview.escalate")]
    AutoReviewEscalate { value: bool },
    #[serde(rename = "autoreview.ask_user_on_deny")]
    AutoReviewAskUserOnDeny { value: bool },
    #[serde(rename = "autoreview.ask_user_on_deny_scopes")]
    AutoReviewAskUserOnDenyScopes { value: Vec<DenyAskScope> },
    #[serde(rename = "autoreview.allow_rules")]
    AutoReviewAllowRules { value: String },
    #[serde(rename = "autoreview.deny_rules")]
    AutoReviewDenyRules { value: String },
    #[serde(rename = "autoreview.environment")]
    AutoReviewEnvironment { value: String },
    #[serde(rename = "approvals.ttl_minutes")]
    ApprovalsTtlMinutes { value: u64 },
    #[serde(rename = "auxiliary.model")]
    AuxiliaryModel {
        value: RequiredNullable<PreferenceModelSelectionRequest>,
    },
    #[serde(rename = "sub_agent.explore.model")]
    SubAgentExploreModel {
        value: RequiredNullable<PreferenceModelSelectionRequest>,
    },
    #[serde(rename = "sub_agent.agent.model")]
    SubAgentAgentModel {
        value: RequiredNullable<PreferenceModelSelectionRequest>,
    },
    /// Free text: the override exists to answer a backend that started
    /// refusing a particular version, and a closed list we maintain would be
    /// the reason it could not be used. `null` clears it back to the default.
    #[serde(rename = "codex.client_version")]
    CodexClientVersion { value: RequiredNullable<String> },
    #[serde(rename = "google.compat_thinking_mode")]
    GoogleCompatThinkingMode { value: GoogleCompatThinkingMode },
    #[serde(rename = "google.include_thoughts_when_off")]
    GoogleIncludeThoughtsWhenOff { value: bool },
    #[serde(rename = "media.default_image_model_id")]
    MediaDefaultImageModelId { value: RequiredNullable<String> },
    #[serde(rename = "media.default_video_model_id")]
    MediaDefaultVideoModelId { value: RequiredNullable<String> },
    #[serde(rename = "tools.anthropic_search_strategy")]
    ToolsAnthropicSearchStrategy { value: AnthropicToolSearchStrategy },
}

/// Typed current value. `null` means the row is absent; it is not a second
/// spelling accepted by a non-null update variant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "key", content = "value")]
pub enum PreferenceInfoResponse {
    #[serde(rename = "shell")]
    Shell(Option<ShellType>),
    #[serde(rename = "sandbox.enabled")]
    SandboxMode(Option<SandboxMode>),
    #[serde(rename = "search_provider")]
    SearchProvider(Option<SearchProvider>),
    #[serde(rename = "voice.filter_level")]
    VoiceFilterLevel(Option<VoiceFilterLevel>),
    #[serde(rename = "voice.download_url")]
    VoiceDownloadUrl(Option<String>),
    #[serde(rename = "android.manage_storage_enabled")]
    AndroidManageStorageEnabled(Option<bool>),
    #[serde(rename = "autoreview.enabled")]
    AutoReviewEnabled(Option<bool>),
    #[serde(rename = "autoreview.model")]
    AutoReviewModel(Option<PreferenceModelSelectionInfoResponse>),
    #[serde(rename = "autoreview.escalate")]
    AutoReviewEscalate(Option<bool>),
    #[serde(rename = "autoreview.ask_user_on_deny")]
    AutoReviewAskUserOnDeny(Option<bool>),
    #[serde(rename = "autoreview.ask_user_on_deny_scopes")]
    AutoReviewAskUserOnDenyScopes(Option<Vec<DenyAskScope>>),
    #[serde(rename = "autoreview.allow_rules")]
    AutoReviewAllowRules(Option<String>),
    #[serde(rename = "autoreview.deny_rules")]
    AutoReviewDenyRules(Option<String>),
    #[serde(rename = "autoreview.environment")]
    AutoReviewEnvironment(Option<String>),
    #[serde(rename = "approvals.ttl_minutes")]
    ApprovalsTtlMinutes(Option<u64>),
    #[serde(rename = "auxiliary.model")]
    AuxiliaryModel(Option<PreferenceModelSelectionInfoResponse>),
    #[serde(rename = "sub_agent.explore.model")]
    SubAgentExploreModel(Option<PreferenceModelSelectionInfoResponse>),
    #[serde(rename = "sub_agent.agent.model")]
    SubAgentAgentModel(Option<PreferenceModelSelectionInfoResponse>),
    #[serde(rename = "codex.client_version")]
    CodexClientVersion(Option<String>),
    #[serde(rename = "google.compat_thinking_mode")]
    GoogleCompatThinkingMode(Option<GoogleCompatThinkingMode>),
    #[serde(rename = "google.include_thoughts_when_off")]
    GoogleIncludeThoughtsWhenOff(Option<bool>),
    #[serde(rename = "media.default_image_model_id")]
    MediaDefaultImageModelId(Option<String>),
    #[serde(rename = "media.default_video_model_id")]
    MediaDefaultVideoModelId(Option<String>),
    #[serde(rename = "tools.anthropic_search_strategy")]
    ToolsAnthropicSearchStrategy(Option<AnthropicToolSearchStrategy>),
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn preference_update_request_validates_key_value_pairs_and_required_nullables() {
        let shell: PreferenceUpdateRequest = serde_json::from_value(json!({
            "key": "shell",
            "value": "cmd"
        }))
        .unwrap();
        assert_eq!(shell, PreferenceUpdateRequest::Shell { value: ShellType::Cmd });

        let sandbox: PreferenceUpdateRequest = serde_json::from_value(json!({
            "key": "sandbox.enabled",
            "value": "container"
        }))
        .unwrap();
        assert_eq!(
            sandbox,
            PreferenceUpdateRequest::SandboxMode {
                value: SandboxMode::Container
            }
        );

        let clear_model: PreferenceUpdateRequest = serde_json::from_value(json!({
            "key": "autoreview.model",
            "value": null
        }))
        .unwrap();
        assert_eq!(
            clear_model,
            PreferenceUpdateRequest::AutoReviewModel {
                value: RequiredNullable(None)
            }
        );

        // Omitting `value` on a nullable preference update must fail.
        assert!(serde_json::from_value::<PreferenceUpdateRequest>(json!({ "key": "autoreview.model" })).is_err());
        assert!(serde_json::from_value::<PreferenceUpdateRequest>(json!({ "key": "voice.download_url" })).is_err());
        // Mismatched type or unknown field must fail.
        assert!(serde_json::from_value::<PreferenceUpdateRequest>(json!({ "key": "shell", "value": true })).is_err());
        assert!(
            serde_json::from_value::<PreferenceUpdateRequest>(json!({
                "key": "shell",
                "value": "cmd",
                "extra": 1
            }))
            .is_err()
        );
        // Unknown key must fail.
        assert!(
            serde_json::from_value::<PreferenceUpdateRequest>(json!({
                "key": "unknown.key",
                "value": "x"
            }))
            .is_err()
        );
    }

    #[test]
    fn preference_info_response_serializes_adjacently_tagged_key_and_value() {
        let absent = serde_json::to_value(PreferenceInfoResponse::Shell(None)).unwrap();
        assert_eq!(absent, json!({ "key": "shell", "value": null }));

        let present = serde_json::to_value(PreferenceInfoResponse::SandboxMode(Some(SandboxMode::Auto))).unwrap();
        assert_eq!(present, json!({ "key": "sandbox.enabled", "value": "auto" }));

        let model = serde_json::to_value(PreferenceInfoResponse::AutoReviewModel(Some(
            PreferenceModelSelectionInfoResponse {
                provider_id: "p1".into(),
                model_id: "m1".into(),
            },
        )))
        .unwrap();
        assert_eq!(
            model,
            json!({
                "key": "autoreview.model",
                "value": { "provider_id": "p1", "model_id": "m1" }
            })
        );
    }

    #[test]
    fn preference_key_wire_spellings_round_trip_and_classify_server_ownership() {
        assert_eq!(
            serde_json::to_value(PreferenceKey::SandboxMode).unwrap(),
            "sandbox.enabled"
        );
        assert_eq!(
            serde_json::from_value::<PreferenceKey>(json!("tools.anthropic_search_strategy")).unwrap(),
            PreferenceKey::ToolsAnthropicSearchStrategy
        );
        assert!(PreferenceKey::SandboxMode.is_server_owned());
        assert!(PreferenceKey::AuxiliaryModel.is_server_owned());
        assert!(!PreferenceKey::Shell.is_server_owned());
    }
}
