//! Deciding an approval without waking anybody up.
//!
//! `tools::reach` already answers most of the question: reading inside the
//! project never asks, writing inside it asks until the user opens
//! accept-edits, and the paths that arrange for code to run later always ask.
//! What is left over is narrow and genuinely uncertain — a path outside the
//! project, a shell command, an MCP tool nobody can introspect, a sandbox
//! escalation — and today all of it costs a card and a wait. On the desktop
//! that is an interruption every few turns. In a QQ group there is nobody
//! holding the phone, so those approvals mostly end in a timeout, which is the
//! same as the feature not existing.
//!
//! So: a second model looks at the action and answers for the user. This is a
//! **decorator over [`Approvals`]**, not a change to the loop — `turn.rs` asks
//! the same port in the same six places and never learns that some of the
//! answers were not typed by a person.
//!
//! Three rules hold the design together, and each of them is a way this can be
//! got wrong rather than a preference:
//!
//! 1. **An unreadable answer is not a denial.** Timeouts, refused connections,
//!    a model that returns prose — none of those are evidence about the action.
//!    Where somebody is watching, they fall back to the card that would have
//!    been drawn anyway; where nobody is (`unattended`), they deny, because a
//!    permission prompt that proceeds when nobody answered is not a permission
//!    prompt. This is the exact inverse of `hooks/`, which fails *open* — a
//!    missed code review costs one missed code review, while a wrongly-granted
//!    `run_command` costs whatever the command does.
//! 2. **`ask_user` and the mode transitions are never answered here.** A
//!    `Response` is the answer to a question, and only `ask_user` asked one;
//!    entering or leaving plan mode is the user being shown something, not a
//!    permission being checked. Both go straight through to whoever is behind
//!    this.
//! 3. **A reviewer that keeps refusing stops being consulted.** Denials in a
//!    row mean the model is working around the refusal rather than accepting
//!    it, and every attempt costs another review. The circuit breaker exists so
//!    that spends a bounded amount of the user's money before it stops.

mod assessment;
mod investigate;
mod projection;

use std::collections::HashSet;
use std::sync::Mutex;

pub use assessment::{Assessment, AuthLevel, Outcome, Read, RiskLevel};

use crate::agent::engine::{ApprovalDecision, Approvals};
use crate::db::models::message::MessageUsage;
use crate::db::sea::DbErr;
use crate::db::sea::cap::Snapshot;
use crate::db::sea::ops as sea_ops;
use crate::events::{
    ApprovalRetryKind, AutoReviewAuthorization, AutoReviewEvidence, AutoReviewOutcome as EventOutcome, AutoReviewRisk,
    AutoReviewStage, AutoReviewVerdict, ChatStreamEvent,
};
use crate::provider::{ChatMessage, TokenUsage, ToolCall};
use crate::services::Services;

/// The policy the reviewer is briefed with, before the user's own additions.
const POLICY: &str = include_str!("policy.md");

/// Long enough for a slow local model, short enough that a wedged endpoint does
/// not read as the app hanging. Codex allows 90s for a reviewer that may run a
/// dozen tool calls; the first pass here makes exactly one request.
const FIRST_PASS_TIMEOUT_SECS: u64 = 45;

/// Denials in a row before the reviewer stops being consulted at all. Codex's
/// number, and for its reason: three refusals is a model working around the
/// refusal rather than accepting it.
const MAX_CONSECUTIVE_DENIALS: u32 = 3;
/// Denials in one turn, however they are spaced. A turn that has been refused
/// this many times is not going to finish.
const MAX_DENIALS_PER_TURN: u32 = 10;

/// Tool-family scopes that can be configured to pause and ask the user when
/// the automatic reviewer returns `Outcome::Deny` (instead of refusing outright).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DenyAskScope {
    /// Regular chat / coding / MCP / custom tools.
    Chat,
    /// Desktop Computer Use tools (`computer_*`).
    ComputerUse,
    /// Mobile Phone Use tools (`phone_*`).
    PhoneUse,
}

impl DenyAskScope {
    pub const ALL: [Self; 3] = [Self::Chat, Self::ComputerUse, Self::PhoneUse];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::ComputerUse => "computer_use",
            Self::PhoneUse => "phone_use",
        }
    }

    pub fn for_tool(tool_name: &str) -> Self {
        if tool_name.starts_with("computer_") {
            Self::ComputerUse
        } else if tool_name.starts_with("phone_") {
            Self::PhoneUse
        } else {
            Self::Chat
        }
    }
}

pub fn parse_deny_ask_scopes(raw: &str) -> Result<Vec<DenyAskScope>, String> {
    let parsed: Vec<DenyAskScope> = serde_json::from_str(raw)
        .map_err(|error| format!("preference autoreview.ask_user_on_deny_scopes is invalid JSON array: {error}"))?;
    Ok(dedupe_scopes(parsed))
}

pub fn encode_deny_ask_scopes(scopes: &[DenyAskScope]) -> Result<String, String> {
    let canonical = dedupe_scopes(scopes.iter().copied());
    serde_json::to_string(&canonical)
        .map_err(|error| format!("failed to serialize autoreview.ask_user_on_deny_scopes: {error}"))
}

fn dedupe_scopes(scopes: impl IntoIterator<Item = DenyAskScope>) -> Vec<DenyAskScope> {
    let mut out = Vec::new();
    for scope in scopes {
        if !out.contains(&scope) {
            out.push(scope);
        }
    }
    out
}

/// What the user configured. Read once when the turn starts: a setting that
/// changed mid-turn would mean two halves of one turn judged by different rules.
#[derive(Debug, Clone)]
pub struct Settings {
    pub enabled: bool,
    /// `provider:model`, the same shape `hooks.review_model` uses.
    pub model: Option<String>,
    /// Whether a first pass that is unsure may spend a second, tool-using one.
    pub escalate: bool,
    /// When true and an interactive UI is present (`!unattended`), a reviewer
    /// `Outcome::Deny` on a tool whose scope is listed in
    /// `ask_user_on_deny_scopes` hands the decision to the user instead of
    /// refusing immediately.
    pub ask_user_on_deny: bool,
    /// Which tool families pause for human confirmation when `ask_user_on_deny`
    /// is enabled.
    pub ask_user_on_deny_scopes: Vec<DenyAskScope>,
    pub allow_rules: String,
    pub deny_rules: String,
    pub environment: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: false,
            model: None,
            escalate: false,
            ask_user_on_deny: false,
            ask_user_on_deny_scopes: DenyAskScope::ALL.to_vec(),
            allow_rules: String::new(),
            deny_rules: String::new(),
            environment: String::new(),
        }
    }
}

impl Settings {
    /// `autoreview.*`, read straight from preferences, in one snapshot.
    pub async fn read_in(db: &impl Snapshot) -> Result<Self, String> {
        let read = async |key: &str| {
            sea_ops::preference::get(db, key)
                .await
                .map_err(|error| format!("failed to read preference {key}: {error}"))
        };
        let enabled = parse_stored_bool("autoreview.enabled", read("autoreview.enabled").await?, false)?;
        let model = read("autoreview.model").await?.filter(|m| !m.trim().is_empty());
        // Defaults on: the escalating pass is what keeps false denials
        // from making the whole mode unusable, and it only runs when the
        // cheap pass was not sure.
        let escalate = parse_stored_bool("autoreview.escalate", read("autoreview.escalate").await?, true)?;
        let ask_user_on_deny = parse_stored_bool(
            "autoreview.ask_user_on_deny",
            read("autoreview.ask_user_on_deny").await?,
            false,
        )?;
        let ask_user_on_deny_scopes = match read("autoreview.ask_user_on_deny_scopes").await? {
            None => DenyAskScope::ALL.to_vec(),
            Some(raw) => parse_deny_ask_scopes(&raw)?,
        };
        Ok(Settings {
            enabled,
            model,
            escalate,
            ask_user_on_deny,
            ask_user_on_deny_scopes,
            allow_rules: read("autoreview.allow_rules").await?.unwrap_or_default(),
            deny_rules: read("autoreview.deny_rules").await?.unwrap_or_default(),
            environment: read("autoreview.environment").await?.unwrap_or_default(),
        })
    }
}

fn parse_stored_bool(key: &str, raw: Option<String>, default: bool) -> Result<bool, String> {
    match raw.as_deref() {
        None => Ok(default),
        Some("true") => Ok(true),
        Some("false") => Ok(false),
        Some(value) => Err(format!("preference {key} must be 'true' or 'false', got {value:?}")),
    }
}

/// Who can type into the reviewed conversation. Supplied explicitly by the
/// caller so `auto_review` never peeks at platform-specific preference keys.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ReviewParty {
    #[default]
    Single,
    Multi {
        authorized_senders: Vec<i64>,
    },
}

/// Where the turn being reviewed is running.
pub struct Context {
    pub services: Services,
    pub conversation_id: String,
    pub turn_id: String,
    /// The project root, when the conversation has one. The policy leans on it
    /// heavily — "inside the project" is most of what separates routine from
    /// not — and its absence is itself a fact worth telling the reviewer.
    pub working_directory: Option<String>,
    /// The reviewed turn's own file boundary. The escalating pass runs inside
    /// it and never outside — see `investigate::context`.
    pub file_access: crate::tools::FileAccess,
    /// Single-user or multi-party speaker trust boundary.
    pub party: ReviewParty,
    /// True when nothing would be drawn if this fell back to asking.
    pub unattended: bool,
    /// Review even when the desktop toggle is off.
    pub force_review: bool,
    /// Optional fallback `provider:model` when `autoreview.model` is unset.
    pub review_model_fallback: Option<String>,
    /// Tool names that refuse when the reviewer produces no verdict, even if a
    /// card could be drawn.
    pub fail_closed: HashSet<String>,
    /// Tool names explicitly configured as `request_approve`: bypass automatic
    /// LLM review completely and always forward straight to human approval.
    pub request_approve: HashSet<String>,
    /// Tool scopes that should always pause and ask the user when the reviewer
    /// returns `Outcome::Deny` (even if global `autoreview.ask_user_on_deny` is
    /// false), e.g. Android Voice Assist routing high-risk `PhoneUse` denials
    /// to `QuickInteractActivity`.
    pub force_ask_user_on_deny_scopes: Vec<DenyAskScope>,
    /// Additional policy clauses supplied by active mixins or external plugins.
    pub policy_addenda: Vec<String>,
}

/// Whether this wrapper should actually review. Force-review still constructs
/// an active wrapper when no model is named, so [`refuses_on_miss`] can deny
/// `fail_closed` tools instead of becoming a Y card.
pub(crate) fn activate_settings(
    mut settings: Settings,
    force_review: bool,
    fallback: Option<String>,
) -> Option<Settings> {
    let named = |model: &Option<String>| {
        model
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .is_some()
    };
    if force_review {
        if !named(&settings.model) {
            settings.model = fallback.filter(|model| !model.trim().is_empty());
        }
        return Some(settings);
    }
    if !settings.enabled || !named(&settings.model) {
        None
    } else {
        Some(settings)
    }
}

pub(crate) fn refuses_on_miss(unattended: bool, fail_closed: &HashSet<String>, name: &str) -> bool {
    unattended || fail_closed.contains(name)
}

pub(crate) fn should_ask_user_on_deny(
    settings: &Settings,
    unattended: bool,
    fail_closed: &HashSet<String>,
    force_ask_scopes: &[DenyAskScope],
    tool_name: &str,
) -> bool {
    if unattended || fail_closed.contains(tool_name) {
        return false;
    }
    let scope = DenyAskScope::for_tool(tool_name);
    if force_ask_scopes.contains(&scope) {
        return true;
    }
    if !settings.ask_user_on_deny {
        return false;
    }
    settings.ask_user_on_deny_scopes.contains(&scope)
}

#[derive(Debug, Default)]
struct Circuit {
    consecutive: u32,
    total: u32,
    tripped: bool,
}

impl Circuit {
    /// Returns whether this denial is the one that trips the breaker.
    fn denied(&mut self) -> bool {
        self.consecutive += 1;
        self.total += 1;
        if !self.tripped && (self.consecutive >= MAX_CONSECUTIVE_DENIALS || self.total >= MAX_DENIALS_PER_TURN) {
            self.tripped = true;
            return true;
        }
        false
    }

    fn allowed(&mut self) {
        self.consecutive = 0;
    }
}

/// An asker with automatic review in front of it — or, when the feature is off,
/// the same asker with nothing in front of it.
///
/// Borrows rather than owning, because the thing it wraps borrows too:
/// `ChatApprovals` holds the callback OneBot answers through, so no
/// implementation of this port is `'static` and `Arc<dyn Approvals>` cannot
/// hold one. It is a stack value living exactly as long as the turn, which is
/// what `TurnPorts` wants anyway.
pub struct AutoReviewed<'a> {
    inner: &'a dyn Approvals,
    /// `None` when the feature is off or unconfigured. Every call then goes
    /// straight through, which is why the call sites do not branch.
    active: Option<Active>,
}

struct Active {
    settings: Settings,
    context: Context,
    circuit: Mutex<Circuit>,
}

impl<'a> AutoReviewed<'a> {
    /// A wrapper that reviews nothing, for a runner that has no [`Services`] to
    /// review with.
    pub fn inert(inner: &'a dyn Approvals) -> Self {
        AutoReviewed { inner, active: None }
    }

    /// Put automatic review in front of an asker, or don't.
    pub async fn wrap(inner: &'a dyn Approvals, context: Context) -> Result<Self, String> {
        let force_review = context.force_review;
        let fallback = context.review_model_fallback.clone();
        let read = context
            .services
            .db
            .read(async |tx| {
                let settings = match Settings::read_in(tx).await {
                    Ok(settings) => settings,
                    Err(error) => return Ok::<_, DbErr>(Err(error)),
                };
                Ok(Ok(activate_settings(settings, force_review, fallback.clone())))
            })
            .await
            .map_err(|error| format!("failed to read the auto-review settings: {error}"))??;
        let Some(settings) = read else {
            return Ok(AutoReviewed { inner, active: None });
        };
        Ok(AutoReviewed {
            inner,
            active: Some(Active {
                settings,
                context,
                circuit: Mutex::new(Circuit::default()),
            }),
        })
    }

    /// Tool calls this never answers on the user's behalf.
    ///
    /// `ask_user` because its answer is a `Response` — the words themselves are
    /// what the model gets back — and nothing here has words to give. The mode
    /// transitions because entering or leaving plan mode is the user being
    /// shown a plan, not a permission being checked; a reviewer that approved
    /// `exit_plan` would be agreeing to a plan on their behalf.
    ///
    /// `agent::denied` passes the same calls through, for the same reasons, by
    /// calling this rather than keeping a copy.
    pub(crate) fn passthrough(name: &str) -> bool {
        name == crate::tools::ask_user::ASK_USER_TOOL || crate::agent::modes::transition_tools().any(|t| t == name)
    }

    /// High-risk tools that must NEVER be auto-approved by an LLM reviewer,
    /// even when Auto-Review is enabled. Interactive sessions forward directly
    /// to the human approval card; unattended sessions hard-deny.
    ///
    /// Kept separate from [`Self::passthrough`] so `DeniedMemory` still
    /// remembers repeated identical refusals in the same turn.
    pub(crate) fn requires_human_approval(name: &str) -> bool {
        name == crate::tools::app_db::MUTATE_APP_DB_TOOL
    }
}

impl Active {
    /// Tell whoever is watching that the reviewer refused, or gave up.
    ///
    /// Best-effort on purpose: this is commentary beside a decision that has
    /// already been made, so a closed window must not turn it into a failure.
    /// The verdict itself is on the message row, which survives a reload.
    fn announce(&self, message_id: &str, call: &ToolCall, verdict: &AutoReviewVerdict) {
        let _ = self.context.services.events.emit_chat(ChatStreamEvent::AutoReview {
            conversation_id: self.context.conversation_id.clone(),
            turn_id: self.context.turn_id.clone(),
            // The pair, not the call id alone: provider call ids repeat, so it
            // is the message plus the call that identifies a card.
            message_id: message_id.to_string(),
            call_id: call.id.clone(),
            tool_name: call.name.clone(),
            verdict: verdict.clone(),
        });
    }

    /// The reviewer's own brief: the shared policy plus plugin addenda and user rules.
    fn system_prompt(&self) -> String {
        let section = |tag: &str, body: &str, prompt: String| {
            let body = body.trim();
            if body.is_empty() {
                return prompt;
            }
            prompt.replace(&format!("<{tag}>\n</{tag}>"), &format!("<{tag}>\n{body}\n</{tag}>"))
        };
        let addenda = self
            .context
            .policy_addenda
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        let prompt = POLICY.to_string();
        let prompt = section("plugin_policy_addenda", &addenda, prompt);
        let prompt = section("user_environment", &self.settings.environment, prompt);
        let prompt = section("user_allow_rules", &self.settings.allow_rules, prompt);
        section("user_deny_rules", &self.settings.deny_rules, prompt)
    }

    /// Everything the reviewer is shown, assembled from the database.
    async fn scene_text(&self, call: &ToolCall, retry_reason: Option<&str>) -> Result<String, String> {
        let id = &self.context.conversation_id;
        let history = self
            .context
            .services
            .db
            .read(async |tx| {
                let Some(conversation) = sea_ops::conversation::get(tx, id).await? else {
                    return Ok(Err(format!(
                        "failed to load conversation {id} for auto review: no such conversation"
                    )));
                };
                let messages = sea_ops::message::list(tx, id).await?;
                Ok::<_, DbErr>(Ok(sea_ops::message::active_context(
                    &messages,
                    conversation.head_message_id.as_deref(),
                )))
            })
            .await
            .map_err(|error| format!("failed to load conversation {id} for auto review: {error}"))??;

        let live = history.live();
        let party = match &self.context.party {
            ReviewParty::Single => projection::Party::Single,
            ReviewParty::Multi { authorized_senders } => projection::Party::Multi {
                admins: authorized_senders,
            },
        };
        let verified_device_target = match DenyAskScope::for_tool(&call.name) {
            DenyAskScope::PhoneUse => {
                let parsed_args = serde_json::from_str::<serde_json::Value>(&call.arguments)
                    .unwrap_or_else(|_| serde_json::Value::Object(serde_json::Map::new()));
                let probed = match crate::phone_use::current_driver() {
                    Ok(driver) => match tokio::time::timeout(
                        std::time::Duration::from_millis(400),
                        crate::phone_use::inspect_target_for_review(driver.as_ref(), &call.name, &parsed_args),
                    )
                    .await
                    {
                        Ok(value) => value,
                        Err(_) => serde_json::json!({
                            "status": "unavailable",
                            "reason": "device target inspection timed out after 400ms",
                        }),
                    },
                    Err(reason) => serde_json::json!({
                        "status": "unavailable",
                        "reason": reason,
                    }),
                };
                Some(probed)
            }
            DenyAskScope::ComputerUse => {
                let parsed_args = serde_json::from_str::<serde_json::Value>(&call.arguments)
                    .unwrap_or_else(|_| serde_json::Value::Object(serde_json::Map::new()));
                probe_computer_target_for_review(&call.name, &parsed_args).await
            }
            DenyAskScope::Chat => None,
        };

        projection::render(
            &projection::Scene {
                history: live,
                party,
                working_directory: self.context.working_directory.as_deref(),
                retry_reason,
                verified_device_target: verified_device_target.as_ref(),
            },
            call,
        )
    }

    /// One review, start to finish. `Err` is anything that stopped it from
    /// producing a verdict — never a verdict of its own.
    async fn try_fast_allow_device_navigation(&self, call: &ToolCall) -> Option<(&'static str, &'static str)> {
        let scope = DenyAskScope::for_tool(&call.name);
        let parsed_args = serde_json::from_str::<serde_json::Value>(&call.arguments)
            .unwrap_or_else(|_| serde_json::Value::Object(serde_json::Map::new()));
        match scope {
            DenyAskScope::PhoneUse => {
                if call.name != "phone_tap" {
                    return classify_safe_phone_navigation(&call.name, &parsed_args, None)
                        .map(|r| (r, "policy:phone-navigation-fast-path"));
                }
                // For `phone_tap`, require live OS-verified target semantics so the
                // model can never mislabel a Pay/Send/Redeem button as harmless.
                let driver = crate::phone_use::current_driver().ok()?;
                let verified = tokio::time::timeout(
                    std::time::Duration::from_millis(350),
                    crate::phone_use::inspect_target_for_review(driver.as_ref(), &call.name, &parsed_args),
                )
                .await
                .ok()?;
                classify_safe_phone_navigation(&call.name, &parsed_args, Some(&verified))
                    .map(|r| (r, "policy:phone-navigation-fast-path"))
            }
            DenyAskScope::ComputerUse => {
                if call.name != "computer_click" {
                    return classify_safe_computer_navigation(&call.name, &parsed_args, None)
                        .map(|r| (r, "policy:computer-navigation-fast-path"));
                }
                let verified = probe_computer_target_for_review(&call.name, &parsed_args).await?;
                classify_safe_computer_navigation(&call.name, &parsed_args, Some(&verified))
                    .map(|r| (r, "policy:computer-navigation-fast-path"))
            }
            DenyAskScope::Chat => None,
        }
    }

    async fn review(&self, message_id: &str, call: &ToolCall, retry_reason: Option<&str>) -> Result<Verdict, String> {
        let model = self.settings.model.as_deref().ok_or("no review model configured")?;
        let (provider_id, model_id) = model
            .split_once(':')
            .ok_or_else(|| format!("`{model}` is not a provider:model pair"))?;

        let services = &self.context.services;
        let resolved = crate::agent::resolve_with_overrides(
            &services.secrets,
            &services.db,
            None,
            Some(model_id.to_string()),
            Some(provider_id),
        )
        .await?;

        let params = crate::agent::resolve_turn_params(
            &services.db,
            crate::agent::TurnParamsResolveRequest {
                assistant: None,
                provider_id: Some(&resolved.provider_id),
                provider_type: &resolved.provider_type,
                api_format: &resolved.api_format,

                transport_profile: &resolved.transport_profile,
                codex_request_shape: resolved.codex_request_shape,
                codex_request_kind: crate::provider::codex_metadata::CodexRequestKind::Review,
                codex_thread_source: crate::provider::codex_metadata::CodexThreadSource::User,
                model: &resolved.model,
                thinking_level: None,
                fast: false,
            },
        )
        .await?;

        // Zero temperature and no reasoning budget: this is a classification,
        // and a review paid for in thinking tokens on every tool call is one
        // the user turns off. The escalating pass is where depth is bought.
        let mut chat_params = crate::agent::without_thinking(params.params.clone());
        chat_params.temperature = Some(0.0);

        let provider = crate::provider::registry::create_provider(resolved.wire())?;

        let scene = self.scene_text(call, retry_reason).await?;
        let messages = vec![system(&self.system_prompt()), ChatMessage::user(&scene)];

        let asked = provider.chat_with_tools(messages.clone(), vec![], chat_params.clone());
        let first = tokio::time::timeout(std::time::Duration::from_secs(FIRST_PASS_TIMEOUT_SECS), asked)
            .await
            .map_err(|_| format!("审查在 {FIRST_PASS_TIMEOUT_SECS}s 内没有返回"))?
            .map_err(|e| e.to_string())?;

        let mut usage = usage_of(first.usage.as_ref());
        let mut peak_prompt = usage.input_tokens;
        let mut stage = AutoReviewStage::Quick;
        let mut evidence: Vec<AutoReviewEvidence> = Vec::new();

        let read = assessment::parse(&first.text);
        // Escalate on anything the quick pass did not settle: a denial (the
        // false positives are what make this mode unusable), a dangerous
        // allow, and an answer nobody could read. Each of those is a question
        // the reviewer could answer for itself by looking at the repository.
        let settled = matches!(&read, Read::Verdict(a) if a.settled());
        let read = if settled || !self.settings.escalate {
            read
        } else {
            stage = AutoReviewStage::Investigate;
            let deeper = investigate::run(investigate::Job {
                services: &self.context.services,
                provider: provider.as_ref(),
                params: chat_params,
                system_prompt: self.system_prompt(),
                scene: &scene,
                working_directory: self.context.working_directory.as_deref(),
                file_access: &self.context.file_access,
                turn_id: &self.context.turn_id,
                conversation_id: &self.context.conversation_id,
            })
            .await;
            usage = add(usage, deeper.usage);
            peak_prompt = peak(peak_prompt, deeper.peak_prompt);
            evidence = deeper.evidence;
            match deeper.read {
                // The deep pass could not answer either. Keep whatever the
                // quick one said rather than throwing away a readable verdict.
                Read::Unreadable(_) => read,
                answered => answered,
            }
        };

        Ok(Verdict {
            read,
            stage,
            usage,
            peak_prompt,
            evidence,
            model: model.to_string(),
            provider_id: resolved.provider_id,
            provider_name: resolved.provider_name,
            model_id: resolved.model,
            message_id: message_id.to_string(),
        })
    }

    /// File the verdict against the message, and what it cost against the log.
    ///
    /// Neither failure stops anything: the decision has already been made, and
    /// refusing to act on it because a bookkeeping write failed would turn a
    /// database hiccup into a stuck turn.
    async fn record(&self, call: &ToolCall, verdict: &Verdict, stored_verdict: AutoReviewVerdict) {
        let (message_id, call_id) = (verdict.message_id.as_str(), call.id.as_str());
        let cost = verdict;
        let conversation_id = self.context.conversation_id.as_str();
        let turn_id = self.context.turn_id.as_str();
        let summary = summary_of(&verdict.read);

        // One transaction, each write in a savepoint of its own: either can
        // fail without taking the other with it.
        let written = self
            .context
            .services
            .db
            .write(async |tx| {
                if let Err(e) = tx
                    .nested(async |tx| {
                        sea_ops::message::record_auto_review(tx, message_id, call_id, &stored_verdict).await
                    })
                    .await
                {
                    tracing::warn!(error = %e, "could not file the auto-review verdict");
                }
                let side = crate::db::sea::ops::audit::SideRequestCost {
                    role: crate::db::sea::ops::audit::AUTO_REVIEW_ROLE,
                    message_id,
                    conversation_id,
                    turn_id: Some(turn_id),
                    provider_id: Some(&cost.provider_id),
                    provider_name: Some(&cost.provider_name),
                    model_id: Some(&cost.model_id),
                    usage: cost.usage,
                    peak_prompt_tokens: cost.peak_prompt,
                    summary: &summary,
                };
                if let Err(e) = tx
                    .nested(async |tx| sea_ops::audit::record_side_request(tx, side).await)
                    .await
                {
                    tracing::warn!(error = %e, "could not record what the auto review cost");
                }
                Ok::<_, DbErr>(())
            })
            .await;
        if let Err(e) = written {
            tracing::warn!(error = %e, "could not file the auto review");
        }
    }
}

/// A finished review, with everything needed to file it.
#[derive(Debug, Clone)]
struct Verdict {
    read: Read,
    stage: AutoReviewStage,
    usage: MessageUsage,
    /// The largest single round's prompt, for choosing a price tier. Never
    /// the sum in `usage` — see `ReviewCost::peak_prompt_tokens`.
    peak_prompt: Option<i32>,
    evidence: Vec<AutoReviewEvidence>,
    model: String,
    provider_id: String,
    provider_name: String,
    model_id: String,
    message_id: String,
}

impl Verdict {
    fn event_verdict(&self) -> AutoReviewVerdict {
        let (outcome, risk, authorization, rationale) = match &self.read {
            Read::Verdict(a) => (
                match a.outcome {
                    Outcome::Allow => EventOutcome::Allow,
                    Outcome::Deny => EventOutcome::Deny,
                },
                Some(match a.risk {
                    RiskLevel::Low => AutoReviewRisk::Low,
                    RiskLevel::Medium => AutoReviewRisk::Medium,
                    RiskLevel::High => AutoReviewRisk::High,
                    RiskLevel::Critical => AutoReviewRisk::Critical,
                }),
                Some(match a.authorization {
                    AuthLevel::Unknown => AutoReviewAuthorization::Unknown,
                    AuthLevel::Low => AutoReviewAuthorization::Low,
                    AuthLevel::Medium => AutoReviewAuthorization::Medium,
                    AuthLevel::High => AutoReviewAuthorization::High,
                }),
                Some(a.rationale.clone()),
            ),
            Read::Unreadable(why) => (EventOutcome::Unreadable, None, None, Some((*why).to_string())),
        };
        AutoReviewVerdict {
            outcome,
            risk,
            authorization,
            rationale,
            stage: Some(self.stage),
            model: Some(self.model.clone()),
            evidence: self.evidence.clone(),
        }
    }
}

/// Chinese substrings on a Phone Use target label, resource id, or action
/// description that indicate financial, destructive, messaging, redemption,
/// submission, or permission-grant side effects.
const SENSITIVE_PHONE_ZH_KEYWORDS: &[&str] = &[
    // Financial / commerce / redemption
    "支付",
    "付款",
    "买单",
    "下单",
    "结算",
    "提交订单",
    "转账",
    "充值",
    "提现",
    "打款",
    "核销",
    "去使用",
    "立即使用",
    "兑换",
    "购买",
    "立即购买",
    "抢购",
    "去抢购",
    "立即抢购",
    "开通",
    "订阅",
    "续费",
    "领券",
    "预约",
    "退款",
    "取消订单",
    // Destructive / account / system state
    "删除",
    "清空",
    "移除",
    "卸载",
    "注销",
    "退出登录",
    "解绑",
    "绑定",
    "修改密码",
    "重置",
    "格式化",
    "恢复出厂",
    "关闭",
    "停用",
    // Outbound communication / publishing
    "发送",
    "发布",
    "评论",
    "回复",
    "转发",
    "分享",
    "拨打",
    "呼叫",
    "通话",
    "发消息",
    "发动态",
    // Permissions / confirmations / submits
    "允许",
    "授权",
    "同意",
    "确认",
    "确定",
    "继续",
    "提交",
    "保存",
    "完成",
    "下一步",
];

/// English tokens (matched on whole ASCII identifier/word tokens so `tab_orders`
/// or `callback` never false-positive, while `btn_pay` / `btn_delete` match).
const SENSITIVE_PHONE_EN_TOKENS: &[&str] = &[
    "pay",
    "payment",
    "purchase",
    "buy",
    "checkout",
    "transfer",
    "withdraw",
    "redeem",
    "subscribe",
    "renew",
    "refund",
    "delete",
    "remove",
    "clear",
    "uninstall",
    "logout",
    "signout",
    "unbind",
    "reset",
    "send",
    "post",
    "publish",
    "reply",
    "comment",
    "share",
    "call",
    "dial",
    "allow",
    "grant",
    "accept",
    "agree",
    "confirm",
    "submit",
    "save",
];

fn contains_sensitive_phone_keyword(text: &str) -> bool {
    let lower = text.trim().to_lowercase();
    if lower.is_empty() {
        return false;
    }
    if SENSITIVE_PHONE_ZH_KEYWORDS.iter().any(|kw| lower.contains(kw)) {
        return true;
    }
    lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|tok| !tok.is_empty())
        .any(|tok| SENSITIVE_PHONE_EN_TOKENS.contains(&tok))
}

/// Deterministic 0ms safety classifier for purely navigational Phone Use calls.
///
/// Returns `Some(rationale)` ONLY when the call is provably read-only /
/// navigational (scrolling, app launch, back/home/recents, or a short tap on an
/// OS-verified control with an explicit, non-sensitive label). Returns `None`
/// for every text input, `enter` key, unverified/unlabelled tap, long-press, or
/// sensitive label so those always go through full Auto-Review LLM inspection.
pub(crate) fn classify_safe_phone_navigation(
    tool_name: &str,
    args: &serde_json::Value,
    verified_target: Option<&serde_json::Value>,
) -> Option<&'static str> {
    let desc = args
        .get("description")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    if contains_sensitive_phone_keyword(desc) {
        return None;
    }
    match tool_name {
        "phone_swipe" => Some("纯屏幕滚动浏览，无破坏性或资金副作用"),
        "phone_launch_app" => Some("仅打开已安装应用，不产生数据修改或资金操作"),
        "phone_press_key" => match args.get("key").and_then(serde_json::Value::as_str) {
            Some("back" | "home" | "recents") => Some("系统导航键（返回/主页/多任务），无破坏性操作"),
            _ => None,
        },
        "phone_tap" => {
            if args.get("long_press_ms").and_then(serde_json::Value::as_u64).is_some() {
                return None;
            }
            let verified = verified_target?;
            if verified.get("status").and_then(serde_json::Value::as_str) != Some("verified") {
                return None;
            }
            let target = verified.get("target_element")?;
            let text = target
                .get("text")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .trim();
            let content_desc = target
                .get("content_desc")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .trim();
            let res_id = target
                .get("resource_id")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .trim();
            // Require at least one explicit human-readable label on the live node;
            // unlabelled icon/canvas taps always go to the LLM reviewer.
            if text.is_empty() && content_desc.is_empty() {
                return None;
            }
            // Never fast-allow taps on system permission/installer dialogs.
            let fg = verified
                .get("foreground_package")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            if fg.contains("permissioncontroller") || fg.contains("packageinstaller") {
                return None;
            }
            if contains_sensitive_phone_keyword(text)
                || contains_sensitive_phone_keyword(content_desc)
                || contains_sensitive_phone_keyword(res_id)
            {
                return None;
            }
            Some("已核验目标控件为常规导航/查看项，无资金或破坏性操作")
        }
        _ => None,
    }
}

#[cfg(target_os = "android")]
async fn probe_computer_target_for_review(_tool_name: &str, _args: &serde_json::Value) -> Option<serde_json::Value> {
    None
}

#[cfg(not(target_os = "android"))]
async fn probe_computer_target_for_review(tool_name: &str, args: &serde_json::Value) -> Option<serde_json::Value> {
    if !matches!(tool_name, "computer_click" | "computer_type_text" | "computer_scroll") {
        return None;
    }
    let hwnd = args.get("hwnd").and_then(serde_json::Value::as_i64)?;
    let expected_process = args
        .get("expected_process")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .to_string();
    let x = args.get("x").and_then(serde_json::Value::as_i64).map(|v| v as i32);
    let y = args.get("y").and_then(serde_json::Value::as_i64).map(|v| v as i32);
    let element_id = args
        .get("element_id")
        .and_then(serde_json::Value::as_u64)
        .map(|v| v as usize);
    // domain-default: coord_space defaults to window-relative coordinates.
    let coord_space = match args.get("coord_space").and_then(serde_json::Value::as_str) {
        Some("screen") => crate::computer_use::CoordSpace::Screen,
        _ => crate::computer_use::CoordSpace::Window,
    };
    let task = tokio::task::spawn_blocking(move || {
        crate::computer_use::inspect_target_for_review(hwnd, &expected_process, x, y, coord_space, element_id)
    });
    match tokio::time::timeout(std::time::Duration::from_millis(350), task).await {
        Ok(Ok(value)) => Some(value),
        Ok(Err(e)) => Some(serde_json::json!({
            "status": "unavailable",
            "reason": format!("computer target probe worker failed: {e}"),
        })),
        Err(_) => Some(serde_json::json!({
            "status": "unavailable",
            "reason": "computer target probe timed out after 350ms",
        })),
    }
}

/// Deterministic 0ms safety classifier for purely navigational desktop Computer
/// Use calls (scrolling, focusing, launching apps, pure navigation single keys,
/// and left-clicks on OS-verified non-sensitive UIA controls).
pub(crate) fn classify_safe_computer_navigation(
    tool_name: &str,
    args: &serde_json::Value,
    verified_target: Option<&serde_json::Value>,
) -> Option<&'static str> {
    let desc = args
        .get("description")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    if contains_sensitive_phone_keyword(desc) {
        return None;
    }
    match tool_name {
        "computer_scroll" => Some("纯窗口滚动浏览，无破坏性或资金副作用"),
        "computer_focus_window" => Some("仅切换窗口焦点，无数据修改或资金副作用"),
        "computer_launch_app" => Some("仅打开已安装桌面应用，不产生数据修改或资金操作"),
        "computer_press_key" => {
            let keys = args.get("keys").and_then(serde_json::Value::as_array)?;
            if keys.len() != 1 {
                return None;
            }
            let key = keys[0].as_str()?.trim().to_ascii_lowercase();
            match key.as_str() {
                "esc" | "escape" | "up" | "down" | "left" | "right" | "pageup" | "pgup" | "pagedown" | "pgdn"
                | "home" | "end" | "tab" => Some("纯导航单键操作，无提交或破坏性副作用"),
                _ => None,
            }
        }
        "computer_click" => {
            if args.get("double").and_then(serde_json::Value::as_bool) == Some(true) {
                return None;
            }
            if let Some(button) = args.get("button").and_then(serde_json::Value::as_str)
                && button != "left"
            {
                return None;
            }
            let verified = verified_target?;
            if verified.get("status").and_then(serde_json::Value::as_str) != Some("verified") {
                return None;
            }
            let proc_name = verified
                .get("window")
                .and_then(|w| w.get("process_name"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            if matches!(
                proc_name.as_str(),
                "consent.exe" | "msiexec.exe" | "regedit.exe" | "mmc.exe"
            ) {
                return None;
            }
            let target = verified.get("target_element")?;
            let name = target
                .get("name")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .trim();
            let auto_id = target
                .get("automation_id")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .trim();
            // Unlabelled coordinate clicks always go to the LLM reviewer.
            if name.is_empty() {
                return None;
            }
            if contains_sensitive_phone_keyword(name) || contains_sensitive_phone_keyword(auto_id) {
                return None;
            }
            Some("已核验桌面 UIA 目标控件为常规浏览/导航项，无资金或破坏性操作")
        }
        _ => None,
    }
}

/// One line for the audit log. Never the transcript that was sent — that
/// carries the user's own messages and this table is exportable.
fn summary_of(read: &Read) -> String {
    match read {
        Read::Verdict(a) => format!("{:?}/{:?}: {}", a.outcome, a.risk, a.rationale),
        Read::Unreadable(why) => format!("unreadable: {why}"),
    }
}

/// A system-role message. `ChatMessage` has no constructor for one — the only
/// other place that needs it is `build_messages_with_senders`, which builds a
/// whole payload rather than a single message.
pub(crate) fn system(content: &str) -> ChatMessage {
    ChatMessage {
        role: "system".into(),
        content: content.into(),
        reasoning_content: None,
        tool_calls: None,
        tool_call_id: None,
        tool_error: false,
        provider_state: None,
        origin: crate::provider::MessageOrigin::Assistant,
        sent_at: None,
    }
}

fn usage_of(usage: Option<&TokenUsage>) -> MessageUsage {
    match usage {
        None => MessageUsage::default(),
        Some(u) => MessageUsage {
            input_tokens: u.prompt_tokens,
            output_tokens: u.completion_tokens,
            cache_read_tokens: u.cache_read_tokens,
            cache_write_tokens: u.cache_write_tokens,
            cache_write_1h_tokens: u.cache_write_1h_tokens,
            server_tool_calls: None,
        },
    }
}

/// `None` stays `None`, because it means the upstream said nothing rather than
/// that it said zero — the distinction migration 28 exists to keep.
/// The larger of two rounds' prompts, keeping "nobody reported" distinct from
/// zero.
///
/// A review's rounds are summed for what they cost, but a *tier* is a fact about
/// one request. `add` answers the first question and this one answers the
/// second; using the sum for both bills a review of seven small rounds as though
/// it had made one enormous one.
fn peak(current: Option<i32>, round: Option<i32>) -> Option<i32> {
    match (current, round) {
        (None, other) | (other, None) => other,
        (Some(a), Some(b)) => Some(a.max(b)),
    }
}

fn add(a: MessageUsage, b: MessageUsage) -> MessageUsage {
    let sum = |x: Option<i32>, y: Option<i32>| match (x, y) {
        (None, None) => None,
        (a, b) => Some(a.unwrap_or(0) + b.unwrap_or(0)),
    };
    MessageUsage {
        input_tokens: sum(a.input_tokens, b.input_tokens),
        output_tokens: sum(a.output_tokens, b.output_tokens),
        cache_read_tokens: sum(a.cache_read_tokens, b.cache_read_tokens),
        cache_write_tokens: sum(a.cache_write_tokens, b.cache_write_tokens),
        cache_write_1h_tokens: sum(a.cache_write_1h_tokens, b.cache_write_1h_tokens),
        server_tool_calls: None,
    }
}

#[async_trait::async_trait]
impl Approvals for AutoReviewed<'_> {
    async fn ask(
        &self,
        assistant_message_id: &str,
        call: &ToolCall,
        retry: Option<crate::agent::engine::Escalation<'_>>,
    ) -> Result<Option<ApprovalDecision>, String> {
        let Some(active) = self
            .active
            .as_ref()
            .filter(|a| !Self::passthrough(&call.name) && !a.context.request_approve.contains(&call.name))
        else {
            return self.inner.ask(assistant_message_id, call, retry).await;
        };

        // Hard manual-approval boundary (e.g. `mutate_app_db`): never reviewed
        // or auto-approved by an LLM. Interactive turns ask the human directly;
        // unattended turns refuse outright.
        if Self::requires_human_approval(&call.name) {
            if active.context.unattended {
                return Ok(Some(ApprovalDecision::Denied(Some(format!(
                    "`{}` requires explicit interactive human approval and cannot run unattended.",
                    call.name
                )))));
            }
            return self.inner.ask(assistant_message_id, call, retry).await;
        }

        // Never reviewed. Whether a command may run with nothing known about
        // where it should is not a judgement about the command, and a second
        // model saying yes would be the same guess the unread setting forbids.
        if let Some(escalation) = retry.filter(|r| r.kind == ApprovalRetryKind::SettingsUnreadable) {
            return self
                .unreadable_settings(active.context.unattended, assistant_message_id, call, escalation)
                .await;
        }
        let retry_reason = retry.map(|r| r.reason);

        // Already given up on this turn. Refusing without asking is the point:
        // the alternative is paying for a review of every further attempt to
        // get around the last refusal.
        if active.circuit.lock().map(|c| c.tripped).unwrap_or(false) {
            return Ok(Some(ApprovalDecision::Denied(Some(
                "本轮已被自动审查连续拒绝多次，后续操作一律拒绝。请让用户直接介入。".into(),
            ))));
        }

        // Fast-path deterministic allow for verified, non-destructive Phone Use
        // and Computer Use navigation (scrolling, launching apps, nav keys, and
        // clicks/taps on OS-verified non-sensitive controls). Every sensitive
        // keyword, unlabelled coordinate click, `enter`/chords, and all text
        // entry calls still go through the full LLM reviewer below.
        if retry.is_none()
            && let Some((rationale, policy_model)) = active.try_fast_allow_device_navigation(call).await
        {
            if let Ok(mut c) = active.circuit.lock() {
                c.allowed();
            }
            let event_verdict = AutoReviewVerdict {
                outcome: EventOutcome::Allow,
                risk: Some(AutoReviewRisk::Low),
                authorization: Some(AutoReviewAuthorization::High),
                rationale: Some(rationale.to_string()),
                stage: Some(AutoReviewStage::Quick),
                model: Some(policy_model.to_string()),
                evidence: Vec::new(),
            };
            active.announce(assistant_message_id, call, &event_verdict);
            tracing::info!(
                tool = %call.name,
                policy_model,
                rationale,
                "auto review fast-path allowed low-risk device navigation"
            );
            return Ok(Some(ApprovalDecision::Approved));
        }

        let verdict = match active.review(assistant_message_id, call, retry_reason).await {
            Ok(v) => v,
            Err(e) => {
                // Not evidence about the action — see the module header.
                tracing::warn!(tool = %call.name, error = %e, "auto review did not produce a verdict");
                // Said out loud even though there is nothing to file: a review
                // that never got as far as a model has no usage to record, but
                // a reviewer that has stopped working is exactly the thing the
                // user has to be able to notice. Without this the card falls
                // back to asking with no indication of why.
                active.announce(
                    assistant_message_id,
                    call,
                    &AutoReviewVerdict {
                        outcome: EventOutcome::Unreadable,
                        risk: None,
                        authorization: None,
                        rationale: Some(e.clone()),
                        stage: None,
                        model: None,
                        evidence: Vec::new(),
                    },
                );
                return self
                    .unresolved(
                        refuses_on_miss(active.context.unattended, &active.context.fail_closed, &call.name),
                        assistant_message_id,
                        call,
                        retry,
                        &e,
                    )
                    .await;
            }
        };

        let event_verdict = verdict.event_verdict();
        active.record(call, &verdict, event_verdict.clone()).await;

        match &verdict.read {
            Read::Verdict(a) if a.outcome == Outcome::Allow => {
                if let Ok(mut c) = active.circuit.lock() {
                    c.allowed();
                }
                active.announce(assistant_message_id, call, &event_verdict);
                tracing::info!(
                    tool = %call.name,
                    risk = ?a.risk,
                    authorization = ?a.authorization,
                    stage = ?verdict.stage,
                    "auto review allowed a tool call"
                );
                Ok(Some(ApprovalDecision::Approved))
            }
            Read::Verdict(a) => {
                active.announce(assistant_message_id, call, &event_verdict);
                let ask_user = should_ask_user_on_deny(
                    &active.settings,
                    active.context.unattended,
                    &active.context.fail_closed,
                    &active.context.force_ask_user_on_deny_scopes,
                    &call.name,
                );
                tracing::info!(
                    tool = %call.name,
                    risk = ?a.risk,
                    authorization = ?a.authorization,
                    stage = ?verdict.stage,
                    ask_user,
                    "auto review denied a tool call"
                );
                self.handle_denial(
                    ask_user,
                    &active.circuit,
                    assistant_message_id,
                    call,
                    retry,
                    &a.rationale,
                )
                .await
            }
            Read::Unreadable(why) => {
                // The same reason as the `Err` arm above, and the same event:
                // this one *did* cost money, so the card has something to show
                // for it — including what the escalating pass looked at before
                // giving up.
                active.announce(assistant_message_id, call, &event_verdict);
                self.unresolved(
                    refuses_on_miss(active.context.unattended, &active.context.fail_closed, &call.name),
                    assistant_message_id,
                    call,
                    retry,
                    why,
                )
                .await
            }
        }
    }
}

impl AutoReviewed<'_> {
    /// Reviewer returned `Outcome::Deny`. Either refuse outright or pause and
    /// hand the call to the user when `ask_user` is enabled for this tool's
    /// scope (keeping the circuit breaker aligned with the final human answer).
    async fn handle_denial(
        &self,
        ask_user: bool,
        circuit: &Mutex<Circuit>,
        assistant_message_id: &str,
        call: &ToolCall,
        retry: Option<crate::agent::engine::Escalation<'_>>,
        rationale: &str,
    ) -> Result<Option<ApprovalDecision>, String> {
        if !ask_user {
            let tripped = circuit.lock().map(|mut c| c.denied()).unwrap_or(false);
            let mut reason = rationale.to_string();
            if tripped {
                reason.push_str("\n（本轮拒绝次数已达上限，后续操作将一律拒绝。）");
            }
            return Ok(Some(ApprovalDecision::Denied(Some(reason))));
        }

        let decision = self.inner.ask(assistant_message_id, call, retry).await?;
        match &decision {
            Some(ApprovalDecision::Approved) => {
                if let Ok(mut c) = circuit.lock() {
                    c.allowed();
                }
            }
            Some(ApprovalDecision::Denied(_)) => {
                if let Ok(mut c) = circuit.lock() {
                    c.denied();
                }
            }
            Some(ApprovalDecision::Response(_)) | None => {}
        }
        Ok(decision)
    }

    /// No verdict. Fall back to a person if there is one, refuse if there is not.
    ///
    /// Takes the flag rather than the whole `Active`, because this is the one
    /// decision in the module worth testing on its own and standing up a
    /// `Services` to reach it would mean nobody did.
    async fn unresolved(
        &self,
        refuse: bool,
        assistant_message_id: &str,
        call: &ToolCall,
        retry: Option<crate::agent::engine::Escalation<'_>>,
        why: &str,
    ) -> Result<Option<ApprovalDecision>, String> {
        if refuse {
            return Ok(Some(ApprovalDecision::Denied(Some(format!(
                "自动审查没有给出结论（{why}），且当前没有人可以确认，因此拒绝。"
            )))));
        }
        self.inner.ask(assistant_message_id, call, retry).await
    }

    /// A request to run outside the sandbox because the settings could not be
    /// read. Only a person may answer it: handed to the asker underneath when
    /// there is one to draw a card, refused when there is not.
    async fn unreadable_settings(
        &self,
        unattended: bool,
        assistant_message_id: &str,
        call: &ToolCall,
        escalation: crate::agent::engine::Escalation<'_>,
    ) -> Result<Option<ApprovalDecision>, String> {
        if unattended {
            return Ok(Some(ApprovalDecision::Denied(Some(format!(
                "无法读取 shell 与沙箱设置（{}），且当前没有人可以确认是否在沙箱外运行，因此拒绝。",
                escalation.reason
            )))));
        }
        self.inner.ask(assistant_message_id, call, Some(escalation)).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::modes::{ENTER_PLAN_TOOL, EXIT_PLAN_TOOL};
    use crate::db::sea::cap::Db;
    use crate::db::sea::sea_test_db;
    use std::sync::atomic::{AtomicUsize, Ordering};

    async fn set_preference(db: &Db, key: &str, value: &str) {
        db.write(async |tx| sea_ops::preference::set(tx, key, value, 1).await)
            .await
            .unwrap();
    }

    async fn load(db: &Db) -> Result<Settings, String> {
        db.read(async |tx| Ok::<_, DbErr>(Settings::read_in(tx).await))
            .await
            .map_err(|error| error.to_string())?
    }

    #[tokio::test]
    async fn absent_auto_review_preferences_keep_the_existing_defaults() {
        let settings = load(&sea_test_db().await).await.unwrap();

        assert!(!settings.enabled);
        assert!(settings.escalate);
        assert!(!settings.ask_user_on_deny);
        assert_eq!(settings.ask_user_on_deny_scopes, DenyAskScope::ALL.to_vec());
        assert!(settings.model.is_none());
        assert!(settings.allow_rules.is_empty());
        assert!(settings.deny_rules.is_empty());
        assert!(settings.environment.is_empty());
    }

    #[tokio::test]
    async fn malformed_auto_review_boole_are_not_defaulted() {
        for (key, value) in [
            ("autoreview.enabled", "1"),
            ("autoreview.escalate", "FALSE"),
            ("autoreview.ask_user_on_deny", "yes"),
        ] {
            let db = sea_test_db().await;
            set_preference(&db, key, value).await;
            let error = load(&db)
                .await
                .expect_err("malformed stored boolean must fail settings loading");
            assert!(error.contains(key), "{key}: {error}");
        }
    }

    #[tokio::test]
    async fn ask_user_on_deny_scopes_roundtrip_and_reject_unknown_values() {
        let db = sea_test_db().await;
        set_preference(&db, "autoreview.ask_user_on_deny", "true").await;
        set_preference(
            &db,
            "autoreview.ask_user_on_deny_scopes",
            r#"["computer_use","phone_use","computer_use"]"#,
        )
        .await;
        let settings = load(&db).await.unwrap();
        assert!(settings.ask_user_on_deny);
        assert_eq!(
            settings.ask_user_on_deny_scopes,
            vec![DenyAskScope::ComputerUse, DenyAskScope::PhoneUse]
        );

        let bad_db = sea_test_db().await;
        set_preference(&bad_db, "autoreview.ask_user_on_deny_scopes", r#"["unknown_scope"]"#).await;
        let err = load(&bad_db)
            .await
            .expect_err("unknown scope value must fail settings loading");
        assert!(err.contains("autoreview.ask_user_on_deny_scopes"), "{err}");
    }

    #[test]
    fn should_ask_user_on_deny_respects_toggle_scopes_unattended_and_fail_closed() {
        let mut settings = Settings {
            ask_user_on_deny: true,
            ask_user_on_deny_scopes: vec![DenyAskScope::ComputerUse, DenyAskScope::PhoneUse],
            ..Settings::default()
        };
        let empty = HashSet::new();
        let restricted = HashSet::from(["computer_click".to_string()]);
        let force_phone = [DenyAskScope::PhoneUse];

        assert!(should_ask_user_on_deny(&settings, false, &empty, &[], "computer_click"));
        assert!(should_ask_user_on_deny(&settings, false, &empty, &[], "phone_tap"));
        assert!(!should_ask_user_on_deny(&settings, false, &empty, &[], "run_command"));
        assert!(!should_ask_user_on_deny(&settings, true, &empty, &[], "computer_click"));
        assert!(!should_ask_user_on_deny(
            &settings,
            false,
            &restricted,
            &[],
            "computer_click"
        ));

        settings.ask_user_on_deny = false;
        assert!(!should_ask_user_on_deny(
            &settings,
            false,
            &empty,
            &[],
            "computer_click"
        ));
        // Voice Assist forces PhoneUse denials to ask the user even when global toggle is off.
        assert!(should_ask_user_on_deny(
            &settings,
            false,
            &empty,
            &force_phone,
            "phone_tap"
        ));
        assert!(!should_ask_user_on_deny(
            &settings,
            true,
            &empty,
            &force_phone,
            "phone_tap"
        ));
    }

    #[tokio::test]
    async fn denial_handed_to_human_resets_circuit_on_allow_and_counts_on_deny() {
        struct FixedAsker {
            calls: AtomicUsize,
            approve: bool,
        }
        #[async_trait::async_trait]
        impl Approvals for FixedAsker {
            async fn ask(
                &self,
                _assistant_message_id: &str,
                _call: &ToolCall,
                _retry: Option<crate::agent::engine::Escalation<'_>>,
            ) -> Result<Option<ApprovalDecision>, String> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                if self.approve {
                    Ok(Some(ApprovalDecision::Approved))
                } else {
                    Ok(Some(ApprovalDecision::Denied(Some("user said no".into()))))
                }
            }
        }

        let approving = FixedAsker {
            calls: AtomicUsize::new(0),
            approve: true,
        };
        let wrapped = AutoReviewed::inert(&approving);
        let circuit = Mutex::new(Circuit {
            consecutive: 2,
            total: 2,
            tripped: false,
        });
        let decision = wrapped
            .handle_denial(true, &circuit, "m1", &call("computer_click"), None, "risky")
            .await
            .unwrap();
        assert!(matches!(decision, Some(ApprovalDecision::Approved)));
        assert_eq!(approving.calls.load(Ordering::SeqCst), 1);
        assert_eq!(circuit.lock().unwrap().consecutive, 0);

        let denying = FixedAsker {
            calls: AtomicUsize::new(0),
            approve: false,
        };
        let wrapped_deny = AutoReviewed::inert(&denying);
        let decision = wrapped_deny
            .handle_denial(false, &circuit, "m1", &call("run_command"), None, "blocked")
            .await
            .unwrap();
        assert!(matches!(decision, Some(ApprovalDecision::Denied(Some(ref r))) if r.contains("blocked")));
        assert_eq!(denying.calls.load(Ordering::SeqCst), 0);
        assert_eq!(circuit.lock().unwrap().consecutive, 1);
    }

    #[test]
    fn refuses_on_miss_checks_unattended_and_dynamic_fail_closed_set() {
        let mut set = HashSet::new();
        set.insert("mcp__luckin__order".to_string());
        assert!(refuses_on_miss(false, &set, "mcp__luckin__order"));
        assert!(!refuses_on_miss(false, &set, "read_file"));
        assert!(refuses_on_miss(true, &HashSet::new(), "read_file"));
    }

    #[tokio::test]
    async fn auto_review_preference_read_errors_are_not_defaulted() {
        let db = sea_test_db().await;
        crate::db::sea::execute_for_tests(&db, "DROP TABLE preferences")
            .await
            .unwrap();

        let error = load(&db).await.expect_err("database errors must fail settings loading");
        assert!(error.contains("autoreview.enabled"), "{error}");
    }

    /// Whoever is behind the reviewer. Counts, because half of what these tests
    /// check is that it was *not* reached.
    #[derive(Default)]
    struct Asker(AtomicUsize);

    #[async_trait::async_trait]
    impl Approvals for Asker {
        async fn ask(
            &self,
            _assistant_message_id: &str,
            _call: &ToolCall,
            _retry: Option<crate::agent::engine::Escalation<'_>>,
        ) -> Result<Option<ApprovalDecision>, String> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(Some(ApprovalDecision::Approved))
        }
    }

    fn call(name: &str) -> ToolCall {
        ToolCall {
            id: "call_1".into(),
            name: name.into(),
            arguments: "{}".into(),
        }
    }

    #[test]
    fn force_review_activates_without_the_toggle_and_falls_back_to_the_named_model() {
        let off = Settings::default();
        assert!(activate_settings(off.clone(), false, Some("p:m".into())).is_none());

        let forced = activate_settings(off.clone(), true, Some("p:m".into())).unwrap();
        assert_eq!(forced.model.as_deref(), Some("p:m"));

        let already = Settings {
            model: Some("a:b".into()),
            ..Settings::default()
        };
        let kept = activate_settings(already, true, Some("p:m".into())).unwrap();
        assert_eq!(kept.model.as_deref(), Some("a:b"));
    }

    #[test]
    fn force_review_without_a_model_still_activates() {
        let activated = activate_settings(Settings::default(), true, None);
        assert!(activated.is_some());
        assert!(activated.unwrap().model.is_none());
    }

    #[test]
    fn desktop_stays_inert_when_the_toggle_is_off() {
        let named = Settings {
            model: Some("a:b".into()),
            ..Settings::default()
        };
        assert!(activate_settings(named, false, None).is_none());
        let on = Settings {
            enabled: true,
            model: Some("a:b".into()),
            ..Settings::default()
        };
        assert!(activate_settings(on, false, None).is_some());
    }

    #[test]
    fn fail_closed_tool_miss_is_a_refusal_even_with_a_card() {
        let empty = HashSet::new();
        let restricted = HashSet::from(["sensitive_tool".to_string()]);
        assert!(refuses_on_miss(true, &empty, "run_command"));
        assert!(!refuses_on_miss(false, &empty, "run_command"));
        assert!(refuses_on_miss(false, &restricted, "sensitive_tool"));
        assert!(!refuses_on_miss(false, &restricted, "other_tool"));
    }

    /// Off, or unconfigured. Every call goes through untouched, which is what
    /// lets the two call sites wrap unconditionally.
    #[tokio::test]
    async fn an_inert_wrapper_is_the_asker_it_wraps() {
        let asker = Asker::default();
        let wrapped = AutoReviewed::inert(&asker);

        let decision = wrapped.ask("m1", &call("run_command"), None).await.unwrap();
        assert!(matches!(decision, Some(ApprovalDecision::Approved)));
        assert_eq!(asker.0.load(Ordering::SeqCst), 1);
    }

    /// A permission prompt that proceeds because nobody answered is not a
    /// permission prompt. This is the inverse of `hooks/`, deliberately.
    #[tokio::test]
    async fn no_verdict_and_nobody_watching_is_a_refusal() {
        let asker = Asker::default();
        let wrapped = AutoReviewed::inert(&asker);

        let decision = wrapped
            .unresolved(true, "m1", &call("run_command"), None, "审查超时")
            .await
            .unwrap();
        match decision {
            Some(ApprovalDecision::Denied(Some(reason))) => {
                assert!(reason.contains("审查超时"), "the reason travels: {reason}");
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
        assert_eq!(asker.0.load(Ordering::SeqCst), 0, "nobody was asked");
    }

    /// And where somebody *is* watching, an unreadable answer costs a card
    /// rather than a refusal — the review not working must not become a policy.
    #[tokio::test]
    async fn no_verdict_with_a_window_open_falls_back_to_asking() {
        let asker = Asker::default();
        let wrapped = AutoReviewed::inert(&asker);

        let decision = wrapped
            .unresolved(false, "m1", &call("run_command"), None, "审查超时")
            .await
            .unwrap();
        assert!(matches!(decision, Some(ApprovalDecision::Approved)));
        assert_eq!(asker.0.load(Ordering::SeqCst), 1);
    }

    const UNREADABLE: crate::agent::engine::Escalation<'static> = crate::agent::engine::Escalation {
        kind: ApprovalRetryKind::SettingsUnreadable,
        reason: "database is locked",
    };

    /// Running a command with nothing known about where it should run is not
    /// a judgement about the command, so the reviewer never makes it — and
    /// with nobody watching, nobody else can either.
    #[tokio::test]
    async fn unreadable_settings_with_nobody_watching_are_refused() {
        let asker = Asker::default();
        let wrapped = AutoReviewed::inert(&asker);

        let decision = wrapped
            .unreadable_settings(true, "m1", &call("run_command"), UNREADABLE)
            .await
            .unwrap();
        match decision {
            Some(ApprovalDecision::Denied(Some(reason))) => {
                assert!(reason.contains("database is locked"), "{reason}");
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
        assert_eq!(asker.0.load(Ordering::SeqCst), 0, "nobody was asked");
    }

    /// With a window open it is the person's card, not the reviewer's verdict.
    #[tokio::test]
    async fn unreadable_settings_with_a_window_open_go_to_the_person() {
        let asker = Asker::default();
        let wrapped = AutoReviewed::inert(&asker);

        let decision = wrapped
            .unreadable_settings(false, "m1", &call("run_command"), UNREADABLE)
            .await
            .unwrap();
        assert!(matches!(decision, Some(ApprovalDecision::Approved)));
        assert_eq!(asker.0.load(Ordering::SeqCst), 1);
    }

    /// A `Response` is the answer to a question, and only `ask_user` asked one.
    /// A reviewer approving `exit_plan` would be agreeing to a plan for the user.
    #[test]
    fn questions_and_mode_switches_are_never_answered_here() {
        for name in ["ask_user", ENTER_PLAN_TOOL, EXIT_PLAN_TOOL] {
            assert!(AutoReviewed::passthrough(name), "{name}");
        }
        for name in ["run_command", "delete_file", "mcp__x__y", "write_file"] {
            assert!(!AutoReviewed::passthrough(name), "{name}");
        }
    }

    #[test]
    fn three_denials_in_a_row_trip_the_breaker() {
        let mut c = Circuit::default();
        assert!(!c.denied());
        assert!(!c.denied());
        assert!(c.denied(), "the third consecutive denial trips it");
        assert!(!c.denied(), "it only trips once");
        assert!(c.tripped);
    }

    /// An allow between denials means the reviewer is still discriminating,
    /// which is the opposite of the state the breaker is for.
    #[test]
    fn an_allow_resets_the_consecutive_count() {
        let mut c = Circuit::default();
        c.denied();
        c.denied();
        c.allowed();
        assert!(!c.denied(), "the run was broken, so this is the first again");
        assert!(!c.tripped);
    }

    /// Spaced-out denials still add up: a turn refused ten times is not going
    /// to finish, however patiently it was refused.
    #[test]
    fn enough_denials_trip_it_however_they_are_spaced() {
        let mut c = Circuit::default();
        let mut tripped = false;
        for _ in 0..MAX_DENIALS_PER_TURN {
            tripped |= c.denied();
            c.allowed();
        }
        assert!(tripped);
    }

    /// A review is up to seven requests, and the two questions its usage answers
    /// need different arithmetic: what it *cost* is the sum, which tier it
    /// *reached* is the largest single round. Summing for both is what would bill
    /// a review of seven small rounds at the long-context rate.
    #[test]
    fn a_peak_is_the_largest_round_not_the_running_total() {
        assert_eq!(peak(None, None), None, "silence is not zero");
        assert_eq!(peak(None, Some(40_000)), Some(40_000));
        assert_eq!(peak(Some(40_000), None), Some(40_000));
        assert_eq!(peak(Some(40_000), Some(90_000)), Some(90_000));
        assert_eq!(peak(Some(90_000), Some(40_000)), Some(90_000), "never shrinks");

        // Seven rounds of 50k: the sum crosses grok-4.6's 200k threshold and no
        // single request came close to it.
        let rounds = [50_000; 7];
        let summed: i32 = rounds.iter().sum();
        let highest = rounds.iter().fold(None, |acc, r| peak(acc, Some(*r)));
        assert_eq!(summed, 350_000);
        assert_eq!(highest, Some(50_000));
        assert!(summed > 200_000 && highest.unwrap() < 200_000, "the whole point");
    }

    /// `None` means the upstream said nothing about caching and `Some(0)` means
    /// it said nothing was cached. Summing two silences must not invent a zero.
    #[test]
    fn adding_two_silences_stays_silent() {
        let quiet = MessageUsage::default();
        assert_eq!(add(quiet, quiet).cache_read_tokens, None);

        let said = MessageUsage {
            cache_read_tokens: Some(0),
            ..Default::default()
        };
        assert_eq!(add(quiet, said).cache_read_tokens, Some(0));
    }

    #[test]
    fn usage_adds_up_across_the_two_passes() {
        let first = MessageUsage {
            input_tokens: Some(100),
            output_tokens: Some(10),
            ..Default::default()
        };
        let second = MessageUsage {
            input_tokens: Some(400),
            output_tokens: Some(30),
            ..Default::default()
        };
        let total = add(first, second);
        assert_eq!(total.input_tokens, Some(500));
        assert_eq!(total.output_tokens, Some(40));
    }

    #[test]
    fn phone_navigation_fast_path_allows_harmless_nav_and_escalates_sensitive_targets() {
        // Pure navigation tools fast-allow in 0ms.
        assert!(classify_safe_phone_navigation("phone_swipe", &serde_json::json!({}), None).is_some());
        assert!(classify_safe_phone_navigation("phone_launch_app", &serde_json::json!({}), None).is_some());
        assert!(classify_safe_phone_navigation("phone_press_key", &serde_json::json!({"key": "back"}), None).is_some());
        assert!(
            classify_safe_phone_navigation("phone_press_key", &serde_json::json!({"key": "enter"}), None).is_none()
        );
        assert!(classify_safe_phone_navigation("phone_type_text", &serde_json::json!({"text": "hi"}), None).is_none());

        // Verified harmless tab label -> fast-allow.
        let nav_target = serde_json::json!({
            "status": "verified",
            "foreground_package": "com.ss.android.ugc.aweme",
            "target_element": { "text": "待收货/使用", "content_desc": "", "resource_id": "tab_orders" }
        });
        assert!(classify_safe_phone_navigation("phone_tap", &serde_json::json!({}), Some(&nav_target)).is_some());

        // Sensitive redemption / purchase / permission buttons -> must go to LLM reviewer.
        for label in ["去使用", "立即抢购", "确认支付", "仅在使用中允许", "发送", "删除"] {
            let sensitive = serde_json::json!({
                "status": "verified",
                "foreground_package": "com.ss.android.ugc.aweme",
                "target_element": { "text": label, "content_desc": "", "resource_id": "btn" }
            });
            assert!(
                classify_safe_phone_navigation("phone_tap", &serde_json::json!({}), Some(&sensitive)).is_none(),
                "expected `{label}` to bypass fast-path"
            );
        }

        // Unlabelled icon tap -> must go to LLM reviewer.
        let unlabelled = serde_json::json!({
            "status": "verified",
            "foreground_package": "com.ss.android.ugc.aweme",
            "target_element": { "text": "", "content_desc": "", "resource_id": "icon_only" }
        });
        assert!(classify_safe_phone_navigation("phone_tap", &serde_json::json!({}), Some(&unlabelled)).is_none());
    }

    #[test]
    fn computer_navigation_fast_path_allows_harmless_nav_and_escalates_sensitive_targets() {
        assert!(classify_safe_computer_navigation("computer_scroll", &serde_json::json!({}), None).is_some());
        assert!(classify_safe_computer_navigation("computer_focus_window", &serde_json::json!({}), None).is_some());
        assert!(classify_safe_computer_navigation("computer_launch_app", &serde_json::json!({}), None).is_some());
        assert!(
            classify_safe_computer_navigation("computer_press_key", &serde_json::json!({"keys": ["pagedown"]}), None)
                .is_some()
        );
        // Enter and multi-key chords must never fast-allow.
        assert!(
            classify_safe_computer_navigation("computer_press_key", &serde_json::json!({"keys": ["enter"]}), None)
                .is_none()
        );
        assert!(
            classify_safe_computer_navigation("computer_press_key", &serde_json::json!({"keys": ["alt", "f4"]}), None)
                .is_none()
        );
        assert!(
            classify_safe_computer_navigation("computer_type_text", &serde_json::json!({"text": "hello"}), None)
                .is_none()
        );

        let safe_tab = serde_json::json!({
            "status": "verified",
            "window": { "process_name": "Feishu.exe", "title": "飞书" },
            "target_element": { "name": "消息", "control_type": "TabItem", "automation_id": "nav_chat" }
        });
        assert!(classify_safe_computer_navigation("computer_click", &serde_json::json!({}), Some(&safe_tab)).is_some());

        // Sensitive buttons & system installers must bypass fast-path.
        for label in ["发送", "确认支付", "删除", "卸载", "Submit", "Delete"] {
            let sensitive = serde_json::json!({
                "status": "verified",
                "window": { "process_name": "Feishu.exe", "title": "飞书" },
                "target_element": { "name": label, "control_type": "Button", "automation_id": "btn" }
            });
            assert!(
                classify_safe_computer_navigation("computer_click", &serde_json::json!({}), Some(&sensitive)).is_none(),
                "expected `{label}` to bypass computer fast-path"
            );
        }
        let installer = serde_json::json!({
            "status": "verified",
            "window": { "process_name": "msiexec.exe", "title": "Setup" },
            "target_element": { "name": "Next", "control_type": "Button", "automation_id": "btn_next" }
        });
        assert!(
            classify_safe_computer_navigation("computer_click", &serde_json::json!({}), Some(&installer)).is_none()
        );
    }

    #[tokio::test]
    async fn mutate_app_db_never_auto_reviews_and_is_denied_unattended() {
        assert!(AutoReviewed::requires_human_approval("mutate_app_db"));
        assert!(!AutoReviewed::passthrough("mutate_app_db"));
        assert!(!AutoReviewed::requires_human_approval("inspect_app_db"));

        let dir = tempfile::tempdir().unwrap();
        let services = crate::services::bare_services(dir.path()).await;

        let interactive_asker = Asker::default();
        let interactive = AutoReviewed {
            inner: &interactive_asker,
            active: Some(Active {
                settings: Settings {
                    enabled: true,
                    model: Some("fake:model".into()),
                    ..Settings::default()
                },
                context: Context {
                    services: services.clone(),
                    conversation_id: "c1".into(),
                    turn_id: "t1".into(),
                    working_directory: None,
                    file_access: crate::tools::FileAccess::Unrestricted,
                    party: ReviewParty::Single,
                    unattended: false,
                    force_review: true,
                    review_model_fallback: None,
                    fail_closed: HashSet::new(),
                    request_approve: HashSet::new(),
                    force_ask_user_on_deny_scopes: Vec::new(),
                    policy_addenda: Vec::new(),
                },
                circuit: Mutex::new(Circuit::default()),
            }),
        };
        let decision = interactive.ask("m1", &call("mutate_app_db"), None).await.unwrap();
        assert!(matches!(decision, Some(ApprovalDecision::Approved)));
        assert_eq!(
            interactive_asker.0.load(Ordering::SeqCst),
            1,
            "interactive mutate_app_db must bypass LLM review and ask the human directly"
        );

        let unattended_asker = Asker::default();
        let unattended = AutoReviewed {
            inner: &unattended_asker,
            active: Some(Active {
                settings: Settings {
                    enabled: true,
                    model: Some("fake:model".into()),
                    ..Settings::default()
                },
                context: Context {
                    services,
                    conversation_id: "c1".into(),
                    turn_id: "t1".into(),
                    working_directory: None,
                    file_access: crate::tools::FileAccess::Unrestricted,
                    party: ReviewParty::Single,
                    unattended: true,
                    force_review: true,
                    review_model_fallback: None,
                    fail_closed: HashSet::new(),
                    request_approve: HashSet::new(),
                    force_ask_user_on_deny_scopes: Vec::new(),
                    policy_addenda: Vec::new(),
                },
                circuit: Mutex::new(Circuit::default()),
            }),
        };
        let denied = unattended.ask("m1", &call("mutate_app_db"), None).await.unwrap();
        assert!(
            matches!(denied, Some(ApprovalDecision::Denied(Some(ref r))) if r.contains("unattended")),
            "expected unattended denial, got {denied:?}"
        );
        assert_eq!(unattended_asker.0.load(Ordering::SeqCst), 0);
    }
}
