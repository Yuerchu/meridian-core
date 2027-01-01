//! Shared IPC contracts for tool approval decisions and pending approval queues.

use serde::{Deserialize, Serialize};

use crate::agent::engine::ApprovalDecision;
use crate::events::{AcpApprovalEscalation, ApprovalRetry};
use crate::ipc::RequiredNullable;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ApprovalDecisionInput {
    /// Empty struct variant (not a unit variant) so `serde(deny_unknown_fields)`
    /// actually rejects extraneous keys beside `"kind": "approve"`.
    Approve {},
    Deny {
        reason: RequiredNullable<String>,
    },
    Respond {
        response: String,
    },
}

impl From<ApprovalDecisionInput> for ApprovalDecision {
    fn from(decision: ApprovalDecisionInput) -> Self {
        match decision {
            ApprovalDecisionInput::Approve {} => Self::Approved,
            ApprovalDecisionInput::Deny {
                reason: RequiredNullable(reason),
            } => Self::Denied(reason),
            ApprovalDecisionInput::Respond { response } => Self::Response(response),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalDecisionRequest {
    pub approval_id: String,
    pub decision: ApprovalDecisionInput,
}

/// Enough to redraw a card that is still waiting for an answer.
///
/// Nullable fields remain present as `null`; the card distinguishes states by
/// their values, never by accepting an incomplete response shape.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PendingApprovalInfoResponse {
    pub approval_id: String,
    /// Which conversation this view belongs to. Redundant when the caller asked
    /// for one conversation by name, and the whole point when it asked for all
    /// of them: a queue drawn outside any transcript has nothing else to say
    /// where a question came from.
    pub conversation_id: String,
    /// The row the card hangs off *in the conversation that asked for this
    /// list*. For a delegated run the parent sees its own `run_agent` row and
    /// the sub-agent sees the row the call is actually on.
    pub assistant_message_id: String,
    pub provider_call_id: String,
    pub tool_name: String,
    /// What the call was made with. Sent even though an ordinary card could
    /// read it off the transcript, because a bubbled one cannot: that row is in
    /// another conversation.
    pub arguments: String,
    /// Set when this asks to run an already-asked call outside the sandbox:
    /// the same value the announcing event carried.
    pub retry: Option<ApprovalRetry>,
    /// Escalation context from a hosted ACP agent's automatic reviewer.
    pub acp_escalation: Option<AcpApprovalEscalation>,
    /// When the question was registered, in Unix milliseconds — the same
    /// value its announcing event carried, so a queue rebuilt from this list
    /// says when each question was asked instead of saying nothing.
    pub asked_at: i64,
    /// This approval belongs to a delegated run and is being shown where it is
    /// *happening*, not where it can be answered. The card draws itself without
    /// buttons.
    pub bubbled: bool,
    /// Which `run_agent` call to hang the card under. Non-null only in the
    /// parent's view, which is the only place it means anything.
    pub parent_call_id: Option<String>,
    /// Where the delegated run can be watched.
    pub sub_conversation_id: Option<String>,
}

pub type PendingApprovalListResponse = Vec<PendingApprovalInfoResponse>;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn approval_decision_request_enforces_tagged_variants_and_strict_fields() {
        let approve: ApprovalDecisionRequest = serde_json::from_value(json!({
            "approval_id": "apr-1",
            "decision": { "kind": "approve" }
        }))
        .unwrap();
        assert_eq!(approve.decision, ApprovalDecisionInput::Approve {});
        assert!(matches!(
            ApprovalDecision::from(approve.decision),
            ApprovalDecision::Approved
        ));

        let deny_null: ApprovalDecisionRequest = serde_json::from_value(json!({
            "approval_id": "apr-1",
            "decision": { "kind": "deny", "reason": null }
        }))
        .unwrap();
        assert!(matches!(
            ApprovalDecision::from(deny_null.decision),
            ApprovalDecision::Denied(None)
        ));

        let deny_reason: ApprovalDecisionRequest = serde_json::from_value(json!({
            "approval_id": "apr-1",
            "decision": { "kind": "deny", "reason": "not now" }
        }))
        .unwrap();
        assert!(matches!(
            ApprovalDecision::from(deny_reason.decision),
            ApprovalDecision::Denied(Some(ref r)) if r == "not now"
        ));

        let respond: ApprovalDecisionRequest = serde_json::from_value(json!({
            "approval_id": "apr-1",
            "decision": { "kind": "respond", "response": "{\"choice\":\"A\"}" }
        }))
        .unwrap();
        assert!(matches!(
            ApprovalDecision::from(respond.decision),
            ApprovalDecision::Response(ref s) if s == "{\"choice\":\"A\"}"
        ));

        // Omitting `reason` on deny must fail (`RequiredNullable`).
        assert!(
            serde_json::from_value::<ApprovalDecisionRequest>(json!({
                "approval_id": "apr-1",
                "decision": { "kind": "deny" }
            }))
            .is_err()
        );
        // Unknown fields on outer struct or inner variant must fail.
        assert!(
            serde_json::from_value::<ApprovalDecisionRequest>(json!({
                "approval_id": "apr-1",
                "decision": { "kind": "approve", "extra": true }
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<ApprovalDecisionRequest>(json!({
                "approval_id": "apr-1",
                "decision": { "kind": "approve" },
                "extra": true
            }))
            .is_err()
        );
    }

    #[test]
    fn pending_approval_info_response_always_serializes_nullable_keys() {
        let info = PendingApprovalInfoResponse {
            approval_id: "apr-1".into(),
            conversation_id: "conv-1".into(),
            assistant_message_id: "msg-1".into(),
            provider_call_id: "call-1".into(),
            tool_name: "run_command".into(),
            arguments: "{}".into(),
            retry: None,
            acp_escalation: None,
            asked_at: 1_700_000_000_000,
            bubbled: false,
            parent_call_id: None,
            sub_conversation_id: None,
        };
        let encoded = serde_json::to_value(info).unwrap();
        for key in ["retry", "acp_escalation", "parent_call_id", "sub_conversation_id"] {
            assert!(
                encoded.as_object().unwrap().get(key).is_some_and(|v| v.is_null()),
                "nullable key `{key}` must be serialized as explicit null"
            );
        }
    }
}
