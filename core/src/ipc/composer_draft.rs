//! Shared IPC contracts for unsent composer drafts.

use serde::{Deserialize, Serialize};

use crate::ipc::RequiredNullable;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComposerDraftReadRequest {
    /// `null` is the welcome composer, which has no conversation yet.
    pub conversation_id: RequiredNullable<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComposerDraftAttachmentRequest {
    /// Absolute, on this host. Anything else could not be opened again.
    pub path: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComposerDraftUpsertRequest {
    pub conversation_id: RequiredNullable<String>,
    pub body: String,
    pub attachments: Vec<ComposerDraftAttachmentRequest>,
    pub conversation_refs: Vec<String>,
    /// Chosen by the writer, strictly increasing per composer.
    pub revision: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComposerDraftDeleteRequest {
    pub conversation_id: RequiredNullable<String>,
    pub revision: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ComposerDraftAttachmentInfoResponse {
    pub path: String,
    pub name: String,
    /// Whether a file is still there. A draft outlives what it attached, and
    /// the composer marks a missing one rather than dropping it unannounced.
    pub exists: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ComposerDraftConversationRefInfoResponse {
    pub id: String,
    /// Today's title, read now rather than stored with the draft.
    pub title: Option<String>,
    /// `false` once the referenced conversation has been deleted.
    pub exists: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ComposerDraftInfoResponse {
    pub conversation_id: Option<String>,
    pub body: String,
    pub attachments: Vec<ComposerDraftAttachmentInfoResponse>,
    pub conversation_refs: Vec<ComposerDraftConversationRefInfoResponse>,
    pub revision: i64,
    pub updated_at: i64,
}

/// What a guarded write did. `revision` is what is stored now: the one that
/// was asked for when `applied`, the newer one that won otherwise.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ComposerDraftWriteResponse {
    pub applied: bool,
    pub revision: i64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn composer_draft_requests_require_explicit_conversation_id_and_reject_unknown_fields() {
        let valid = json!({
            "conversation_id": null,
            "body": "draft",
            "attachments": [],
            "conversation_refs": [],
            "revision": 1
        });
        assert!(serde_json::from_value::<ComposerDraftUpsertRequest>(valid.clone()).is_ok());

        let mut omitted = valid.clone();
        omitted.as_object_mut().unwrap().remove("conversation_id");
        assert!(serde_json::from_value::<ComposerDraftUpsertRequest>(omitted).is_err());

        let mut extra = valid;
        extra["extra"] = json!(true);
        assert!(serde_json::from_value::<ComposerDraftUpsertRequest>(extra).is_err());
    }
}
