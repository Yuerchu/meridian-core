//! Shared IPC contracts for conversation prompt queues.

use serde::{Deserialize, Serialize};

use crate::db::entity::queued_prompt;
use crate::ipc::RequiredNullable;
use crate::workspace::reference::WorkspaceReferenceRequest;

pub use crate::db::models::queue::Delivery as QueueDelivery;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueuedPromptListRequest {
    pub conversation_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueuedPromptCreateRequest {
    pub conversation_id: String,
    pub content: String,
    pub delivery: QueueDelivery,
    pub context_refs: RequiredNullable<Vec<WorkspaceReferenceRequest>>,
    /// Conversations dragged into the composer, frozen at enqueue time like
    /// the workspace references above.
    pub conversation_refs: RequiredNullable<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueuedPromptUpdateRequest {
    pub conversation_id: String,
    pub id: String,
    pub delivery: QueueDelivery,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueuedPromptDeleteRequest {
    pub conversation_id: String,
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueuedPromptReorderRequest {
    pub conversation_id: String,
    pub ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueuedPromptReleaseRequest {
    pub conversation_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QueuedPromptInfoResponse {
    pub id: String,
    pub conversation_id: String,
    pub content: String,
    pub delivery: QueueDelivery,
    pub position: i32,
    pub created_at: i64,
    pub dispatched_at: Option<i64>,
    pub dispatched_turn_id: Option<String>,
    pub settled_at: Option<i64>,
    pub settled_message_id: Option<String>,
    pub held_at: Option<i64>,
    pub reported_at: Option<i64>,
}

impl From<queued_prompt::Model> for QueuedPromptInfoResponse {
    fn from(row: queued_prompt::Model) -> Self {
        Self {
            id: row.id,
            conversation_id: row.conversation_id,
            content: row.content,
            delivery: row.delivery,
            position: row.position,
            created_at: row.created_at,
            dispatched_at: row.dispatched_at,
            dispatched_turn_id: row.dispatched_turn_id,
            settled_at: row.settled_at,
            settled_message_id: row.settled_message_id,
            held_at: row.held_at,
            reported_at: row.reported_at,
        }
    }
}

pub type QueuedPromptListResponse = Vec<QueuedPromptInfoResponse>;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn queued_prompt_create_requires_nullable_refs_and_rejects_unknown_fields() {
        let valid = json!({
            "conversation_id": "conv-1",
            "content": "hello",
            "delivery": "follow_up",
            "context_refs": null,
            "conversation_refs": null
        });
        assert!(serde_json::from_value::<QueuedPromptCreateRequest>(valid.clone()).is_ok());

        let mut omitted = valid.clone();
        omitted.as_object_mut().unwrap().remove("context_refs");
        assert!(serde_json::from_value::<QueuedPromptCreateRequest>(omitted).is_err());

        let mut extra = valid;
        extra["extra"] = json!(1);
        assert!(serde_json::from_value::<QueuedPromptCreateRequest>(extra).is_err());
    }
}
