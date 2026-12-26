pub mod app_db;
pub mod app_logs;
pub mod apply_patch;
pub mod ask_user;
pub mod backend;
#[cfg(not(target_os = "android"))]
pub mod background;
#[cfg(not(target_os = "android"))]
pub mod board_collab;
#[cfg(not(target_os = "android"))]
pub mod catalog;
pub mod command_shell;
#[cfg(not(target_os = "android"))]
pub mod computer_use;
pub mod custom;
pub mod delete_file;
pub mod edit_file;
pub mod glob_files;
pub mod list_directory;
pub mod media_gen;
pub mod memory;
pub mod move_file;
pub mod phone_use;
pub mod plan;
pub mod reach;
pub mod read_conversation;
pub mod read_file;
pub mod redaction;
#[cfg(not(target_os = "android"))]
pub mod run_command;
pub mod search_files;
pub mod skill;
pub mod spec;
pub mod sub_agent;
pub mod todo;
pub mod usage;
pub mod verified;
pub mod web_search;
pub mod write_file;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Permission {
    Always,
    Ask,
    Never,
}

impl Permission {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Always => "always",
            Self::Ask => "ask",
            Self::Never => "never",
        }
    }

    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "always" => Ok(Self::Always),
            "ask" => Ok(Self::Ask),
            "never" => Ok(Self::Never),
            other => Err(format!("unknown tool permission `{other}`")),
        }
    }
}

/// What an agent that must not change anything is allowed to call: the
/// built-in tools whose [`spec::ToolSpec::reviewer`] is true.
///
/// Both reviewers use it — the one looking at a plan or a diff (`hooks`) and
/// the one deciding an approval (`agent::auto_review`) — and neither may hold
/// anything else. The Explore set minus `web_search` and the memory and log
/// readers: consulting memories means reading opinions formed in other
/// conversations about other work, and `read_app_logs` reads this app's own log
/// rather than anything about the repository in front of it.
///
/// Still a whitelist: `reviewer` is `false` until somebody writes `true`
/// beside a tool, so one added tomorrow is not handed to a reviewer by default.
pub fn reviewer_tools(registry: &ToolRegistry) -> Vec<&str> {
    registry.builtin_names_where(|s| s.reviewer)
}

#[derive(Clone)]
pub struct ToolContext {
    pub working_directory: Option<String>,
    pub shell: ShellType,
    pub file_access: FileAccess,
    pub project_id: Option<String>,
    /// The turn's conversation. Anchors state that belongs to this thread of
    /// work rather than to the project, such as the todo checklist.
    pub conversation_id: Option<String>,
    /// Current agent-loop turn. Stateful tools use this to enforce per-turn
    /// limits without conflating two simultaneous turns in one conversation.
    pub turn_id: Option<String>,
    /// Needed to resolve which skills are bound for this turn; skill bindings
    /// are anchored on the assistant as well as the project.
    pub assistant_id: Option<String>,
    /// The database, for the tools that read or write it. Every runner with
    /// services sets it; a test of a tool that touches no table leaves it
    /// `None`.
    pub db: Option<crate::db::sea::cap::Db>,
    /// What confines commands this turn — or that the setting could not be
    /// read, in which case no command runs without the user. See
    /// [`crate::sandbox::CommandSandbox`].
    #[cfg(not(target_os = "android"))]
    pub sandbox_policy: crate::sandbox::CommandSandbox,
    /// What starts a command in the background. `None` everywhere it is not
    /// offered — a sub-agent, a QQ session, a reviewer, the tool bridge — which
    /// is how `run_in_background` is refused there: a task that outlives its
    /// turn needs a conversation somebody returns to, and the desktop's own
    /// turns are the only ones that have one.
    #[cfg(not(target_os = "android"))]
    pub background: Option<crate::background::Launcher>,
    pub tool_secrets: HashMap<String, String>,
    /// Cancelled when the owning chat turn is stopped; long-running tools must
    /// observe it and terminate their work.
    pub cancel: tokio_util::sync::CancellationToken,
    /// The shadow file journal, when this turn records one. `None` for every
    /// context that only reads (reviewers, the bridge) and for runners not yet
    /// wired in; a missing journal costs attribution, never correctness — the
    /// unrecorded change surfaces as `external` the next time the file is
    /// observed.
    pub journal: Option<std::sync::Arc<crate::journal::capture::JournalCtx>>,
}

impl ToolContext {
    /// Clone of this context with the sandbox disabled — used for the
    /// user-approved "retry without sandbox" escalation path, and for the
    /// user-approved "run it anyway" answer to settings that could not be read.
    pub fn without_sandbox(&self) -> Self {
        #[allow(unused_mut)]
        let mut ctx = self.clone();
        #[cfg(not(target_os = "android"))]
        {
            ctx.sandbox_policy = crate::sandbox::CommandSandbox::UNCONFINED;
        }
        ctx
    }

    /// Clone this context for the one tool call whose external target the user
    /// has approved. The grant is not persisted and cannot leak to a later
    /// tool call because the owning turn keeps its original context.
    pub fn with_approved_external_access(&self) -> Self {
        let mut ctx = self.clone();
        if matches!(ctx.file_access, FileAccess::Unrestricted) {
            ctx.file_access = FileAccess::ApprovedExternal;
        }
        ctx
    }

    /// This call's licence to journal, or `None` when the turn keeps none.
    pub fn journal_record<'a>(
        &'a self,
        tool_name: &'a str,
        op: crate::journal::capture::Op,
    ) -> Option<crate::journal::capture::JournalRecord<'a>> {
        self.journal
            .as_deref()
            .map(|ctx| crate::journal::capture::JournalRecord { ctx, tool_name, op })
    }
}

/// Controls which parts of the filesystem tools may touch.
#[derive(Debug, Clone, Default)]
pub enum FileAccess {
    /// Desktop default: legacy behavior, paths validated against working_directory only.
    #[default]
    Unrestricted,
    /// One-call desktop grant created after approval of an external target.
    /// This is intentionally not a default or a persisted setting.
    ApprovedExternal,
    /// Android: only paths under one of these roots are allowed.
    Roots(Vec<AccessRoot>),
}

#[derive(Debug, Clone)]
pub struct AccessRoot {
    /// Path prefix as seen by the model, e.g. "/storage/emulated/0" or "/saf/Download".
    pub virtual_prefix: String,
    pub kind: RootKind,
}

// Constructed only by `build_file_access`, which is Android-gated; the desktop
// build still matches on them, so the types themselves stay unconditional.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
#[derive(Debug, Clone)]
pub enum RootKind {
    /// Directly accessible filesystem path (MANAGE_EXTERNAL_STORAGE mode).
    RealPath(PathBuf),
    /// SAF persisted tree URI; operations go through the Android ContentResolver bridge.
    SafTree { tree_uri: String },
}

/// A validated, resolved file target ready for I/O dispatch.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
#[derive(Debug, Clone, PartialEq)]
pub enum ResolvedTarget {
    Real(PathBuf),
    Saf {
        tree_uri: String,
        rel: String,
        display: String,
    },
}

/// A target that is not merely validated but *open*, with the check applied to
/// the handle that will do the work.
///
/// The distinction from `ResolvedTarget` is the whole point of this layer. A
/// resolved path was correct when it was checked; an opened target is correct
/// when it is used, because there is no second resolution in between. Tools
/// that may run without asking the user must use this. Tools that always ask
/// may use `ResolvedTarget`, since a person is watching the gap.
#[derive(Debug)]
pub enum OpenedTarget {
    Real(verified::VerifiedFile),
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    Saf {
        tree_uri: String,
        rel: String,
        display: String,
    },
}

/// Lexically normalize a slash-separated path into segments, resolving "." and "..".
/// Returns None if ".." escapes above the root.
fn normalize_segments(path: &str) -> Option<Vec<String>> {
    let mut segs: Vec<String> = Vec::new();
    for seg in path.split(['/', '\\']) {
        match seg {
            "" | "." => {}
            ".." => {
                segs.pop()?;
            }
            s => segs.push(s.to_string()),
        }
    }
    Some(segs)
}

fn prefix_segments(prefix: &str) -> Vec<&str> {
    prefix.split('/').filter(|s| !s.is_empty()).collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShellType {
    /// Windows Command Prompt. Never the default, but an explicit preference.
    Cmd,
    #[serde(rename = "powershell")]
    PowerShell,
    Bash,
}

impl ShellType {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "powershell" => Ok(Self::PowerShell),
            "bash" => Ok(Self::Bash),
            "cmd" => Ok(Self::Cmd),
            value => Err(format!("unknown shell type '{value}'")),
        }
    }

    pub fn default_for_platform() -> Self {
        // Windows included: Git Bash is assumed present, and the prompts the
        // model sees are written for POSIX syntax on every platform.
        Self::Bash
    }
}

impl ToolContext {
    pub fn resolve_path(&self, path: &str) -> PathBuf {
        let p = Path::new(path);
        if p.is_absolute() {
            p.to_path_buf()
        } else if let Some(ref wd) = self.working_directory {
            PathBuf::from(wd).join(path)
        } else {
            p.to_path_buf()
        }
    }

    /// The project directory as the OS spells it, or None when the session is
    /// not bound to a project.
    ///
    /// Resolved on every call rather than cached at construction: it is one
    /// open plus one query, and caching it would mean a project directory that
    /// gets replaced mid-session keeps being compared against the old object.
    pub fn verified_root(&self) -> Result<Option<PathBuf>, String> {
        let Some(ref wd) = self.working_directory else {
            return Ok(None);
        };
        // A project directory that cannot be opened is a broken configuration,
        // not a traversal attempt; the message should say so rather than
        // blaming the file the model asked for.
        verified::resolve_root(Path::new(wd))
            .map(Some)
            .map_err(|e| format!("project directory is unusable: {}", e.message()))
    }

    pub fn working_dir_or_current(&self) -> PathBuf {
        self.working_directory
            .as_ref()
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_default())
    }

    /// Records a refusal.
    ///
    /// The three access modes fail for entirely different reasons, and from the
    /// outside they all read as "Access denied" — an Android user who has
    /// granted a folder and a model walking out of the project directory produce
    /// the same message. `mode` and `reason` are what tell them apart. This is
    /// also the only signal that a path traversal was attempted at all.
    fn log_denied(&self, path: &str, mode: &'static str, reason: &'static str, root_count: usize) {
        tracing::warn!(
            denied_path = %path,
            access_mode = mode,
            reason,
            // Not the roots themselves: those spell out the user's directory
            // layout.
            root_count,
            "file access denied"
        );
    }

    /// Resolve a model-supplied path and enforce file access policy.
    /// All file tools must go through this instead of resolve_path/validate_path.
    pub fn resolve_and_validate(&self, path: &str) -> Result<ResolvedTarget, String> {
        match &self.file_access {
            FileAccess::Unrestricted => {
                let resolved = self.resolve_path(path);
                let root = self.verified_root()?;
                // Returns the path the OS confirmed, not the one that was asked
                // for, so path-based I/O downstream operates on the spelling
                // that was actually checked.
                let real = verified::verify_path(&resolved, root.as_deref()).map_err(|e| e.message())?;
                Ok(ResolvedTarget::Real(real))
            }
            FileAccess::ApprovedExternal => {
                let resolved = self.resolve_path(path);
                let real = verified::verify_path(&resolved, None).map_err(|e| e.message())?;
                Ok(ResolvedTarget::Real(real))
            }
            FileAccess::Roots(roots) => {
                // An empty root set is the OneBot path and an Android install
                // with nothing granted; worth telling apart from a path that
                // simply missed.
                let mode = if roots.is_empty() { "roots_empty" } else { "roots" };
                if !(path.starts_with('/') || path.starts_with('\\')) {
                    self.log_denied(path, mode, "relative_path_in_roots_mode", roots.len());
                    return Err(self.roots_denied_message(path, roots));
                }
                let segs = normalize_segments(path).ok_or_else(|| {
                    self.log_denied(path, mode, "escapes_filesystem_root", roots.len());
                    format!("Access denied: path '{path}' escapes the filesystem root")
                })?;
                for root in roots {
                    let prefix = prefix_segments(&root.virtual_prefix);
                    if segs.len() >= prefix.len()
                        && segs
                            .iter()
                            .map(String::as_str)
                            .take(prefix.len())
                            .eq(prefix.iter().copied())
                    {
                        let rest = &segs[prefix.len()..];
                        return Ok(match &root.kind {
                            RootKind::RealPath(base) => {
                                let mut p = base.clone();
                                for s in rest {
                                    p.push(s);
                                }
                                ResolvedTarget::Real(p)
                            }
                            RootKind::SafTree { tree_uri } => ResolvedTarget::Saf {
                                tree_uri: tree_uri.clone(),
                                rel: rest.join("/"),
                                display: format!("{}/{}", root.virtual_prefix, rest.join("/")),
                            },
                        });
                    }
                }
                self.log_denied(path, mode, "no_matching_root", roots.len());
                Err(self.roots_denied_message(path, roots))
            }
        }
    }

    /// Resolve, verify, and open a path for reading in one step.
    ///
    /// Policy still comes from `resolve_and_validate` — it knows about SAF
    /// roots and the Android whitelist. What this adds is that the file is then
    /// opened and re-confirmed against the handle, so the read cannot land
    /// anywhere other than what was approved.
    pub fn open_read(&self, path: &str) -> Result<OpenedTarget, String> {
        match self.resolve_and_validate(path)? {
            ResolvedTarget::Real(p) => {
                let root = self.verified_root()?;
                let vf = verified::open_read(&p, root.as_deref()).map_err(|e| e.message())?;
                Ok(OpenedTarget::Real(vf))
            }
            ResolvedTarget::Saf { tree_uri, rel, display } => Ok(OpenedTarget::Saf { tree_uri, rel, display }),
        }
    }

    /// The same for writing. The file is created if absent but never truncated
    /// before the check passes.
    pub fn open_write(&self, path: &str) -> Result<OpenedTarget, String> {
        match self.resolve_and_validate(path)? {
            ResolvedTarget::Real(p) => {
                let root = if matches!(self.file_access, FileAccess::ApprovedExternal) {
                    None
                } else {
                    self.verified_root()?
                };
                let vf = verified::open_write(&p, root.as_deref()).map_err(|e| e.message())?;
                Ok(OpenedTarget::Real(vf))
            }
            ResolvedTarget::Saf { tree_uri, rel, display } => Ok(OpenedTarget::Saf { tree_uri, rel, display }),
        }
    }

    /// Create a file that must not already exist. The refusal is atomic with
    /// the creation, so it cannot approve an overwrite of something that
    /// appeared after the check.
    pub fn open_create_new(&self, path: &str) -> Result<OpenedTarget, String> {
        match self.resolve_and_validate(path)? {
            ResolvedTarget::Real(p) => {
                let root = if matches!(self.file_access, FileAccess::ApprovedExternal) {
                    None
                } else {
                    self.verified_root()?
                };
                let vf = verified::open_create_new(&p, root.as_deref()).map_err(|e| e.message())?;
                Ok(OpenedTarget::Real(vf))
            }
            ResolvedTarget::Saf { tree_uri, rel, display } => Ok(OpenedTarget::Saf { tree_uri, rel, display }),
        }
    }

    /// The same for editing: the file must already exist, and is never created.
    pub fn open_edit(&self, path: &str) -> Result<OpenedTarget, String> {
        match self.resolve_and_validate(path)? {
            ResolvedTarget::Real(p) => {
                let root = if matches!(self.file_access, FileAccess::ApprovedExternal) {
                    None
                } else {
                    self.verified_root()?
                };
                let vf = verified::open_edit(&p, root.as_deref()).map_err(|e| e.message())?;
                Ok(OpenedTarget::Real(vf))
            }
            ResolvedTarget::Saf { tree_uri, rel, display } => Ok(OpenedTarget::Saf { tree_uri, rel, display }),
        }
    }

    /// True if the path refers to an access root itself (used to protect roots from deletion/move).
    pub fn is_access_root(&self, path: &str) -> bool {
        if let FileAccess::Roots(roots) = &self.file_access
            && let Some(segs) = normalize_segments(path)
        {
            return roots.iter().any(|r| {
                let prefix = prefix_segments(&r.virtual_prefix);
                segs.len() == prefix.len() && segs.iter().map(String::as_str).eq(prefix.iter().copied())
            });
        }
        false
    }

    fn roots_denied_message(&self, path: &str, roots: &[AccessRoot]) -> String {
        if roots.is_empty() {
            return format!(
                "Access denied: '{path}'. No file locations have been authorized. \
                 Ask the user to grant file access in Settings (SAF directory or 'All files access')."
            );
        }
        let list: Vec<&str> = roots.iter().map(|r| r.virtual_prefix.as_str()).collect();
        format!(
            "Access denied: '{path}' is outside the authorized locations. \
             Accessible roots: {}",
            list.join(", ")
        )
    }
}

/// Sentinel marking a tool error as "blocked by the sandbox" so the agent loop
/// can offer a user-approved retry without sandbox. Control characters keep
/// real tool output from colliding with the marker.
pub const SANDBOX_DENIED_MARKER: &str = "\u{1}SANDBOX_DENIED\u{1}";

pub fn encode_sandbox_denied(output: &str) -> String {
    format!("{SANDBOX_DENIED_MARKER}{output}")
}

pub fn decode_sandbox_denied(err: &str) -> Option<&str> {
    err.strip_prefix(SANDBOX_DENIED_MARKER)
}

/// Sentinel marking a tool error as "not run, because the shell/sandbox
/// preferences could not be read". The command never started; the text after
/// the marker is the read error.
pub const SETTINGS_UNREADABLE_MARKER: &str = "\u{1}SANDBOX_SETTINGS_UNREADABLE\u{1}";

pub fn encode_settings_unreadable(error: &str) -> String {
    format!("{SETTINGS_UNREADABLE_MARKER}{error}")
}

/// Which escalation a tool error asks for, if any.
///
/// Both lead to the same question — may this call run outside the sandbox —
/// and to the same answer when it is yes (`ToolContext::without_sandbox`). They
/// differ in what the user is told and in whether the command already ran once:
/// a denial happened inside the sandbox, an unreadable setting stopped the
/// command before it started anywhere.
pub fn decode_escalation(err: &str) -> Option<crate::agent::engine::Escalation<'_>> {
    use crate::events::ApprovalRetryKind;
    if let Some(output) = decode_sandbox_denied(err) {
        return Some(crate::agent::engine::Escalation {
            kind: ApprovalRetryKind::SandboxDenied,
            reason: output,
        });
    }
    err.strip_prefix(SETTINGS_UNREADABLE_MARKER)
        .map(|error| crate::agent::engine::Escalation {
            kind: ApprovalRetryKind::SettingsUnreadable,
            reason: error,
        })
}

/// The `description` property, for the tools that change something.
///
/// A tool card shows one line beside the name, and for a read that line is the
/// path or the pattern — which says everything there is to say. For a call with
/// effects it does not: `cd … && git log --reverse --diff-filter=A --format=…`
/// says what will run and nothing about why, and that is the half a person needs
/// in order to approve it. Claude Code reached the same answer and gives `Bash`
/// and `Task` a description and nothing else one.
///
/// So this is only on tools that write, delete, move, run or send — not on the
/// read tools, where it would cost output tokens on every call to restate an
/// argument the card is already showing.
///
/// **Optional, deliberately.** Required, a model that forgot it would produce a
/// call that fails validation mid-turn; missing, the card falls back to the
/// argument summary, which is what it drew before this existed. That asymmetry
/// is the whole argument — the failure of the soft version costs nothing.
///
/// One definition rather than a dozen copies: the wording is what decides
/// whether the model writes "Run a command" or something worth reading, and the
/// tool whose copy had drifted would be the one card that says nothing.
pub fn description_property() -> serde_json::Value {
    serde_json::json!({
        "type": "string",
        "description": "One short line saying what this call does and why, written for the user to \
                        read — in the language they are writing in. It is shown in place of the raw \
                        arguments on the tool card and in the approval prompt.",
    })
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    fn parameters_schema(&self) -> serde_json::Value;
    fn default_permission(&self) -> Permission;

    /// What this tool is: its effect and which agents may hold it. Required,
    /// with no default and no `Default` to spread — see [`spec`].
    fn spec(&self) -> spec::ToolSpec;

    /// What this particular call would touch.
    ///
    /// The default is the conservative answer: a tool that has not worked out
    /// where it lands is always asked about. Only tools whose `Permission` is
    /// `Ask` need to override it — for `Always` and `Never` the reach changes
    /// nothing.
    fn reach(&self, _args: &serde_json::Value, _context: &ToolContext) -> reach::Reach {
        reach::Reach::Outside
    }

    /// Whether this tool is safe to run concurrently with other parallel-safe
    /// tools in the same batch. Only meaningful when the call also needs no
    /// approval — a tool that requires a prompt is never dispatched in parallel
    /// regardless of this flag. Read off [`Self::spec`].
    fn supports_parallel(&self) -> bool {
        self.spec().parallel
    }

    async fn execute(&self, args: serde_json::Value, context: &ToolContext) -> Result<String, String>;

    /// [`Self::execute`] for a tool that can hand back pictures or other media
    /// beside its text. What the turn loop calls; everything else keeps calling
    /// `execute`, and a tool with only text never overrides this.
    async fn execute_rich(&self, args: serde_json::Value, context: &ToolContext) -> Result<ToolOutput, String> {
        self.execute(args, context).await.map(ToolOutput::text)
    }
}

/// A tool's successful answer: the text the model reads, and media the turn
/// loop stores in the conversation's attachment directory and sends with it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolOutput {
    pub text: String,
    pub media: Vec<MediaOut>,
}

impl ToolOutput {
    pub fn text(text: String) -> Self {
        Self {
            text,
            media: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaOut {
    /// Bytes the loop writes to a new file under the conversation's directory.
    Bytes {
        mime: String,
        bytes: Vec<u8>,
        name: Option<String>,
    },
    /// A file the tool already wrote there. Anything outside that directory
    /// fails the whole result rather than being sent.
    ManagedFile {
        uri: String,
        mime: String,
        name: Option<String>,
    },
}

pub struct ToolRegistry {
    builtin: Vec<Arc<dyn Tool>>,
    custom: std::sync::RwLock<Vec<Arc<dyn Tool>>>,
    media_runner: media_gen::SharedMediaRunner,
    #[cfg(not(target_os = "android"))]
    board_coordinator: crate::board_collab::SharedBoardCoordinator,
}

impl ToolRegistry {
    /// `skills_root` and `logs_dir` are where skill directories and the
    /// application log live on disk (`{app_data_dir}/skills` and `/logs`). Both
    /// are app-global rather than per-request, so the tools hold them instead of
    /// reading them out of `ToolContext` — and both sit outside every
    /// `FileAccess` root, which is why these two tools resolve their own paths.
    pub fn new(
        skills_root: std::path::PathBuf,
        logs_dir: std::path::PathBuf,
        redaction_engine: Arc<crate::redaction::RedactionEngine>,
    ) -> Self {
        let media_runner: media_gen::SharedMediaRunner = Arc::new(std::sync::OnceLock::new());
        #[cfg(not(target_os = "android"))]
        let board_coordinator: crate::board_collab::SharedBoardCoordinator = Arc::new(std::sync::OnceLock::new());
        #[allow(unused_mut)]
        let mut tools: Vec<Arc<dyn Tool>> = vec![
            Arc::new(ask_user::AskUserTool),
            Arc::new(skill::LoadSkillTool::new(skills_root)),
            // Registered unconditionally: unlike run_command, these matter
            // most exactly where the file tools cannot reach — and `meridian.db`
            // is SQLCipher-encrypted at rest so shell `sqlite3` cannot open it.
            Arc::new(app_logs::ReadAppLogsTool::new(logs_dir)),
            Arc::new(app_db::InspectAppDbTool),
            Arc::new(app_db::MutateAppDbTool),
            Arc::new(read_file::ReadFileTool),
            Arc::new(write_file::WriteFileTool),
            Arc::new(list_directory::ListDirectoryTool),
            Arc::new(search_files::SearchFilesTool),
            Arc::new(apply_patch::ApplyPatchTool),
            Arc::new(edit_file::EditFileTool),
            Arc::new(glob_files::GlobFilesTool),
            Arc::new(delete_file::DeleteFileTool),
            Arc::new(move_file::MoveFileTool),
            Arc::new(memory::SaveMemoryTool),
            Arc::new(memory::RecallMemoryTool),
            Arc::new(memory::ListMemoriesTool),
            Arc::new(memory::DeleteMemoryTool),
            Arc::new(todo::UpdateTodosTool),
            Arc::new(plan::EnterPlanTool),
            Arc::new(plan::ReadPlanTool),
            Arc::new(plan::UpdatePlanTool),
            Arc::new(plan::ExitPlanTool),
            // In the registry like anything else, but only ever offered to a
            // runner that has somewhere to run a sub-agent. Which runners those
            // are is decided in `TurnConfigResolveRequest`, not here and not at dispatch:
            // `PlanTransitions` rebuilds the tool set mid-turn and would undo
            // any filtering a call site did.
            Arc::new(sub_agent::RunAgentTool),
            // Unconditional like everything above — the tool array is a cache
            // prefix — and self-limiting: it reads only conversations the user
            // has attached to the current one, so a session with no references
            // holds an empty grant set and every call is refused with the
            // reason.
            Arc::new(read_conversation::ReadConversationTool::new()),
            Arc::new(web_search::WebSearchTool::new()),
            Arc::new(media_gen::GenerateImageTool::new(media_runner.clone())),
            Arc::new(media_gen::GenerateVideoTool::new(media_runner.clone())),
            Arc::new(redaction::AddRedactionRuleTool::new(redaction_engine.clone())),
            Arc::new(redaction::ListRedactionRulesTool::new(redaction_engine.clone())),
            Arc::new(redaction::RemoveRedactionRuleTool::new(redaction_engine)),
        ];
        #[cfg(not(target_os = "android"))]
        tools.push(Arc::new(run_command::RunCommandTool));
        #[cfg(not(target_os = "android"))]
        tools.extend([
            Arc::new(background::ReadBackgroundOutputTool) as Arc<dyn Tool>,
            Arc::new(background::StopBackgroundTaskTool),
            Arc::new(background::ListBackgroundTasksTool),
            Arc::new(board_collab::BoardRequestReviewTool::new(board_coordinator.clone())),
            Arc::new(board_collab::BoardSubmitReviewTool::new(board_coordinator.clone())),
            Arc::new(board_collab::BoardListPeersTool::new(board_coordinator.clone())),
            Arc::new(board_collab::BoardLockTool::new(board_coordinator.clone())),
            Arc::new(computer_use::ComputerListWindowsTool),
            Arc::new(computer_use::ComputerCaptureTool),
            Arc::new(computer_use::ComputerInspectUiTool),
            Arc::new(computer_use::ComputerFocusWindowTool),
            Arc::new(computer_use::ComputerClickTool),
            Arc::new(computer_use::ComputerTypeTextTool),
            Arc::new(computer_use::ComputerPressKeyTool),
            Arc::new(computer_use::ComputerScrollTool),
            Arc::new(computer_use::ComputerLaunchAppTool),
        ]);
        #[cfg(target_os = "android")]
        tools.extend(phone_use::all_tools());
        Self {
            builtin: tools,
            custom: std::sync::RwLock::new(Vec::new()),
            media_runner,
            #[cfg(not(target_os = "android"))]
            board_coordinator,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_extra_builtins(mut self, extra: impl IntoIterator<Item = Arc<dyn Tool>>) -> Self {
        for tool in extra {
            if !self.builtin.iter().any(|existing| existing.name() == tool.name()) {
                self.builtin.push(tool);
            }
        }
        self
    }

    /// Bind the shared [`crate::board_collab::BoardCoordinator`] so built-in
    /// Kanban collaboration tools can launch/resolve reviews and manage locks.
    #[cfg(not(target_os = "android"))]
    pub fn attach_board_coordinator(&self, coord: Arc<crate::board_collab::BoardCoordinator>) {
        let _ = self.board_coordinator.set(coord);
    }

    /// Bind the shared [`crate::media::MediaRunner`] so built-in
    /// `generate_image` and `generate_video` tools can execute media jobs.
    pub fn attach_media_runner(&self, runner: Arc<crate::media::MediaRunner>) {
        let _ = self.media_runner.set(runner);
    }

    /// Replace the set of user-defined tools. Called at startup and after every
    /// create/update/delete so permission changes and deletions take effect
    /// without an app restart.
    pub fn set_custom_tools(&self, tools: Vec<Arc<dyn Tool>>) {
        *self.custom.write().unwrap() = tools;
    }

    pub fn definitions(&self) -> Vec<crate::provider::ToolDefinition> {
        let mut out = self.builtin_definitions();
        out.extend(self.custom_definitions());
        out
    }

    pub fn builtin_definitions(&self) -> Vec<crate::provider::ToolDefinition> {
        self.builtin
            .iter()
            .map(|t| crate::provider::ToolDefinition {
                name: t.name().to_string(),
                description: t.description().to_string(),
                parameters: t.parameters_schema(),
            })
            .collect()
    }

    pub fn builtin_definition(&self, name: &str) -> Option<crate::provider::ToolDefinition> {
        self.builtin
            .iter()
            .find(|t| t.name() == name)
            .map(|t| crate::provider::ToolDefinition {
                name: t.name().to_string(),
                description: t.description().to_string(),
                parameters: t.parameters_schema(),
            })
    }

    pub fn custom_definitions(&self) -> Vec<crate::provider::ToolDefinition> {
        self.custom
            .read()
            .unwrap()
            .iter()
            .map(|t| crate::provider::ToolDefinition {
                name: t.name().to_string(),
                description: t.description().to_string(),
                parameters: t.parameters_schema(),
            })
            .collect()
    }

    /// The built-in tools whose spec answers yes, in registry order. Built-ins
    /// only: a custom tool is the user's program and is never handed to an
    /// agent by a classification it did not make.
    pub fn builtin_names_where(&self, pred: impl Fn(&spec::ToolSpec) -> bool) -> Vec<&str> {
        self.builtin
            .iter()
            .filter(|t| pred(&t.spec()))
            .map(|t| t.name())
            .collect()
    }

    /// A built-in tool's spec, by name.
    pub fn builtin_spec(&self, name: &str) -> Option<spec::ToolSpec> {
        self.builtin.iter().find(|t| t.name() == name).map(|t| t.spec())
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        // Builtins first, so a custom tool can never shadow a builtin.
        if let Some(t) = self.builtin.iter().find(|t| t.name() == name) {
            return Some(t.clone());
        }
        self.custom.read().unwrap().iter().find(|t| t.name() == name).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_is_a_closed_contract() {
        assert_eq!(Permission::parse("always").unwrap(), Permission::Always);
        assert_eq!(Permission::parse("ask").unwrap(), Permission::Ask);
        assert_eq!(Permission::parse("never").unwrap(), Permission::Never);
        assert!(Permission::parse("future").is_err());
        assert!(Permission::parse(" Ask ").is_err());
    }

    fn ctx_roots(roots: Vec<AccessRoot>) -> ToolContext {
        ToolContext {
            working_directory: None,
            shell: ShellType::Bash,
            file_access: FileAccess::Roots(roots),
            project_id: None,
            conversation_id: None,
            turn_id: None,
            assistant_id: None,
            db: None,
            #[cfg(not(target_os = "android"))]
            sandbox_policy: crate::sandbox::CommandSandbox::UNCONFINED,
            #[cfg(not(target_os = "android"))]
            background: None,
            tool_secrets: HashMap::new(),
            cancel: tokio_util::sync::CancellationToken::new(),
            journal: None,
        }
    }

    fn real_root(prefix: &str, base: &str) -> AccessRoot {
        AccessRoot {
            virtual_prefix: prefix.to_string(),
            kind: RootKind::RealPath(PathBuf::from(base)),
        }
    }

    fn saf_root(prefix: &str, uri: &str) -> AccessRoot {
        AccessRoot {
            virtual_prefix: prefix.to_string(),
            kind: RootKind::SafTree {
                tree_uri: uri.to_string(),
            },
        }
    }

    fn unrestricted_context(dir: &std::path::Path) -> ToolContext {
        ToolContext {
            working_directory: Some(dir.to_string_lossy().to_string()),
            shell: ShellType::Bash,
            file_access: FileAccess::Unrestricted,
            project_id: None,
            conversation_id: None,
            turn_id: None,
            assistant_id: None,
            db: None,
            #[cfg(not(target_os = "android"))]
            sandbox_policy: crate::sandbox::CommandSandbox::UNCONFINED,
            #[cfg(not(target_os = "android"))]
            background: None,
            tool_secrets: HashMap::new(),
            cancel: tokio_util::sync::CancellationToken::new(),
            journal: None,
        }
    }

    #[test]
    fn unrestricted_outside_working_dir_denied() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext {
            working_directory: Some(dir.path().to_string_lossy().to_string()),
            shell: ShellType::Bash,
            file_access: FileAccess::Unrestricted,
            project_id: None,
            conversation_id: None,
            turn_id: None,
            assistant_id: None,
            db: None,
            #[cfg(not(target_os = "android"))]
            sandbox_policy: crate::sandbox::CommandSandbox::UNCONFINED,
            #[cfg(not(target_os = "android"))]
            background: None,
            tool_secrets: HashMap::new(),
            cancel: tokio_util::sync::CancellationToken::new(),
            journal: None,
        };
        assert!(ctx.resolve_and_validate("inside.txt").is_ok());
        assert!(ctx.resolve_and_validate("../outside.txt").is_err());
    }

    #[test]
    fn approved_external_access_is_scoped_to_a_derived_context() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = unrestricted_context(dir.path());
        let approved = ctx.with_approved_external_access();

        assert!(ctx.resolve_and_validate("../outside.txt").is_err());
        assert!(approved.resolve_and_validate("../outside.txt").is_ok());
        assert!(matches!(ctx.file_access, FileAccess::Unrestricted));
        assert!(matches!(approved.file_access, FileAccess::ApprovedExternal));
    }

    #[test]
    fn roots_real_path_maps_and_validates() {
        let ctx = ctx_roots(vec![real_root("/storage/emulated/0", "/storage/emulated/0")]);

        let t = ctx.resolve_and_validate("/storage/emulated/0/Download/a.txt").unwrap();
        assert_eq!(
            t,
            ResolvedTarget::Real(PathBuf::from("/storage/emulated/0").join("Download").join("a.txt"))
        );

        // .. escaping the root prefix is rejected
        assert!(
            ctx.resolve_and_validate("/storage/emulated/0/../../etc/passwd")
                .is_err()
        );
        // .. escaping the filesystem root entirely is rejected
        assert!(ctx.resolve_and_validate("/../etc/passwd").is_err());
        // relative paths are rejected in roots mode
        assert!(ctx.resolve_and_validate("Download/a.txt").is_err());
        // sibling prefix must not match (segment-wise comparison)
        let ctx2 = ctx_roots(vec![real_root("/sdcard", "/storage/emulated/0")]);
        assert!(ctx2.resolve_and_validate("/sdcard-evil/a.txt").is_err());
        assert!(ctx2.resolve_and_validate("/sdcard/a.txt").is_ok());
    }

    #[test]
    fn roots_inner_dotdot_stays_within_root() {
        let ctx = ctx_roots(vec![real_root("/sdcard", "/storage/emulated/0")]);
        let t = ctx.resolve_and_validate("/sdcard/Download/../Pictures/b.jpg").unwrap();
        assert_eq!(
            t,
            ResolvedTarget::Real(PathBuf::from("/storage/emulated/0").join("Pictures").join("b.jpg"))
        );
    }

    #[test]
    fn roots_saf_tree_extracts_rel() {
        let ctx = ctx_roots(vec![saf_root("/saf/Download", "content://tree/primary%3ADownload")]);
        let t = ctx.resolve_and_validate("/saf/Download/sub/a.txt").unwrap();
        assert_eq!(
            t,
            ResolvedTarget::Saf {
                tree_uri: "content://tree/primary%3ADownload".to_string(),
                rel: "sub/a.txt".to_string(),
                display: "/saf/Download/sub/a.txt".to_string(),
            }
        );
        assert!(ctx.resolve_and_validate("/saf/Other/a.txt").is_err());
    }

    #[test]
    fn roots_empty_denies_everything() {
        let ctx = ctx_roots(vec![]);
        assert!(ctx.resolve_and_validate("/anything").is_err());
    }

    #[test]
    fn is_access_root_detects_roots_only() {
        let ctx = ctx_roots(vec![real_root("/sdcard", "/storage/emulated/0")]);
        assert!(ctx.is_access_root("/sdcard"));
        assert!(ctx.is_access_root("/sdcard/"));
        assert!(ctx.is_access_root("/sdcard/Download/.."));
        assert!(!ctx.is_access_root("/sdcard/Download"));
        assert!(!ctx.is_access_root("/other"));
    }

    #[test]
    fn shell_type_accepts_only_canonical_values() {
        assert_eq!(ShellType::parse("bash"), Ok(ShellType::Bash));
        assert_eq!(ShellType::parse("powershell"), Ok(ShellType::PowerShell));
        assert_eq!(ShellType::parse("cmd"), Ok(ShellType::Cmd));
        for value in ["", "power_shell", "Bash", " bash"] {
            assert!(ShellType::parse(value).is_err(), "accepted {value:?}");
        }
    }
}
