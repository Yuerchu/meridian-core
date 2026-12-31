//! Shared IPC contracts for starting and stopping chat turns.

use serde::Deserialize;

use crate::agent::modes::ChatMode;
use crate::ipc::RequiredNullable;
use crate::provider::capabilities::StoredThinkingLevel;
use crate::workspace::reference::WorkspaceReferenceRequest;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatStartRequest {
    pub conversation_id: String,
    pub message: RequiredNullable<String>,
    pub turn_id: RequiredNullable<String>,
    pub replaces: RequiredNullable<String>,
    pub model_override: RequiredNullable<String>,
    pub provider_override: RequiredNullable<String>,
    pub thinking_level: RequiredNullable<StoredThinkingLevel>,
    pub assistant_id: RequiredNullable<String>,
    pub fast: RequiredNullable<bool>,
    pub mode: RequiredNullable<ChatMode>,
    pub voice: RequiredNullable<bool>,
    pub context_refs: RequiredNullable<Vec<WorkspaceReferenceRequest>>,
    /// Conversations the user dragged into the composer, as bare ids.
    pub conversation_refs: RequiredNullable<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatStopRequest {
    pub conversation_id: String,
    pub turn_id: RequiredNullable<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn chat_stop_request_requires_explicit_turn_id_and_rejects_unknown_fields() {
        let valid = json!({
            "conversation_id": "conv-1",
            "turn_id": null
        });
        assert!(serde_json::from_value::<ChatStopRequest>(valid.clone()).is_ok());

        let mut omitted = valid.clone();
        omitted.as_object_mut().unwrap().remove("turn_id");
        assert!(serde_json::from_value::<ChatStopRequest>(omitted).is_err());

        let mut extra = valid;
        extra["extra"] = json!(1);
        assert!(serde_json::from_value::<ChatStopRequest>(extra).is_err());
    }
}
