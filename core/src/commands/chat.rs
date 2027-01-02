//! Shared chat turn cancellation command and pure turn-selection helpers.
//!
//! `start_chat`, `run_turn`, and `chat_inner` remain in the desktop shell until
//! milestone `1.5` (`runners::desktop`).

use crate::commands::CommandCtx;
use crate::db::entity::message as message_entity;
use crate::ipc::RequiredNullable;
use crate::ipc::chat::ChatStopRequest;
use crate::turn::TurnOrigin;

/// Cancel a running turn on `conversation_id` (optionally scoped to `turn_id`).
pub fn stop_chat(ctx: &CommandCtx, request: ChatStopRequest) -> Result<(), String> {
    let ChatStopRequest {
        conversation_id,
        turn_id: RequiredNullable(turn_id),
    } = request;
    let cancelled = ctx.turns.cancel(&conversation_id, turn_id.as_deref());
    if !cancelled {
        tracing::debug!(
            conversation_id = %conversation_id,
            turn_id = ?turn_id,
            "stop asked for a turn that is no longer running"
        );
    }
    Ok(())
}

/// Resolve an explicit turn setting against the conversation's default.
/// Plan-review continuations preserve explicit `None` rather than re-inheriting.
pub fn select_turn_setting<T>(origin: TurnOrigin, explicit: Option<T>, conversation_default: Option<T>) -> Option<T> {
    if origin == TurnOrigin::PlanReview {
        explicit
    } else {
        explicit.or(conversation_default)
    }
}

/// Whether `do_compact` has at least two non-context rows to split.
pub fn compaction_can_split(path: &[message_entity::Model]) -> bool {
    path.iter().filter(|m| m.role != "context").count() >= 2
}

/// Return the `(provider_id, model_id)` of the most recent assistant message on
/// the active path, used by backend-initiated turns without an explicit override.
pub fn last_path_assistant_model(path: &[message_entity::Model]) -> Option<(String, String)> {
    path.iter().rev().find_map(|m| {
        if m.role != "assistant" {
            return None;
        }
        match (m.provider_id.as_deref(), m.model_id.as_deref()) {
            (Some(pid), Some(mid)) if !pid.is_empty() && !mid.is_empty() => Some((pid.to_string(), mid.to_string())),
            _ => None,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::CommandCapabilities;
    use crate::db::sea::ops::message as message_ops;
    use crate::services::bare_services;

    #[test]
    fn helpers_preserve_plan_review_and_compaction_semantics() {
        assert_eq!(select_turn_setting(TurnOrigin::PlanReview, None, Some("m1")), None);
        assert_eq!(select_turn_setting(TurnOrigin::Desktop, None, Some("m1")), Some("m1"));

        let row = |id: &str, role: &str| message_ops::new_row(id, "c1", role, "x", 1);
        assert!(compaction_can_split(&[
            row("u", "user"),
            row("k", "context"),
            row("a", "assistant"),
        ]));
        assert!(!compaction_can_split(&[
            row("u", "user"),
            row("k", "context"),
            row("m", "context"),
        ]));

        let mut a1 = row("a1", "assistant");
        a1.provider_id = Some("p1".into());
        a1.model_id = Some("m1".into());
        assert_eq!(
            last_path_assistant_model(&[row("u", "user"), a1]),
            Some(("p1".into(), "m1".into()))
        );
    }

    #[tokio::test]
    async fn stop_chat_cancels_running_turn_and_tolerates_idle_conversation() {
        let tmp = tempfile::tempdir().unwrap();
        let services = bare_services(tmp.path()).await;
        let ctx = services.command_ctx(CommandCapabilities::server_member());

        stop_chat(
            &ctx,
            ChatStopRequest {
                conversation_id: "idle-conv".into(),
                turn_id: RequiredNullable(None),
            },
        )
        .unwrap();

        let lease = services
            .turns
            .clone()
            .try_acquire_turn("c1", crate::turn::TurnOrigin::Desktop)
            .unwrap();
        let turn_id = lease.turn_id().to_string();
        assert!(!lease.cancel_token().is_cancelled());
        stop_chat(
            &ctx,
            ChatStopRequest {
                conversation_id: "c1".into(),
                turn_id: RequiredNullable(Some(turn_id)),
            },
        )
        .unwrap();
        assert!(lease.cancel_token().is_cancelled());
    }
}
