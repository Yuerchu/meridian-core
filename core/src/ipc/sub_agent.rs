//! Shared IPC contracts for steering active sub-agent runs.

use serde::Deserialize;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConversationSteerRequest {
    pub conversation_id: String,
    pub text: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn conversation_steer_request_is_strict() {
        let valid = json!({
            "conversation_id": "conversation-1",
            "text": "check the failing test"
        });
        let parsed: ConversationSteerRequest = serde_json::from_value(valid.clone()).unwrap();
        assert_eq!(parsed.conversation_id, "conversation-1");
        assert_eq!(parsed.text, "check the failing test");

        let mut extra = valid;
        extra["urgent"] = json!(true);
        assert!(serde_json::from_value::<ConversationSteerRequest>(extra).is_err());
    }
}
