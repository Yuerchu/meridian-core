//! Shared IPC contracts for messages, transcript trees, turns, ratings,
//! context attachments, file uploads, exports, and hosted session notices.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::agent::parse_stored_tool_calls;
use crate::agent::sub_agents::SubAgentKind as CoreSubAgentKind;
use crate::agent::tool_media::{self, ToolMediaResponse};
use crate::db;
use crate::db::entity::message as message_entity;
use crate::db::models::turn::{TurnPhase as CoreTurnPhase, TurnStatus as CoreTurnStatus};
use crate::decimal::Decimal;
use crate::events::{
    AcpNoticeAction as CoreAcpNoticeAction, AcpNoticeCategory as CoreAcpNoticeCategory,
    AcpNoticeSeverity as CoreAcpNoticeSeverity, AcpSessionNoticeEvent,
    AutoReviewAuthorization as CoreAutoReviewAuthorization, AutoReviewEvidence as CoreAutoReviewEvidence,
    AutoReviewOutcome as CoreAutoReviewOutcome, AutoReviewRisk as CoreAutoReviewRisk,
    AutoReviewStage as CoreAutoReviewStage, AutoReviewVerdict as CoreAutoReviewVerdict, ToolCallDiff,
    ToolOutcome as CoreToolOutcome,
};
use crate::ipc::deserialize_required_nullable;
use crate::turn::TurnTrigger;
use crate::workspace::reference::MessageContextKind as CoreMessageContextKind;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolCallKind {
    Function,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageRole {
    User,
    Assistant,
    Tool,
    Context,
}

impl From<db::models::message::MessageRole> for MessageRole {
    fn from(role: db::models::message::MessageRole) -> Self {
        match role {
            db::models::message::MessageRole::User => Self::User,
            db::models::message::MessageRole::Assistant => Self::Assistant,
            db::models::message::MessageRole::Tool => Self::Tool,
            db::models::message::MessageRole::Context => Self::Context,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ToolCallFunctionResponse {
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ToolCallInfoResponse {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: ToolCallKind,
    pub function: ToolCallFunctionResponse,
}

impl From<crate::provider::ToolCall> for ToolCallInfoResponse {
    fn from(call: crate::provider::ToolCall) -> Self {
        Self {
            id: call.id,
            kind: ToolCallKind::Function,
            function: ToolCallFunctionResponse {
                name: call.name,
                arguments: call.arguments,
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UploadedImageResponse {
    pub url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UploadedFileResponse {
    pub url: String,
    pub mime_type: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum UploadFileResponse {
    ImageUrl { image_url: UploadedImageResponse },
    File { file: UploadedFileResponse },
}

impl UploadFileResponse {
    pub fn from_stored(uri: String, mime_type: String, name: String) -> Self {
        if mime_type.starts_with("image/") {
            Self::ImageUrl {
                image_url: UploadedImageResponse { url: uri },
            }
        } else {
            Self::File {
                file: UploadedFileResponse {
                    url: uri,
                    mime_type,
                    name,
                },
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageSource {
    Voice,
    Shell,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageContextKind {
    ProjectFile,
    ProjectDirectory,
    ShellOutput,
    Conversation,
}

impl From<CoreMessageContextKind> for MessageContextKind {
    fn from(kind: CoreMessageContextKind) -> Self {
        match kind {
            CoreMessageContextKind::ProjectFile => Self::ProjectFile,
            CoreMessageContextKind::ProjectDirectory => Self::ProjectDirectory,
            CoreMessageContextKind::ShellOutput => Self::ShellOutput,
            CoreMessageContextKind::Conversation => Self::Conversation,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "i32", into = "i32")]
pub enum MessageRating {
    Negative,
    Positive,
}

impl TryFrom<i32> for MessageRating {
    type Error = String;

    fn try_from(value: i32) -> Result<Self, Self::Error> {
        match value {
            -1 => Ok(Self::Negative),
            1 => Ok(Self::Positive),
            _ => Err(format!("unknown message rating {value}; expected -1 or 1")),
        }
    }
}

impl From<MessageRating> for i32 {
    fn from(rating: MessageRating) -> Self {
        match rating {
            MessageRating::Negative => -1,
            MessageRating::Positive => 1,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolOutcome {
    Success,
    Denied,
    Error,
}

impl From<CoreToolOutcome> for ToolOutcome {
    fn from(outcome: CoreToolOutcome) -> Self {
        match outcome {
            CoreToolOutcome::Success => Self::Success,
            CoreToolOutcome::Denied => Self::Denied,
            CoreToolOutcome::Error => Self::Error,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MessageContextInfoResponse {
    pub id: String,
    pub position: i32,
    pub kind: MessageContextKind,
    pub display_path: Option<String>,
    pub line_start: Option<i32>,
    pub line_end: Option<i32>,
    pub byte_count: i32,
    pub line_count: i32,
    pub token_count: i32,
    pub truncated: bool,
}

impl TryFrom<db::entity::message_context_item::Model> for MessageContextInfoResponse {
    type Error = String;

    fn try_from(row: db::entity::message_context_item::Model) -> Result<Self, Self::Error> {
        if row.id.is_empty() {
            return Err("message context item id must not be empty".to_string());
        }
        if row.position < 0 || row.byte_count < 0 || row.line_count < 0 || row.token_count < 0 {
            return Err(format!("message context item {} has negative counts", row.id));
        }
        if row.line_start.is_some_and(|value| value <= 0)
            || row.line_end.is_some_and(|value| value <= 0)
            || matches!((row.line_start, row.line_end), (Some(start), Some(end)) if end < start)
        {
            return Err(format!("message context item {} has an invalid line range", row.id));
        }
        let truncated = row.truncated.get();
        let core_kind = row.kind;
        match core_kind {
            CoreMessageContextKind::ProjectFile => {
                if row.display_path.as_deref().is_none_or(str::is_empty) {
                    return Err(format!("project file context item {} has no display_path", row.id));
                }
                if row.line_start.is_some() != row.line_end.is_some() {
                    return Err(format!("project file context item {} has a partial line range", row.id));
                }
            }
            CoreMessageContextKind::ProjectDirectory => {
                if row.display_path.as_deref().is_none_or(str::is_empty) {
                    return Err(format!("project directory context item {} has no display_path", row.id));
                }
                if row.line_start.is_some() || row.line_end.is_some() {
                    return Err(format!("project directory context item {} has a line range", row.id));
                }
            }
            CoreMessageContextKind::ShellOutput => {
                if row.display_path.is_some() || row.line_start.is_some() || row.line_end.is_some() {
                    return Err(format!("shell output context item {} has file metadata", row.id));
                }
            }
            CoreMessageContextKind::Conversation => {
                if row.display_path.as_deref().is_none_or(str::is_empty) {
                    return Err(format!("conversation context item {} has no title", row.id));
                }
                if row.line_start.is_some() || row.line_end.is_some() {
                    return Err(format!("conversation context item {} has a line range", row.id));
                }
            }
        }
        Ok(Self {
            id: row.id,
            position: row.position,
            kind: core_kind.into(),
            display_path: row.display_path,
            line_start: row.line_start,
            line_end: row.line_end,
            byte_count: row.byte_count,
            line_count: row.line_count,
            token_count: row.token_count,
            truncated,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutoReviewOutcome {
    Allow,
    Deny,
    Unreadable,
}

impl From<CoreAutoReviewOutcome> for AutoReviewOutcome {
    fn from(outcome: CoreAutoReviewOutcome) -> Self {
        match outcome {
            CoreAutoReviewOutcome::Allow => Self::Allow,
            CoreAutoReviewOutcome::Deny => Self::Deny,
            CoreAutoReviewOutcome::Unreadable => Self::Unreadable,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutoReviewRisk {
    Low,
    Medium,
    High,
    Critical,
}

impl From<CoreAutoReviewRisk> for AutoReviewRisk {
    fn from(risk: CoreAutoReviewRisk) -> Self {
        match risk {
            CoreAutoReviewRisk::Low => Self::Low,
            CoreAutoReviewRisk::Medium => Self::Medium,
            CoreAutoReviewRisk::High => Self::High,
            CoreAutoReviewRisk::Critical => Self::Critical,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutoReviewAuthorization {
    Unknown,
    Low,
    Medium,
    High,
}

impl From<CoreAutoReviewAuthorization> for AutoReviewAuthorization {
    fn from(authorization: CoreAutoReviewAuthorization) -> Self {
        match authorization {
            CoreAutoReviewAuthorization::Unknown => Self::Unknown,
            CoreAutoReviewAuthorization::Low => Self::Low,
            CoreAutoReviewAuthorization::Medium => Self::Medium,
            CoreAutoReviewAuthorization::High => Self::High,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutoReviewStage {
    Quick,
    Investigate,
}

impl From<CoreAutoReviewStage> for AutoReviewStage {
    fn from(stage: CoreAutoReviewStage) -> Self {
        match stage {
            CoreAutoReviewStage::Quick => Self::Quick,
            CoreAutoReviewStage::Investigate => Self::Investigate,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AutoReviewEvidenceInfoResponse {
    pub tool: String,
    pub arguments: String,
}

impl From<CoreAutoReviewEvidence> for AutoReviewEvidenceInfoResponse {
    fn from(evidence: CoreAutoReviewEvidence) -> Self {
        Self {
            tool: evidence.tool,
            arguments: evidence.arguments,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AutoReviewVerdictInfoResponse {
    pub outcome: AutoReviewOutcome,
    pub risk: Option<AutoReviewRisk>,
    pub authorization: Option<AutoReviewAuthorization>,
    pub rationale: Option<String>,
    pub stage: Option<AutoReviewStage>,
    pub model: Option<String>,
    pub evidence: Vec<AutoReviewEvidenceInfoResponse>,
}

impl From<CoreAutoReviewVerdict> for AutoReviewVerdictInfoResponse {
    fn from(verdict: CoreAutoReviewVerdict) -> Self {
        Self {
            outcome: verdict.outcome.into(),
            risk: verdict.risk.map(Into::into),
            authorization: verdict.authorization.map(Into::into),
            rationale: verdict.rationale,
            stage: verdict.stage.map(Into::into),
            model: verdict.model,
            evidence: verdict.evidence.into_iter().map(Into::into).collect(),
        }
    }
}

/// One hunk of the diff a hosted agent reported. `old_text` is null for a file
/// that did not exist; `line` is the hunk's first line after the edit, null
/// when the adapter did not say.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ToolCallDiffInfoResponse {
    pub path: String,
    pub old_text: Option<String>,
    pub new_text: String,
    pub line: Option<u32>,
}

impl From<ToolCallDiff> for ToolCallDiffInfoResponse {
    fn from(diff: ToolCallDiff) -> Self {
        Self {
            path: diff.path,
            old_text: diff.old_text,
            new_text: diff.new_text,
            line: diff.line,
        }
    }
}

/// The public transcript shape. Database rows are not serializable: adding an
/// internal column must require an explicit decision here before it can cross
/// the IPC boundary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MessageInfoResponse {
    pub id: String,
    pub conversation_id: String,
    pub role: MessageRole,
    pub content: String,
    pub provider_id: Option<String>,
    pub model_id: Option<String>,
    pub input_tokens: Option<i32>,
    pub output_tokens: Option<i32>,
    pub tool_calls: Option<Vec<ToolCallInfoResponse>>,
    pub tool_call_id: Option<String>,
    pub sort_order: i32,
    pub created_at: i64,
    pub reasoning_content: Option<String>,
    pub rating: Option<MessageRating>,
    pub is_compact_summary: bool,
    pub sender_id: Option<i64>,
    pub parent_id: Option<String>,
    pub compact_anchor_id: Option<String>,
    pub source: Option<MessageSource>,
    pub turn_id: Option<String>,
    pub tool_outcome: Option<ToolOutcome>,
    pub cache_read_tokens: Option<i32>,
    pub cache_write_tokens: Option<i32>,
    pub provider_name: Option<String>,
    pub auto_review: Option<BTreeMap<String, AutoReviewVerdictInfoResponse>>,
    pub tool_diffs: Option<BTreeMap<String, Vec<ToolCallDiffInfoResponse>>>,
    pub context_items: Vec<MessageContextInfoResponse>,
    pub tool_media: Vec<ToolMediaResponse>,
    pub ttft_ms: Option<i64>,
    pub generation_ms: Option<i64>,
}

impl TryFrom<message_entity::Model> for MessageInfoResponse {
    type Error = String;

    fn try_from(row: message_entity::Model) -> Result<Self, Self::Error> {
        let role = db::models::message::MessageRole::parse(&row.role)?;
        match (role, row.tool_call_id.as_deref()) {
            (db::models::message::MessageRole::Tool, Some(call_id)) if !call_id.is_empty() => {}
            (db::models::message::MessageRole::Tool, _) => {
                return Err(format!("tool message {} is missing tool_call_id", row.id));
            }
            (_, Some(_)) => return Err(format!("non-tool message {} has a tool_call_id", row.id)),
            (_, None) => {}
        }
        for (field, value) in [
            ("input_tokens", row.input_tokens),
            ("output_tokens", row.output_tokens),
            ("cache_read_tokens", row.cache_read_tokens),
            ("cache_write_tokens", row.cache_write_tokens),
        ] {
            if value.is_some_and(|value| value < 0) {
                return Err(format!("message {} has negative {field}", row.id));
            }
        }
        for (field, value) in [("ttft_ms", row.ttft_ms), ("generation_ms", row.generation_ms)] {
            if value.is_some_and(|value| value < 0) {
                return Err(format!("message {} has negative {field}", row.id));
            }
        }
        if !matches!(row.rating, None | Some(-1 | 1)) {
            return Err(format!("message {} has invalid rating", row.id));
        }
        if row.rating.is_some() && role != db::models::message::MessageRole::Assistant {
            return Err(format!("non-assistant message {} has a rating", row.id));
        }
        let is_compact_summary = row.is_compact_summary.get();
        let stored_tool_calls = match role {
            db::models::message::MessageRole::Assistant => {
                parse_stored_tool_calls(row.schema_version, row.tool_calls.as_deref())
                    .map_err(|error| format!("message {} has invalid persisted tool_calls: {error}", row.id))?
            }
            _ if row.tool_calls.is_some() => {
                return Err(format!("non-assistant message {} has persisted tool_calls", row.id));
            }
            _ => Vec::new(),
        };
        let auto_review = row
            .auto_review
            .as_deref()
            .map(|raw| {
                serde_json::from_str::<BTreeMap<String, CoreAutoReviewVerdict>>(raw)
                    .map(|verdicts| {
                        verdicts
                            .into_iter()
                            .map(|(call_id, verdict)| (call_id, verdict.into()))
                            .collect::<BTreeMap<_, _>>()
                    })
                    .map_err(|error| format!("message {} has invalid persisted auto_review: {error}", row.id))
            })
            .transpose()?;
        if auto_review.is_some() && role != db::models::message::MessageRole::Assistant {
            return Err(format!("non-assistant message {} has auto_review metadata", row.id));
        }
        let auto_review = auto_review.map(|mut verdicts| {
            let call_ids = stored_tool_calls
                .iter()
                .map(|call| call.id.as_str())
                .collect::<BTreeSet<_>>();
            verdicts.retain(|call_id, _| !call_id.is_empty() && call_ids.contains(call_id.as_str()));
            verdicts
        });
        let tool_diffs = row
            .tool_diffs
            .as_deref()
            .map(|raw| {
                serde_json::from_str::<BTreeMap<String, Vec<ToolCallDiff>>>(raw)
                    .map_err(|error| format!("message {} has invalid persisted tool_diffs: {error}", row.id))
            })
            .transpose()?;
        if tool_diffs.is_some() && role != db::models::message::MessageRole::Assistant {
            return Err(format!("non-assistant message {} has tool_diffs", row.id));
        }
        let tool_diffs = tool_diffs.map(|diffs| {
            let call_ids = stored_tool_calls
                .iter()
                .map(|call| call.id.as_str())
                .collect::<BTreeSet<_>>();
            diffs
                .into_iter()
                .filter(|(call_id, _)| !call_id.is_empty() && call_ids.contains(call_id.as_str()))
                .map(|(call_id, hunks)| (call_id, hunks.into_iter().map(Into::into).collect::<Vec<_>>()))
                .collect::<BTreeMap<_, _>>()
        });
        let tool_calls = row
            .tool_calls
            .is_some()
            .then(|| stored_tool_calls.into_iter().map(Into::into).collect());
        let tool_outcome = row
            .tool_outcome
            .as_deref()
            .map(CoreToolOutcome::parse)
            .transpose()?
            .map(Into::into);
        if tool_outcome.is_some() && role != db::models::message::MessageRole::Tool {
            return Err(format!("non-tool message {} has a tool_outcome", row.id));
        }
        let source = match (role, row.source.as_deref()) {
            (_, None) | (db::models::message::MessageRole::Context, Some(_)) => None,
            (db::models::message::MessageRole::User, Some("voice")) => Some(MessageSource::Voice),
            (db::models::message::MessageRole::User, Some("shell")) => Some(MessageSource::Shell),
            (_, Some(source)) => return Err(format!("message {} has invalid public source {source:?}", row.id)),
        };
        let (content, tool_media) = match role {
            db::models::message::MessageRole::Context => (String::new(), Vec::new()),
            db::models::message::MessageRole::Tool => {
                let view = tool_media::view(&row.content, row.schema_version)
                    .map_err(|error| format!("tool message {}: {error}", row.id))?;
                (view.text, view.media)
            }
            _ => (row.content, Vec::new()),
        };
        Ok(Self {
            id: row.id,
            conversation_id: row.conversation_id,
            role: role.into(),
            content,
            provider_id: row.provider_id,
            model_id: row.model_id,
            input_tokens: row.input_tokens,
            output_tokens: row.output_tokens,
            tool_calls,
            tool_call_id: row.tool_call_id,
            sort_order: row.sort_order,
            created_at: row.created_at,
            reasoning_content: row.reasoning_content,
            rating: row.rating.map(MessageRating::try_from).transpose()?,
            is_compact_summary,
            sender_id: row.sender_id,
            parent_id: row.parent_id,
            compact_anchor_id: row.compact_anchor_id,
            source,
            turn_id: row.turn_id,
            tool_outcome,
            cache_read_tokens: row.cache_read_tokens,
            cache_write_tokens: row.cache_write_tokens,
            provider_name: row.provider_name,
            auto_review,
            tool_diffs,
            context_items: Vec::new(),
            tool_media,
            ttft_ms: row.ttft_ms,
            generation_ms: row.generation_ms,
        })
    }
}

impl MessageInfoResponse {
    pub fn with_context_items(mut self, items: Vec<db::entity::message_context_item::Model>) -> Result<Self, String> {
        if !items.is_empty() && self.role != MessageRole::User {
            return Err(format!("non-user message {} has context items", self.id));
        }
        self.context_items = items
            .into_iter()
            .enumerate()
            .map(|(position, item)| {
                if item.message_id != self.id {
                    return Err(format!(
                        "message context item {} belongs to {}, not {}",
                        item.id, item.message_id, self.id
                    ));
                }
                if item.position != position as i32 {
                    return Err(format!(
                        "message context item {} has non-contiguous position {}",
                        item.id, item.position
                    ));
                }
                item.try_into()
            })
            .collect::<Result<_, _>>()?;
        Ok(self)
    }
}

pub type MessageListResponse = Vec<MessageInfoResponse>;
pub type BranchPointListResponse = Vec<BranchPointInfoResponse>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BranchPointInfoResponse {
    pub message_id: String,
    pub index: usize,
    pub total: usize,
    pub sibling_ids: Vec<String>,
}

impl From<db::sea::ops::message::BranchPoint> for BranchPointInfoResponse {
    fn from(point: db::sea::ops::message::BranchPoint) -> Self {
        Self {
            message_id: point.message_id,
            index: point.index,
            total: point.total,
            sibling_ids: point.sibling_ids,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MessageTreeResponse {
    pub messages: MessageListResponse,
    pub head_message_id: Option<String>,
    pub branches: BranchPointListResponse,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MessageContextContentResponse {
    pub descriptor: MessageContextInfoResponse,
    pub content: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MessageContextReadRequest {
    pub conversation_id: String,
    pub item_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConversationSnapshotRequest {
    pub conversation_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MessageBranchSwitchRequest {
    pub conversation_id: String,
    pub message_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MessageDeleteRequest {
    pub conversation_id: String,
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MessageRatingUpdateRequest {
    pub id: String,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub rating: Option<MessageRating>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConversationExportFormat {
    Sft,
    Dpo,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConversationExportRequest {
    pub conversation_id: String,
    pub format: ConversationExportFormat,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub output_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConversationExportResponse {
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MessageMediaExportRequest {
    pub conversation_id: String,
    pub uri: String,
    pub output_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum MessageFileUploadSource {
    Path { file_path: String },
    Bytes { file_name: String, data_base64: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MessageFileUploadRequest {
    pub conversation_id: String,
    pub source: MessageFileUploadSource,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalImagePreviewRequest {
    pub file_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LocalImagePreviewResponse {
    pub mime_type: String,
    pub data_base64: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnStatus {
    Running,
    WaitingReview,
    Done,
    Cancelled,
    Failed,
    Interrupted,
}

impl TurnStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::WaitingReview => "waiting_review",
            Self::Done => "done",
            Self::Cancelled => "cancelled",
            Self::Failed => "failed",
            Self::Interrupted => "interrupted",
        }
    }
}

impl From<CoreTurnStatus> for TurnStatus {
    fn from(status: CoreTurnStatus) -> Self {
        match status {
            CoreTurnStatus::Running => Self::Running,
            CoreTurnStatus::WaitingReview => Self::WaitingReview,
            CoreTurnStatus::Done => Self::Done,
            CoreTurnStatus::Cancelled => Self::Cancelled,
            CoreTurnStatus::Failed => Self::Failed,
            CoreTurnStatus::Interrupted => Self::Interrupted,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcpNoticeCategory {
    Connection,
    Access,
    Limit,
    Request,
    Service,
    Unknown,
}

impl From<CoreAcpNoticeCategory> for AcpNoticeCategory {
    fn from(category: CoreAcpNoticeCategory) -> Self {
        match category {
            CoreAcpNoticeCategory::Connection => Self::Connection,
            CoreAcpNoticeCategory::Access => Self::Access,
            CoreAcpNoticeCategory::Limit => Self::Limit,
            CoreAcpNoticeCategory::Request => Self::Request,
            CoreAcpNoticeCategory::Service => Self::Service,
            CoreAcpNoticeCategory::Unknown => Self::Unknown,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcpNoticeSeverity {
    Warning,
    Error,
}

impl From<CoreAcpNoticeSeverity> for AcpNoticeSeverity {
    fn from(severity: CoreAcpNoticeSeverity) -> Self {
        match severity {
            CoreAcpNoticeSeverity::Warning => Self::Warning,
            CoreAcpNoticeSeverity::Error => Self::Error,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcpNoticeAction {
    Retry,
    Login,
    NewSession,
}

impl From<CoreAcpNoticeAction> for AcpNoticeAction {
    fn from(action: CoreAcpNoticeAction) -> Self {
        match action {
            CoreAcpNoticeAction::Retry => Self::Retry,
            CoreAcpNoticeAction::Login => Self::Login,
            CoreAcpNoticeAction::NewSession => Self::NewSession,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AcpSessionNoticeInfoResponse {
    pub id: String,
    pub conversation_id: String,
    pub turn_id: Option<String>,
    pub notice_id: String,
    pub revision: u32,
    pub category: AcpNoticeCategory,
    pub severity: AcpNoticeSeverity,
    pub title: String,
    pub details: Option<String>,
    pub reason: Option<String>,
    pub actions: Vec<AcpNoticeAction>,
    pub created_at: i64,
    pub updated_at: i64,
}

impl TryFrom<db::entity::acp_session_notice::Model> for AcpSessionNoticeInfoResponse {
    type Error = String;

    fn try_from(row: db::entity::acp_session_notice::Model) -> Result<Self, String> {
        let event = AcpSessionNoticeEvent::try_from(row)?;
        Ok(Self {
            id: event.id,
            conversation_id: event.conversation_id,
            turn_id: event.turn_id,
            notice_id: event.notice_id,
            revision: event.revision,
            category: event.category.into(),
            severity: event.severity.into(),
            title: event.title,
            details: event.details,
            reason: event.reason,
            actions: event.actions.into_iter().map(Into::into).collect(),
            created_at: event.created_at,
            updated_at: event.updated_at,
        })
    }
}

pub type AcpSessionNoticeListResponse = Vec<AcpSessionNoticeInfoResponse>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnPhase {
    Streaming,
    AwaitingApproval,
    RunningTool,
    Compacting,
}

impl From<CoreTurnPhase> for TurnPhase {
    fn from(phase: CoreTurnPhase) -> Self {
        match phase {
            CoreTurnPhase::Streaming => Self::Streaming,
            CoreTurnPhase::AwaitingApproval => Self::AwaitingApproval,
            CoreTurnPhase::RunningTool => Self::RunningTool,
            CoreTurnPhase::Compacting => Self::Compacting,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnPricingStatus {
    Exact,
    Estimated,
    LowerBound,
    Subscription,
    External,
    Unavailable,
}

impl From<db::sea::ops::usage::TurnPricingStatus> for TurnPricingStatus {
    fn from(status: db::sea::ops::usage::TurnPricingStatus) -> Self {
        match status {
            db::sea::ops::usage::TurnPricingStatus::Exact => Self::Exact,
            db::sea::ops::usage::TurnPricingStatus::Estimated => Self::Estimated,
            db::sea::ops::usage::TurnPricingStatus::LowerBound => Self::LowerBound,
            db::sea::ops::usage::TurnPricingStatus::Subscription => Self::Subscription,
            db::sea::ops::usage::TurnPricingStatus::External => Self::External,
            db::sea::ops::usage::TurnPricingStatus::Unavailable => Self::Unavailable,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TurnUsageInfoResponse {
    pub messages: i64,
    pub missing_token_usage_messages: i64,
    pub incomplete_token_usage_messages: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub server_tool_calls: i64,
    pub input_cost: Option<Decimal>,
    pub output_cost: Option<Decimal>,
    pub cache_cost: Option<Decimal>,
    pub tool_cost: Option<Decimal>,
    pub total_cost: Option<Decimal>,
    pub unpriced_token_messages: i64,
    pub unpriced_input_messages: i64,
    pub unpriced_output_messages: i64,
    pub unpriced_cache_messages: i64,
    pub unpriced_tool_messages: i64,
    pub estimated_token_messages: i64,
    pub estimated_tool_messages: i64,
    pub estimated_messages: i64,
    pub unpriced_messages: i64,
    pub metered_messages: i64,
    pub subscription_messages: i64,
    pub external_messages: i64,
    pub pricing_status: TurnPricingStatus,
}

impl From<db::sea::ops::usage::TurnUsageSummary> for TurnUsageInfoResponse {
    fn from(usage: db::sea::ops::usage::TurnUsageSummary) -> Self {
        Self {
            messages: usage.messages,
            missing_token_usage_messages: usage.missing_token_usage_messages,
            incomplete_token_usage_messages: usage.incomplete_token_usage_messages,
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            cache_read_tokens: usage.cache_read_tokens,
            cache_write_tokens: usage.cache_write_tokens,
            server_tool_calls: usage.server_tool_calls,
            input_cost: usage.input_cost,
            output_cost: usage.output_cost,
            cache_cost: usage.cache_cost,
            tool_cost: usage.tool_cost,
            total_cost: usage.total_cost,
            unpriced_token_messages: usage.unpriced_token_messages,
            unpriced_input_messages: usage.unpriced_input_messages,
            unpriced_output_messages: usage.unpriced_output_messages,
            unpriced_cache_messages: usage.unpriced_cache_messages,
            unpriced_tool_messages: usage.unpriced_tool_messages,
            estimated_token_messages: usage.estimated_token_messages,
            estimated_tool_messages: usage.estimated_tool_messages,
            estimated_messages: usage.estimated_messages,
            unpriced_messages: usage.unpriced_messages,
            metered_messages: usage.metered_messages,
            subscription_messages: usage.subscription_messages,
            external_messages: usage.external_messages,
            pricing_status: usage.pricing_status.into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubAgentKind {
    Explore,
    Agent,
}

impl From<CoreSubAgentKind> for SubAgentKind {
    fn from(kind: CoreSubAgentKind) -> Self {
        match kind {
            CoreSubAgentKind::Explore => Self::Explore,
            CoreSubAgentKind::Agent => Self::Agent,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TurnInfoResponse {
    pub id: String,
    pub status: TurnStatus,
    pub phase: Option<TurnPhase>,
    pub phase_tool: Option<String>,
    pub error: Option<String>,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub usage: Option<TurnUsageInfoResponse>,
    pub trigger: TurnTrigger,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SubAgentRunInfoResponse {
    pub conversation_id: String,
    pub spawned_by_message_id: Option<String>,
    pub spawned_by_call_id: Option<String>,
    pub spawned_turn_id: Option<String>,
    pub agent_kind: SubAgentKind,
    pub title: Option<String>,
    pub steps: i64,
    pub status: Option<TurnStatus>,
}

pub type TurnListResponse = Vec<TurnInfoResponse>;
pub type SubAgentRunListResponse = Vec<SubAgentRunInfoResponse>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::types::SqlBool;
    use serde_json::json;

    #[test]
    fn tool_call_info_response_renames_kind_to_type_wire_key() {
        let info = ToolCallInfoResponse {
            id: "call-1".into(),
            kind: ToolCallKind::Function,
            function: ToolCallFunctionResponse {
                name: "read_file".into(),
                arguments: "{}".into(),
            },
        };
        let encoded = serde_json::to_value(&info).unwrap();
        assert_eq!(
            encoded,
            json!({
                "id": "call-1",
                "type": "function",
                "function": { "name": "read_file", "arguments": "{}" }
            })
        );
        assert!(encoded.get("kind").is_none());
    }

    #[test]
    fn message_rating_is_a_closed_integer_enum_and_request_requires_explicit_null() {
        assert_eq!(serde_json::to_value(MessageRating::Negative).unwrap(), json!(-1));
        assert_eq!(serde_json::to_value(MessageRating::Positive).unwrap(), json!(1));
        assert_eq!(
            serde_json::from_value::<MessageRating>(json!(-1)).unwrap(),
            MessageRating::Negative
        );
        assert_eq!(
            serde_json::from_value::<MessageRating>(json!(1)).unwrap(),
            MessageRating::Positive
        );

        for invalid in [json!(0), json!(2), json!(-2), json!("1"), json!("-1"), json!(true)] {
            assert!(
                serde_json::from_value::<MessageRating>(invalid.clone()).is_err(),
                "invalid rating {invalid} must be rejected"
            );
        }

        let clear: MessageRatingUpdateRequest = serde_json::from_value(json!({
            "id": "msg-1",
            "rating": null
        }))
        .unwrap();
        assert_eq!(clear.rating, None);

        let up: MessageRatingUpdateRequest = serde_json::from_value(json!({
            "id": "msg-1",
            "rating": 1
        }))
        .unwrap();
        assert_eq!(up.rating, Some(MessageRating::Positive));

        assert!(serde_json::from_value::<MessageRatingUpdateRequest>(json!({ "id": "msg-1" })).is_err());
        assert!(
            serde_json::from_value::<MessageRatingUpdateRequest>(json!({
                "id": "msg-1",
                "rating": 1,
                "extra": true
            }))
            .is_err()
        );
    }

    #[test]
    fn upload_file_response_and_source_encode_and_decode_tagged_variants() {
        let img = UploadFileResponse::from_stored("file:///a.png".into(), "image/png".into(), "a.png".into());
        assert_eq!(
            serde_json::to_value(img).unwrap(),
            json!({ "type": "image_url", "image_url": { "url": "file:///a.png" } })
        );

        let doc = UploadFileResponse::from_stored("file:///a.pdf".into(), "application/pdf".into(), "a.pdf".into());
        assert_eq!(
            serde_json::to_value(doc).unwrap(),
            json!({
                "type": "file",
                "file": { "url": "file:///a.pdf", "mime_type": "application/pdf", "name": "a.pdf" }
            })
        );

        let path_req: MessageFileUploadRequest = serde_json::from_value(json!({
            "conversation_id": "conv-1",
            "source": { "kind": "path", "file_path": "/tmp/a.png" }
        }))
        .unwrap();
        assert_eq!(
            path_req.source,
            MessageFileUploadSource::Path {
                file_path: "/tmp/a.png".into()
            }
        );

        let bytes_req: MessageFileUploadRequest = serde_json::from_value(json!({
            "conversation_id": "conv-1",
            "source": { "kind": "bytes", "file_name": "a.txt", "data_base64": "aGk=" }
        }))
        .unwrap();
        assert_eq!(
            bytes_req.source,
            MessageFileUploadSource::Bytes {
                file_name: "a.txt".into(),
                data_base64: "aGk=".into()
            }
        );

        assert!(
            serde_json::from_value::<MessageFileUploadRequest>(json!({
                "conversation_id": "conv-1",
                "source": { "kind": "path", "file_path": "/tmp/a.png", "extra": true }
            }))
            .is_err()
        );
    }

    #[test]
    fn conversation_export_request_requires_explicit_output_path_and_closed_format() {
        let valid = json!({
            "conversation_id": "conv-1",
            "format": "sft",
            "output_path": null
        });
        assert!(serde_json::from_value::<ConversationExportRequest>(valid).is_ok());
        assert!(
            serde_json::from_value::<ConversationExportRequest>(json!({
                "conversation_id": "conv-1",
                "format": "sft"
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<ConversationExportRequest>(json!({
                "conversation_id": "conv-1",
                "format": "csv",
                "output_path": null
            }))
            .is_err()
        );
    }

    #[test]
    fn message_info_response_redacts_context_body_and_enforces_row_invariants() {
        let base = message_entity::Model {
            id: "msg-1".into(),
            conversation_id: "conv-1".into(),
            role: "context".into(),
            content: "<owner_notes>private</owner_notes>".into(),
            provider_id: None,
            model_id: None,
            input_tokens: None,
            output_tokens: None,
            tool_calls: None,
            tool_call_id: None,
            sort_order: 0,
            created_at: 1,
            reasoning_content: None,
            rating: None,
            is_compact_summary: SqlBool::FALSE,
            sender_id: None,
            parent_id: None,
            compact_anchor_id: None,
            source: Some("memory".into()),
            turn_id: None,
            tool_outcome: None,
            cache_read_tokens: None,
            cache_write_tokens: None,
            cache_write_1h_tokens: None,
            provider_name: None,
            provider_state: None,
            schema_version: 1,
            auto_review: None,
            server_tool_calls: None,
            tool_diffs: None,
            response_model_id: None,
            ttft_ms: None,
            generation_ms: None,
        };
        let redacted = MessageInfoResponse::try_from(base.clone()).unwrap();
        assert_eq!(redacted.role, MessageRole::Context);
        assert_eq!(redacted.content, "");
        assert_eq!(redacted.source, None);

        let mut bad_rating = base;
        bad_rating.role = "assistant".into();
        bad_rating.source = None;
        bad_rating.rating = Some(99);
        assert!(MessageInfoResponse::try_from(bad_rating).is_err());
    }
}
