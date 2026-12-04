//! Built-in Kanban multi-agent collaboration tools (`board_request_review`,
//! `board_submit_review`, `board_list_peers`, `board_lock`).
//!
//! Exposed to both native Meridian turns and hosted ACP sessions (via
//! `acp/bridge.rs`) whenever the conversation belongs to a Kanban board card or
//! review track. Every call resolves its owning card/project from
//! `context.conversation_id` rather than trusting model-supplied IDs.

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::board_collab::{ReviewRequestInput, SharedBoardCoordinator};
use crate::board_locks::{AcquireOutcome, DEFAULT_LOCK_TTL_SECS, LockHolder};
use crate::db::entity::board_task_review::{BoardReviewKind, BoardReviewStatus};
use crate::db::sea::ops::{board_task, board_task_review as review_ops};

use super::spec::{Effect, ToolSpec};
use super::{Permission, Tool, ToolContext};

fn coordinator(
    shared: &SharedBoardCoordinator,
) -> Result<&std::sync::Arc<crate::board_collab::BoardCoordinator>, String> {
    shared
        .get()
        .ok_or_else(|| "Kanban board coordinator is not attached in this build".to_owned())
}

fn require_conversation_id(context: &ToolContext) -> Result<&str, String> {
    context
        .conversation_id
        .as_deref()
        .ok_or_else(|| "this tool requires an active conversation".to_owned())
}

// ======================================================== board_request_review

pub struct BoardRequestReviewTool {
    coord: SharedBoardCoordinator,
}

impl BoardRequestReviewTool {
    pub fn new(coord: SharedBoardCoordinator) -> Self {
        Self { coord }
    }
}

#[async_trait]
impl Tool for BoardRequestReviewTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            effect: Effect::Delegate,
            loop_handled: false,
            plan_mode: false,
            explore: false,
            reviewer: false,
            parallel: false,
        }
    }

    fn name(&self) -> &str {
        "board_request_review"
    }

    fn description(&self) -> &str {
        "Request an adversarial peer review (`pair`) or a fresh-context cold final review (`final_gate`) \
         for THIS Kanban card using the human-configured reviewer profile (global default or project override). \
         `pair` reuses the active pair-review conversation; `final_gate` always closes previous reviewers \
         and spawns a brand-new conversation with zero negotiation history."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "mode": {
                    "type": "string",
                    "enum": ["pair", "final_gate"],
                    "description": "`pair` for iterative back-and-forth review; `final_gate` for a fresh cold final gate."
                },
                "summary": {
                    "type": "string",
                    "description": "Self-contained summary of changes, motivation, verification evidence, and rollout/performance/conventions self-audit."
                },
                "focus_points": {
                    "type": "string",
                    "description": "Optional specific risk points, edge cases, or verification gaps for the reviewer to probe."
                },
                "need_mutation_worktree": {
                    "type": "boolean",
                    "description": "When true, provision an isolated sibling mutation worktree so the reviewer can run mutation probes without touching this card's worktree."
                }
            },
            "required": ["mode", "summary"]
        })
    }

    fn default_permission(&self) -> Permission {
        Permission::Always
    }

    async fn execute(&self, args: Value, context: &ToolContext) -> Result<String, String> {
        let coord = coordinator(&self.coord)?;
        let conv_id = require_conversation_id(context)?;
        let card = board_task::for_conversation(&coord.services().db, conv_id)
            .await
            .map_err(|e| e.to_string())?
            .ok_or_else(|| {
                "this conversation is not a Kanban card author; cannot call board_request_review".to_owned()
            })?;

        let mode_str = args
            .get("mode")
            .and_then(Value::as_str)
            .ok_or("`mode` is required (`pair` or `final_gate`)")?;
        let kind = match mode_str {
            "pair" => BoardReviewKind::Pair,
            "final_gate" => BoardReviewKind::FinalGate,
            other => return Err(format!("invalid mode `{other}`; expected `pair` or `final_gate`")),
        };
        let summary = args
            .get("summary")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or("`summary` must be a non-empty string")?
            .to_owned();
        let focus_points = args.get("focus_points").and_then(Value::as_str).map(str::to_owned);
        let need_mutation_worktree = args
            .get("need_mutation_worktree")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let review = coord
            .request_review(
                &card.id,
                ReviewRequestInput {
                    kind,
                    summary,
                    focus_points,
                    need_mutation_worktree,
                    runner_override: None,
                },
            )
            .await?;

        Ok(json!({
            "review_id": review.id,
            "task_id": review.task_id,
            "reviewer_conversation_id": review.conversation_id,
            "kind": review.kind,
            "generation": review.generation,
            "status": review.status,
            "mutation_worktree_path": review.mutation_worktree_path,
            "note": "Review request delivered. End your turn and wait; Meridian will automatically wake this conversation when the reviewer calls board_submit_review."
        })
        .to_string())
    }
}

// ========================================================= board_submit_review

pub struct BoardSubmitReviewTool {
    coord: SharedBoardCoordinator,
}

impl BoardSubmitReviewTool {
    pub fn new(coord: SharedBoardCoordinator) -> Self {
        Self { coord }
    }
}

#[async_trait]
impl Tool for BoardSubmitReviewTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            effect: Effect::AppState,
            loop_handled: false,
            plan_mode: false,
            explore: false,
            reviewer: false,
            parallel: false,
        }
    }

    fn name(&self) -> &str {
        "board_submit_review"
    }

    fn description(&self) -> &str {
        "Submit the structured review verdict (`blocked` or `resolved`) from a Kanban reviewer conversation \
         back to the parent card's author and automatically wake the author."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "verdict": {
                    "type": "string",
                    "enum": ["blocked", "resolved"],
                    "description": "`blocked` if any blocking defect or missing verification remains; `resolved` only when zero blockers remain."
                },
                "report": {
                    "type": "string",
                    "description": "Structured review findings (Blockers / Non-blocking / OK, tests written & run, mutation results, rollout/perf/conventions verdict)."
                }
            },
            "required": ["verdict", "report"]
        })
    }

    fn default_permission(&self) -> Permission {
        Permission::Always
    }

    async fn execute(&self, args: Value, context: &ToolContext) -> Result<String, String> {
        let coord = coordinator(&self.coord)?;
        let conv_id = require_conversation_id(context)?;
        let verdict_str = args
            .get("verdict")
            .and_then(Value::as_str)
            .ok_or("`verdict` is required (`blocked` or `resolved`)")?;
        let verdict = match verdict_str {
            "blocked" => BoardReviewStatus::Blocked,
            "resolved" => BoardReviewStatus::Resolved,
            other => return Err(format!("invalid verdict `{other}`; expected `blocked` or `resolved`")),
        };
        let report = args
            .get("report")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or("`report` must be a non-empty string")?;

        let updated = coord.submit_review(conv_id, verdict, report).await?;
        Ok(json!({
            "review_id": updated.id,
            "task_id": updated.task_id,
            "status": updated.status,
            "generation": updated.generation,
            "note": "Verdict delivered to parent card author."
        })
        .to_string())
    }
}

// ============================================================ board_list_peers

pub struct BoardListPeersTool {
    coord: SharedBoardCoordinator,
}

impl BoardListPeersTool {
    pub fn new(coord: SharedBoardCoordinator) -> Self {
        Self { coord }
    }
}

#[async_trait]
impl Tool for BoardListPeersTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            effect: Effect::Read,
            loop_handled: false,
            plan_mode: true,
            explore: false,
            reviewer: false,
            parallel: true,
        }
    }

    fn name(&self) -> &str {
        "board_list_peers"
    }

    fn description(&self) -> &str {
        "List active Kanban board cards, their review status, worktree paths, and active project locks \
         in this project so concurrent agents avoid colliding on shared branches or resources."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {}
        })
    }

    fn default_permission(&self) -> Permission {
        Permission::Always
    }

    async fn execute(&self, _args: Value, context: &ToolContext) -> Result<String, String> {
        let coord = coordinator(&self.coord)?;
        let conv_id = require_conversation_id(context)?;
        let project_id = resolve_board_project_id(coord, conv_id, context.project_id.as_deref()).await?;

        let all_cards = board_task::list(&coord.services().db)
            .await
            .map_err(|e| e.to_string())?;
        let mut peer_cards = Vec::new();
        for card in all_cards.into_iter().filter(|c| c.project_id == project_id) {
            let reviews = review_ops::list_for_task(&coord.services().db, &card.id)
                .await
                .map_err(|e| e.to_string())?;
            let latest_review = reviews.last().map(|r| {
                json!({
                    "id": r.id,
                    "kind": r.kind,
                    "generation": r.generation,
                    "status": r.status,
                })
            });
            peer_cards.push(json!({
                "task_id": card.id,
                "title": card.title,
                "stage": card.stage,
                "conversation_id": card.conversation_id,
                "worktree_path": card.worktree_path,
                "is_self": card.conversation_id.as_deref() == Some(conv_id),
                "latest_review": latest_review,
            }));
        }
        let locks = coord.services().board_locks.list(Some(&project_id));
        Ok(json!({
            "project_id": project_id,
            "cards": peer_cards,
            "active_locks": locks,
        })
        .to_string())
    }
}

// ================================================================== board_lock

pub struct BoardLockTool {
    coord: SharedBoardCoordinator,
}

impl BoardLockTool {
    pub fn new(coord: SharedBoardCoordinator) -> Self {
        Self { coord }
    }
}

#[async_trait]
impl Tool for BoardLockTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            effect: Effect::AppState,
            loop_handled: false,
            plan_mode: false,
            explore: false,
            reviewer: false,
            parallel: false,
        }
    }

    fn name(&self) -> &str {
        "board_lock"
    }

    fn description(&self) -> &str {
        "Acquire, release, or inspect a project-scoped lease mutex lock (e.g. `git-push`) shared by \
         concurrent Kanban cards in the same repository. Locks automatically expire after TTL and \
         release immediately when the holding conversation stops."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["acquire", "release", "status"],
                    "description": "Operation to perform on the named lock."
                },
                "name": {
                    "type": "string",
                    "description": "Lock name (e.g. `git-push`, `db-migrate`)."
                },
                "purpose": {
                    "type": "string",
                    "description": "Short human-readable reason shown on the Kanban board while held."
                },
                "ttl_secs": {
                    "type": "integer",
                    "minimum": 5,
                    "maximum": 7200,
                    "description": "Lease duration in seconds (default 900)."
                },
                "wait": {
                    "type": "boolean",
                    "description": "For `acquire`: when true (default), wait until the lock becomes free instead of returning busy immediately."
                }
            },
            "required": ["action", "name"]
        })
    }

    fn default_permission(&self) -> Permission {
        Permission::Always
    }

    async fn execute(&self, args: Value, context: &ToolContext) -> Result<String, String> {
        let coord = coordinator(&self.coord)?;
        let conv_id = require_conversation_id(context)?;
        let project_id = resolve_board_project_id(coord, conv_id, context.project_id.as_deref()).await?;

        let action = args
            .get("action")
            .and_then(Value::as_str)
            .ok_or("`action` is required (`acquire`, `release`, or `status`)")?;
        let name = args.get("name").and_then(Value::as_str).ok_or("`name` is required")?;

        match action {
            "status" => {
                let holder = coord.services().board_locks.status(&project_id, name)?;
                Ok(json!({ "lock": name, "held": holder.is_some(), "holder": holder }).to_string())
            }
            "release" => {
                let released = coord.services().board_locks.release(&project_id, name, conv_id)?;
                Ok(json!({ "lock": name, "released": released }).to_string())
            }
            "acquire" => {
                let card = board_task::for_conversation(&coord.services().db, conv_id)
                    .await
                    .map_err(|e| e.to_string())?;
                // domain-default: board_lock tool schema documents a 900s default lease TTL when omitted.
                let ttl_secs = args
                    .get("ttl_secs")
                    .and_then(Value::as_u64)
                    .unwrap_or(DEFAULT_LOCK_TTL_SECS);
                let wait = args.get("wait").and_then(Value::as_bool).unwrap_or(true);
                let purpose = args.get("purpose").and_then(Value::as_str).map(str::to_owned);
                let holder = LockHolder {
                    conversation_id: conv_id.to_owned(),
                    task_id: card.as_ref().map(|c| c.id.clone()),
                    title: card.as_ref().map(|c| c.title.clone()),
                    purpose,
                };
                match coord
                    .services()
                    .board_locks
                    .acquire(&project_id, name, holder, ttl_secs, wait, &context.cancel)
                    .await?
                {
                    AcquireOutcome::Acquired(info) => Ok(json!({ "status": "acquired", "lock": info }).to_string()),
                    AcquireOutcome::Busy(info) => Ok(json!({ "status": "busy", "holder": info }).to_string()),
                    AcquireOutcome::Cancelled => Err("lock acquisition cancelled".into()),
                }
            }
            other => Err(format!("unknown lock action `{other}`")),
        }
    }
}

async fn resolve_board_project_id(
    coord: &crate::board_collab::BoardCoordinator,
    conversation_id: &str,
    fallback_project_id: Option<&str>,
) -> Result<String, String> {
    if let Some(card) = board_task::for_conversation(&coord.services().db, conversation_id)
        .await
        .map_err(|e| e.to_string())?
    {
        return Ok(card.project_id);
    }
    if let Some(review) = review_ops::for_conversation(&coord.services().db, conversation_id)
        .await
        .map_err(|e| e.to_string())?
        && let Some(card) = board_task::get(&coord.services().db, &review.task_id)
            .await
            .map_err(|e| e.to_string())?
    {
        return Ok(card.project_id);
    }
    fallback_project_id
        .map(str::to_owned)
        .ok_or_else(|| "this conversation is not associated with a project".to_owned())
}
