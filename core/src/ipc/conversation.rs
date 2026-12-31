//! Shared IPC contracts for conversation CRUD, search, compaction, and context status.

use serde::{Deserialize, Serialize};

use crate::agent::CompactCircuitBreakerState;
use crate::agent::modes::ChatMode;
use crate::db::entity::conversation;
use crate::db::sea::ops::conversation::TranscriptHit;
use crate::ipc::{RequiredNullable, double_option};
use crate::provider::capabilities::StoredThinkingLevel;

/// The complete set of first-party conversation kinds exposed over IPC.
///
/// Persistence remains nullable because ordinary conversations have no kind.
/// A present value is parsed here rather than copied through as a string, so a
/// corrupt or newer database value cannot silently become part of the public
/// contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ConversationAgentKind {
    Explore,
    Agent,
    Acp,
    RemoteAgent,
    PlanReview,
    ImplReview,
}

impl ConversationAgentKind {
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "explore" => Ok(Self::Explore),
            "agent" => Ok(Self::Agent),
            "acp" => Ok(Self::Acp),
            "remote_agent" => Ok(Self::RemoteAgent),
            "plan_review" => Ok(Self::PlanReview),
            "impl_review" => Ok(Self::ImplReview),
            _ => Err(format!("unknown conversation agent kind `{value}`")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConversationInfoResponse {
    pub id: String,
    pub title: Option<String>,
    pub assistant_id: Option<String>,
    pub is_pinned: bool,
    pub is_archived: bool,
    pub message_count: i32,
    pub created_at: i64,
    pub updated_at: i64,
    pub project_id: Option<String>,
    pub thinking_level: Option<StoredThinkingLevel>,
    pub fast_mode: bool,
    pub mode: Option<ChatMode>,
    pub head_message_id: Option<String>,
    pub accept_edits: bool,
    pub parent_conversation_id: Option<String>,
    pub spawned_by_message_id: Option<String>,
    pub spawned_by_call_id: Option<String>,
    pub spawned_turn_id: Option<String>,
    pub agent_kind: Option<ConversationAgentKind>,
    pub agent_provider_id: Option<String>,
    pub agent_model_id: Option<String>,
    pub logical_model_id: Option<String>,
    pub deployment_id: Option<String>,
}

impl TryFrom<conversation::Model> for ConversationInfoResponse {
    type Error = String;

    fn try_from(row: conversation::Model) -> Result<Self, Self::Error> {
        let thinking_level = row
            .thinking_level
            .as_deref()
            .map(StoredThinkingLevel::parse)
            .transpose()?;
        let mode = row.mode.as_deref().map(ChatMode::parse).transpose()?;
        let agent_kind = row
            .agent_kind
            .as_deref()
            .map(ConversationAgentKind::parse)
            .transpose()?;
        let is_pinned = row.is_pinned.get();
        let is_archived = row.is_archived.get();
        let fast_mode = row.fast_mode.get();
        let accept_edits = row.accept_edits.get();
        Ok(Self {
            id: row.id,
            title: row.title,
            assistant_id: row.assistant_id,
            is_pinned,
            is_archived,
            message_count: row.message_count,
            created_at: row.created_at,
            updated_at: row.updated_at,
            project_id: row.project_id,
            thinking_level,
            fast_mode,
            mode,
            head_message_id: row.head_message_id,
            accept_edits,
            parent_conversation_id: row.parent_conversation_id,
            spawned_by_message_id: row.spawned_by_message_id,
            spawned_by_call_id: row.spawned_by_call_id,
            spawned_turn_id: row.spawned_turn_id,
            agent_kind,
            agent_provider_id: row.agent_provider_id,
            agent_model_id: row.agent_model_id,
            logical_model_id: row.logical_model_id,
            deployment_id: row.deployment_id,
        })
    }
}

pub type ConversationListResponse = Vec<ConversationInfoResponse>;

/// Summarise the conversation's history down to a summary row.
///
/// Refused while a turn is running so concurrent compaction cannot race with
/// the active turn's transcript path.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConversationCompactionRequest {
    pub conversation_id: String,
    pub custom_instructions: RequiredNullable<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConversationListRequest {
    pub archived: bool,
    pub project_id: RequiredNullable<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConversationCreateRequest {
    pub title: RequiredNullable<String>,
    pub project_id: RequiredNullable<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConversationUpdateRequest {
    pub id: String,
    pub title: Option<String>,
    pub is_pinned: Option<bool>,
    pub is_archived: Option<bool>,
    #[serde(default, deserialize_with = "double_option")]
    pub mode: Option<Option<ChatMode>>,
    #[serde(default, deserialize_with = "double_option")]
    pub assistant_id: Option<Option<String>>,
    #[serde(default, deserialize_with = "double_option")]
    pub thinking_level: Option<Option<StoredThinkingLevel>>,
    pub fast_mode: Option<bool>,
    pub accept_edits: Option<bool>,
    #[serde(default, deserialize_with = "double_option")]
    pub project_id: Option<Option<String>>,
}

impl ConversationUpdateRequest {
    pub fn needs_turn_guard(&self) -> bool {
        self.assistant_id.is_some()
            || self.thinking_level.is_some()
            || self.fast_mode.is_some()
            || self.accept_edits.is_some()
            || self.project_id.is_some()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConversationSearchRequest {
    pub query: String,
    pub limit: RequiredNullable<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TranscriptRole {
    User,
    Assistant,
}

impl TranscriptRole {
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "user" => Ok(Self::User),
            "assistant" => Ok(Self::Assistant),
            _ => Err(format!("unknown transcript role `{value}`")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConversationSearchHitInfoResponse {
    pub conversation_id: String,
    pub title: Option<String>,
    pub role: TranscriptRole,
    pub snippet: String,
    pub created_at: i64,
}

impl TryFrom<TranscriptHit> for ConversationSearchHitInfoResponse {
    type Error = String;

    fn try_from(hit: TranscriptHit) -> Result<Self, Self::Error> {
        Ok(Self {
            conversation_id: hit.conversation_id,
            title: hit.title,
            role: TranscriptRole::parse(&hit.role)?,
            snippet: hit.snippet,
            created_at: hit.created_at,
        })
    }
}

pub type ConversationSearchHitListResponse = Vec<ConversationSearchHitInfoResponse>;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConversationDeleteRequest {
    pub id: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ContextMessageBreakdownResponse {
    pub user: usize,
    pub assistant: usize,
    pub tool: usize,
    pub media: usize,
    pub summary: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ContextTokenBreakdownResponse {
    pub messages: usize,
    pub messages_detail: ContextMessageBreakdownResponse,
    pub system_prompt: usize,
    pub system_tools: usize,
    pub sub_agents: usize,
    pub skills: usize,
    pub plugins: usize,
    pub rules: usize,
    pub free: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ContextCacheUsageResponse {
    pub input_tokens: u64,
    pub cache_read_tokens: u64,
    pub uncached_input_tokens: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ContextInfoResponse {
    pub estimated_tokens: usize,
    pub context_limit: usize,
    pub compact_threshold: usize,
    pub auto_compact_enabled: bool,
    pub circuit_breaker_state: CompactCircuitBreakerState,
    pub message_count: usize,
    /// Whose window this is. A number on its own cannot say, and a delegated run
    /// routinely has a different one from the conversation that started it.
    pub model: String,
    /// `explore` | `agent` when this conversation is a delegated run, `None`
    /// when it is somebody's own. Read off the row rather than inferred from the
    /// sidebar, which cannot see these at all.
    pub agent_kind: Option<ConversationAgentKind>,
    pub breakdown: ContextTokenBreakdownResponse,
    pub last_turn_cache: Option<ContextCacheUsageResponse>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn conversation_update_distinguishes_omitted_vs_null_and_rejects_unknown_fields() {
        let valid = json!({
            "id": "conv-1",
            "mode": null,
            "is_pinned": true
        });
        let parsed: ConversationUpdateRequest = serde_json::from_value(valid.clone()).unwrap();
        assert_eq!(parsed.mode, Some(None));
        assert_eq!(parsed.project_id, None);
        assert_eq!(parsed.is_pinned, Some(true));
        assert!(!parsed.needs_turn_guard());

        let mut extra = valid;
        extra["extra"] = json!(1);
        assert!(serde_json::from_value::<ConversationUpdateRequest>(extra).is_err());
    }

    #[test]
    fn conversation_agent_kind_and_transcript_role_reject_unknown_values() {
        assert_eq!(ConversationAgentKind::parse("acp").unwrap(), ConversationAgentKind::Acp);
        assert!(ConversationAgentKind::parse("future_agent").is_err());
        assert_eq!(TranscriptRole::parse("assistant").unwrap(), TranscriptRole::Assistant);
        assert!(TranscriptRole::parse("system").is_err());
    }

    #[test]
    fn context_info_response_always_serializes_breakdown_and_last_turn_cache() {
        let without_cache = ContextInfoResponse {
            estimated_tokens: 1_200,
            context_limit: 200_000,
            compact_threshold: 160_000,
            auto_compact_enabled: true,
            circuit_breaker_state: CompactCircuitBreakerState::Closed,
            message_count: 4,
            model: "claude-sonnet-4-6".into(),
            agent_kind: None,
            breakdown: ContextTokenBreakdownResponse::default(),
            last_turn_cache: None,
        };
        let without_cache_json = serde_json::to_value(&without_cache).unwrap();
        let obj = without_cache_json.as_object().unwrap();
        assert!(obj.contains_key("breakdown"));
        assert!(obj.contains_key("last_turn_cache"));
        assert_eq!(obj["last_turn_cache"], Value::Null);
        assert_eq!(
            obj["breakdown"],
            json!({
                "messages": 0,
                "messages_detail": {
                    "user": 0,
                    "assistant": 0,
                    "tool": 0,
                    "media": 0,
                    "summary": 0
                },
                "system_prompt": 0,
                "system_tools": 0,
                "sub_agents": 0,
                "skills": 0,
                "plugins": 0,
                "rules": 0,
                "free": 0
            })
        );

        // `ContextCacheUsageResponse` must remain `Copy` for callers.
        let cache = ContextCacheUsageResponse {
            input_tokens: 1_200,
            cache_read_tokens: 900,
            uncached_input_tokens: 300,
        };
        let copied_cache = cache;
        let with_cache = ContextInfoResponse {
            breakdown: ContextTokenBreakdownResponse {
                messages: 600,
                messages_detail: ContextMessageBreakdownResponse {
                    user: 100,
                    assistant: 250,
                    tool: 150,
                    media: 50,
                    summary: 50,
                },
                system_prompt: 200,
                system_tools: 150,
                sub_agents: 50,
                skills: 60,
                plugins: 40,
                rules: 100,
                free: 198_800,
            },
            last_turn_cache: Some(cache),
            ..without_cache
        };
        assert_eq!(copied_cache, with_cache.last_turn_cache.unwrap());

        let with_cache_json = serde_json::to_value(&with_cache).unwrap();
        assert_eq!(
            with_cache_json["last_turn_cache"],
            json!({
                "input_tokens": 1_200,
                "cache_read_tokens": 900,
                "uncached_input_tokens": 300
            })
        );
        assert_eq!(with_cache_json["breakdown"]["messages_detail"]["media"], 50);
        assert_eq!(with_cache_json["breakdown"]["free"], 198_800);
    }
}
