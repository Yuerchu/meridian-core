//! Workspace-only local tool bridge for remote hosted agent sessions.
//!
//! Exposes a strict closed whitelist of local workspace tools (read/write/patch
//! and `run_command` on desktop) and enforces Meridian's own permission gate,
//! `services.approvals` prompts, `FileAccess` / `CommandSandbox` confinement,
//! and UTF-8 safe plain-text truncation.

use std::collections::HashMap;
use std::time::Instant;

use serde_json::Value;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::agent::engine::{self, ApprovalDecision};
use crate::db::models::turn::TurnPhase;
use crate::events::ChatStreamEvent;
use crate::services::Services;
use crate::state::PendingApproval;
use crate::tools::{FileAccess, Permission, ShellType, ToolContext};
use crate::util::now_ms;

use super::adapter::{ClientToolExecutionResult, ExposedToolSpec};

/// Strict closed whitelist of local workspace tools exposed to remote agents.
///
/// Deliberately excludes app-scoped / conflicting tools (`web_search`,
/// `todo_*`, `plan_*`, `memory_*`, `ask_user`, `sub_agent`, `media_gen`,
/// `read_app_logs`) so the remote platform's own capabilities never collide
/// with Meridian's workspace access.
#[cfg(not(target_os = "android"))]
pub const WORKSPACE_TOOL_WHITELIST: &[&str] = &[
    "read_file",
    "list_directory",
    "glob",
    "search_files",
    "write_file",
    "edit_file",
    "apply_patch",
    "delete_file",
    "move_file",
    "run_command",
];

#[cfg(target_os = "android")]
pub const WORKSPACE_TOOL_WHITELIST: &[&str] = &[
    "read_file",
    "list_directory",
    "glob",
    "search_files",
    "write_file",
    "edit_file",
    "apply_patch",
    "delete_file",
    "move_file",
];

pub fn is_whitelisted_workspace_tool(name: &str) -> bool {
    WORKSPACE_TOOL_WHITELIST.contains(&name)
}

/// Build the deterministic ordered list of workspace tool specifications to
/// advertise to a remote platform.
pub fn build_exposed_workspace_tools(services: &Services) -> Vec<ExposedToolSpec> {
    let mut specs = Vec::with_capacity(WORKSPACE_TOOL_WHITELIST.len());
    for &tool_name in WORKSPACE_TOOL_WHITELIST {
        let Some(tool) = services.tools.get(tool_name) else {
            continue;
        };
        let mut schema = tool.parameters_schema();
        if schema.get("type").and_then(Value::as_str) != Some("object") {
            schema = serde_json::json!({ "type": "object" });
        }
        specs.push(ExposedToolSpec {
            name: tool.name().to_owned(),
            description: tool.description().to_owned(),
            input_schema: schema,
        });
    }
    specs
}

/// Context needed to execute one remote-requested local workspace tool call.
pub struct WorkspaceToolExecution<'a> {
    pub conversation_id: &'a str,
    pub turn_id: &'a str,
    pub assistant_message_id: &'a str,
    pub cwd: &'a str,
    pub tool_call_id: &'a str,
    pub tool_name: &'a str,
    pub raw_arguments: &'a str,
    pub max_result_bytes: usize,
    pub cancel: &'a CancellationToken,
}

/// Validate whitelist, request user approval when required, execute inside the
/// configured workspace/sandbox, and return a truncated plain-text result.
pub async fn execute_workspace_tool(
    services: &Services,
    exec: WorkspaceToolExecution<'_>,
) -> ClientToolExecutionResult {
    if !is_whitelisted_workspace_tool(exec.tool_name) {
        return ClientToolExecutionResult {
            tool_call_id: exec.tool_call_id.to_owned(),
            content: format!("Tool `{}` is not permitted in remote workspace bridge.", exec.tool_name),
            is_success: false,
            denied: true,
        };
    }

    let Some(tool) = services.tools.get(exec.tool_name) else {
        return ClientToolExecutionResult {
            tool_call_id: exec.tool_call_id.to_owned(),
            content: format!("Workspace tool `{}` is unavailable.", exec.tool_name),
            is_success: false,
            denied: false,
        };
    };

    let args: Value = match serde_json::from_str(exec.raw_arguments) {
        Ok(value) => value,
        Err(error) => {
            return ClientToolExecutionResult {
                tool_call_id: exec.tool_call_id.to_owned(),
                content: format!("Invalid JSON arguments for `{}`: {error}", exec.tool_name),
                is_success: false,
                denied: false,
            };
        }
    };

    let mut ctx = build_tool_context(services, exec.conversation_id, exec.turn_id, exec.cwd, exec.cancel).await;

    let base_permission = tool.default_permission();
    if matches!(base_permission, Permission::Never) {
        return ClientToolExecutionResult {
            tool_call_id: exec.tool_call_id.to_owned(),
            content: format!("Tool `{}` is disabled by local policy.", exec.tool_name),
            is_success: false,
            denied: true,
        };
    }

    let reach = tool.reach(&args, &ctx);
    let accept_edits = crate::db::sea::ops::conversation::get(&services.db, exec.conversation_id)
        .await
        .ok()
        .flatten()
        .is_some_and(|c| c.accept_edits.into());
    let prompt_required = crate::tools::reach::needs_approval(base_permission, reach, accept_edits);

    if prompt_required {
        match ask_local_approval(services, &exec).await {
            Ok(ApprovalDecision::Approved) => {
                if matches!(reach, crate::tools::reach::Reach::Outside) {
                    ctx = ctx.with_approved_external_access();
                }
            }
            Ok(ApprovalDecision::Denied(reason)) => {
                let message = match reason.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    Some(r) => format!("User denied local tool `{}`: {r}", exec.tool_name),
                    None => format!("User denied local tool `{}`.", exec.tool_name),
                };
                return ClientToolExecutionResult {
                    tool_call_id: exec.tool_call_id.to_owned(),
                    content: truncate_utf8(&message, exec.max_result_bytes),
                    is_success: false,
                    denied: true,
                };
            }
            Ok(ApprovalDecision::Response(text)) => {
                return ClientToolExecutionResult {
                    tool_call_id: exec.tool_call_id.to_owned(),
                    content: truncate_utf8(&text, exec.max_result_bytes),
                    is_success: true,
                    denied: false,
                };
            }
            Err(error) => {
                return ClientToolExecutionResult {
                    tool_call_id: exec.tool_call_id.to_owned(),
                    content: truncate_utf8(
                        &format!("Approval for `{}` did not complete: {error}", exec.tool_name),
                        exec.max_result_bytes,
                    ),
                    is_success: false,
                    denied: true,
                };
            }
        }
    }

    let result = engine::in_phase(
        &services.db,
        exec.turn_id,
        TurnPhase::RunningTool,
        Some(exec.tool_name),
        tool.execute(args, &ctx),
    )
    .await;

    match result {
        Ok(output) => ClientToolExecutionResult {
            tool_call_id: exec.tool_call_id.to_owned(),
            content: truncate_utf8(&output, exec.max_result_bytes),
            is_success: true,
            denied: false,
        },
        Err(error) => ClientToolExecutionResult {
            tool_call_id: exec.tool_call_id.to_owned(),
            content: truncate_utf8(&error, exec.max_result_bytes),
            is_success: false,
            denied: false,
        },
    }
}

/// Ask the user through Meridian's shared `services.approvals` register.
pub(crate) async fn ask_approval_card(
    services: &Services,
    conversation_id: &str,
    turn_id: &str,
    assistant_message_id: &str,
    call_id: &str,
    tool_name: &str,
    arguments: &str,
    cancel: &CancellationToken,
) -> Result<ApprovalDecision, String> {
    let ttl = crate::approval::ttl(services).await?;
    let asked_at = now_ms();
    let expires_at = ttl.map(|d| Instant::now() + d);
    let approval_id = uuid::Uuid::new_v4().to_string();
    let (tx, rx) = oneshot::channel();

    services.approvals.lock().insert(
        approval_id.clone(),
        PendingApproval {
            conversation_id: conversation_id.to_owned(),
            turn_id: turn_id.to_owned(),
            assistant_message_id: assistant_message_id.to_owned(),
            provider_call_id: call_id.to_owned(),
            tool_name: tool_name.to_owned(),
            arguments: arguments.to_owned(),
            retry: None,
            acp_escalation: None,
            asked_at,
            bubble: None,
            expires_at,
            sender: tx,
        },
    );

    if let Err(error) = services.events.emit_chat(ChatStreamEvent::ToolApprovalReq {
        approval_id: approval_id.clone(),
        call_id: call_id.to_owned(),
        tool_name: tool_name.to_owned(),
        arguments: arguments.to_owned(),
        message_id: assistant_message_id.to_owned(),
        conversation_id: conversation_id.to_owned(),
        delegation: None,
        retry: None,
        acp_escalation: None,
        asked_at,
    }) {
        services.approvals.claim(&approval_id);
        return Err(format!("could not announce approval card: {error}"));
    }
    #[cfg(not(target_os = "android"))]
    if let Some(coord) = services.board_collab.get() {
        coord.watch_unattended_approval(
            conversation_id.to_owned(),
            approval_id.clone(),
            format!("等待审批工具 `{tool_name}`"),
        );
    }

    let decision = engine::in_phase(
        &services.db,
        turn_id,
        TurnPhase::AwaitingApproval,
        Some(tool_name),
        crate::approval::wait(services, &approval_id, rx, cancel, ttl),
    )
    .await;

    decision.ok_or_else(|| "approval cancelled or expired".to_owned())
}

async fn ask_local_approval(
    services: &Services,
    exec: &WorkspaceToolExecution<'_>,
) -> Result<ApprovalDecision, String> {
    ask_approval_card(
        services,
        exec.conversation_id,
        exec.turn_id,
        exec.assistant_message_id,
        exec.tool_call_id,
        exec.tool_name,
        exec.raw_arguments,
        exec.cancel,
    )
    .await
}

async fn build_tool_context(
    services: &Services,
    conversation_id: &str,
    turn_id: &str,
    cwd: &str,
    cancel: &CancellationToken,
) -> ToolContext {
    #[cfg(not(target_os = "android"))]
    let (shell, sandbox_policy) = match crate::sandbox::CommandSettings::load(&services.db).await {
        Ok(settings) => {
            let shell = settings.shell();
            let policy = match crate::sandbox::resolve_command_sandbox(
                &settings,
                Some(cwd),
                conversation_id,
                Some(services.containers.clone()),
            ) {
                Ok(p) => p,
                Err(error) => crate::sandbox::CommandSandbox::Unreadable(error.to_string()),
            };
            (shell, policy)
        }
        Err(error) => (
            ShellType::default_for_platform(),
            crate::sandbox::CommandSandbox::Unreadable(error),
        ),
    };
    #[cfg(target_os = "android")]
    let shell = ShellType::default_for_platform();

    ToolContext {
        working_directory: Some(cwd.to_owned()),
        shell,
        file_access: FileAccess::Unrestricted,
        project_id: None,
        conversation_id: Some(conversation_id.to_owned()),
        turn_id: Some(turn_id.to_owned()),
        assistant_id: None,
        db: Some(services.db.clone()),
        #[cfg(not(target_os = "android"))]
        sandbox_policy,
        #[cfg(not(target_os = "android"))]
        background: None,
        tool_secrets: HashMap::new(),
        cancel: cancel.clone(),
        journal: None,
    }
}

/// Truncate `text` to at most `max_bytes` on a valid UTF-8 character boundary.
pub fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    const SUFFIX: &str = "\n...[truncated]";
    if max_bytes <= SUFFIX.len() {
        let mut end = max_bytes;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        return text[..end].to_owned();
    }
    let mut end = max_bytes - SUFFIX.len();
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + SUFFIX.len());
    out.push_str(&text[..end]);
    out.push_str(SUFFIX);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn exposes_only_whitelisted_workspace_tools_with_object_schemas() {
        let dir = tempfile::tempdir().unwrap();
        let services = crate::services::bare_services(dir.path()).await;
        let specs = build_exposed_workspace_tools(&services);
        let names: Vec<&str> = specs.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, WORKSPACE_TOOL_WHITELIST);
        for spec in &specs {
            assert_eq!(
                spec.input_schema.get("type").and_then(Value::as_str),
                Some("object"),
                "tool {} must have object schema",
                spec.name
            );
            let encoded = serde_json::to_vec(&spec.input_schema).unwrap();
            assert!(
                encoded.len() <= 16_000,
                "tool {} schema exceeds 16KB ({} bytes)",
                spec.name,
                encoded.len()
            );
        }
    }

    #[tokio::test]
    async fn rejects_non_whitelisted_tool_before_dispatch() {
        let dir = tempfile::tempdir().unwrap();
        let services = crate::services::bare_services(dir.path()).await;
        let cancel = CancellationToken::new();
        let result = execute_workspace_tool(
            &services,
            WorkspaceToolExecution {
                conversation_id: "c1",
                turn_id: "t1",
                assistant_message_id: "m1",
                cwd: dir.path().to_str().unwrap(),
                tool_call_id: "call-1",
                tool_name: "read_app_logs",
                raw_arguments: "{}",
                max_result_bytes: 60_000,
                cancel: &cancel,
            },
        )
        .await;
        assert!(!result.is_success);
        assert!(result.denied);
        assert!(result.content.contains("not permitted"));
    }

    #[tokio::test]
    async fn readonly_workspace_tool_executes_without_approval() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(work.join("hello.txt"), "hello remote world").unwrap();
        let services = crate::services::bare_services(dir.path()).await;
        let cancel = CancellationToken::new();

        let result = execute_workspace_tool(
            &services,
            WorkspaceToolExecution {
                conversation_id: "c1",
                turn_id: "t1",
                assistant_message_id: "m1",
                cwd: work.to_str().unwrap(),
                tool_call_id: "call-read",
                tool_name: "read_file",
                raw_arguments: r#"{"path":"hello.txt"}"#,
                max_result_bytes: 60_000,
                cancel: &cancel,
            },
        )
        .await;

        assert!(result.is_success, "unexpected error: {}", result.content);
        assert!(!result.denied);
        assert!(result.content.contains("hello remote world"));
    }

    #[tokio::test]
    async fn write_tool_requires_approval_and_reports_denial() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let services = crate::services::bare_services(dir.path()).await;
        let cancel = CancellationToken::new();

        // Spawn a background responder that denies the first approval card.
        let approvals_services = services.clone();
        let responder = tokio::spawn(async move {
            for _ in 0..50 {
                let first_id = approvals_services.approvals.lock().keys().next().cloned();
                if let Some(id) = first_id
                    && let Some(entry) = approvals_services.approvals.claim(&id)
                {
                    let _ = entry.sender.send(ApprovalDecision::Denied(Some("no writes".into())));
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        });

        let result = execute_workspace_tool(
            &services,
            WorkspaceToolExecution {
                conversation_id: "c1",
                turn_id: "t1",
                assistant_message_id: "m1",
                cwd: work.to_str().unwrap(),
                tool_call_id: "call-write",
                tool_name: "write_file",
                raw_arguments: r#"{"path":"out.txt","content":"secret"}"#,
                max_result_bytes: 60_000,
                cancel: &cancel,
            },
        )
        .await;

        responder.await.unwrap();
        assert!(!result.is_success);
        assert!(result.denied);
        assert!(result.content.contains("no writes"));
        assert!(!work.join("out.txt").exists());
    }

    #[test]
    fn truncate_utf8_respects_multibyte_boundaries() {
        let s = "你好世界".repeat(10); // 120 bytes
        let out = truncate_utf8(&s, 30);
        assert!(out.len() <= 30);
        assert!(out.ends_with("...[truncated]"));
    }
}
