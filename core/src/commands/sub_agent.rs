//! Shared delegated sub-agent steering command.

use crate::commands::CommandCtx;
use crate::ipc::sub_agent::ConversationSteerRequest;
use crate::state::Accept;

/// Deliver a live steering message to a running sub-agent's inbox.
///
/// Not a turn: starts nothing, takes no lease, and writes no database row.
pub fn send_conversation_steer(ctx: &CommandCtx, request: ConversationSteerRequest) -> Result<(), String> {
    let ConversationSteerRequest { conversation_id, text } = request;
    if text.trim().is_empty() {
        return Err("There is nothing to send.".to_string());
    }
    match ctx.sub_agent_inboxes.append(&conversation_id, text) {
        Accept::Queued => Ok(()),
        Accept::Closed(_) => Err("This run has already finished, so it did not see that.".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::CommandCapabilities;
    use crate::services::bare_services;

    #[tokio::test]
    async fn steer_rejects_blank_and_closed_inboxes() {
        let tmp = tempfile::tempdir().unwrap();
        let services = bare_services(tmp.path()).await;
        let ctx = services.command_ctx(CommandCapabilities::server_member());

        assert!(
            send_conversation_steer(
                &ctx,
                ConversationSteerRequest {
                    conversation_id: "c1".into(),
                    text: "   ".into(),
                }
            )
            .is_err()
        );
        assert!(
            send_conversation_steer(
                &ctx,
                ConversationSteerRequest {
                    conversation_id: "missing".into(),
                    text: "hello".into(),
                }
            )
            .is_err()
        );
    }
}
