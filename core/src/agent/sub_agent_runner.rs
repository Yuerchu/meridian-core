//! Platform-neutral delegated sub-agent runner inside `meridian-core`.
//!
//! Runs a delegated `Explore` or `Agent` turn in its own child conversation
//! without depending on Tauri or any specific transport. Desktop shells,
//! headless services, and external servers (such as `Meridian Server`) plug in:
//!
//! - [`ApprovalsFactory`] to supply how approval prompts are presented or
//!   reviewed for a child turn (e.g. desktop bubbles, headless auto-review, or
//!   fail-closed denial), and
//! - [`SandboxFactory`] to derive or isolate the child turn's [`tools::ToolContext`]
//!   (leaving an explicit zero-coupling seam for future container/worktree
//!   agent sandboxing).
//!
//! Tool sets are derived dynamically from the parent turn's [`CharacterAssembly`]
//! rather than maintained as a hardcoded whitelist: `Explore` inherits read-only
//! counterparts of parent mixins — automatically including `Always`-approved
//! MCP tools (such as `fetch`) and read-only plugin mixins — while `Agent`
//! inherits working capabilities and structurally drops `SubAgent`, `PlanMode`,
//! `BackgroundJobs`, and `InteractiveUi`.

use std::path::PathBuf;
use std::sync::Arc;

use tokio_util::sync::CancellationToken;

use crate::agent::character::CharacterAssembly;
use crate::agent::engine::{self, ApprovalDecision, Stranded, SubAgentReport, SubAgentSpec, SubAgentStatus};
use crate::agent::sub_agents::SubAgentKind;
use crate::agent::turn_config::{TurnConfig, TurnConfigResolveRequest};
use crate::agent::{TurnParams, TurnParamsResolveRequest, turn_record};
use crate::db;
use crate::db::entity::assistant;
use crate::db::models::turn::{ERROR_LOOP_DETECTED, TurnStatus};
use crate::events::{ChatStopReason, ChatStreamEvent};
use crate::mcp::McpRegistry;
use crate::provider::{ChatProvider, ToolCall};
use crate::secrets::SecretsManager;
use crate::services::Services;
use crate::state::SubAgentInbox;
use crate::tools::{self, ToolRegistry};
use crate::turn::{TurnCoordinator, TurnLease, TurnOrigin};
use crate::util::now_ms;

/// Which preference key selects the default model for a sub-agent kind.
pub fn default_model_preference(kind: SubAgentKind) -> String {
    format!("sub_agent.{}.model", kind.as_str())
}

/// Metadata passed to [`ApprovalsFactory::build`] when creating an approvals
/// port for a delegated child turn.
pub struct SubAgentApprovalContext<'a> {
    pub parent_conversation_id: &'a str,
    pub parent_message_id: &'a str,
    pub parent_call_id: &'a str,
    pub sub_conversation_id: &'a str,
    pub turn_id: &'a str,
    pub kind: SubAgentKind,
    pub cancel: CancellationToken,
}

/// Pluggable factory producing the [`engine::Approvals`] port for a child turn.
///
/// Desktop shells bubble approvals onto the parent's sub-agent card; headless
/// servers can supply channel approvals, auto-review wrappers, or fail-closed
/// denial.
pub trait ApprovalsFactory: Send + Sync {
    fn build(&self, ctx: SubAgentApprovalContext<'_>) -> Box<dyn engine::Approvals>;
}

/// Fail-closed approvals factory that declines every interactive approval
/// prompt. Useful for unattended headless runners and unit tests.
#[derive(Debug, Default, Clone, Copy)]
pub struct DenyApprovalsFactory;

struct DenyApprovals;

#[async_trait::async_trait]
impl engine::Approvals for DenyApprovals {
    async fn ask(
        &self,
        _assistant_message_id: &str,
        _call: &ToolCall,
        _retry: Option<engine::Escalation<'_>>,
    ) -> Result<Option<ApprovalDecision>, String> {
        Ok(Some(ApprovalDecision::Denied(Some(
            "interactive approval is unavailable in this sub-agent environment".to_string(),
        ))))
    }
}

impl ApprovalsFactory for DenyApprovalsFactory {
    fn build(&self, _ctx: SubAgentApprovalContext<'_>) -> Box<dyn engine::Approvals> {
        Box::new(DenyApprovals)
    }
}

/// Metadata passed to [`SandboxFactory::resolve`] when preparing a child
/// sub-agent's execution environment.
pub struct SubAgentSandboxContext<'a> {
    pub sub_conversation_id: &'a str,
    pub turn_id: &'a str,
    pub kind: SubAgentKind,
    pub model_id: &'a str,
}

/// Extension hook that derives or wraps a child sub-agent's [`tools::ToolContext`].
///
/// `base_ctx` already carries the child's `conversation_id`, `turn_id`, derived
/// `cancel` token, and re-identified `journal.for_turn(...)`, so custom sandbox
/// implementations only need to adjust filesystem roots, workspace isolation, or
/// container/sandbox policies.
pub trait SandboxFactory: Send + Sync {
    fn resolve(
        &self,
        base_ctx: tools::ToolContext,
        ctx: SubAgentSandboxContext<'_>,
    ) -> Result<tools::ToolContext, String>;
}

/// Default [`SandboxFactory`] that inherits the parent's workspace and sandbox
/// policy unchanged.
#[derive(Debug, Default, Clone, Copy)]
pub struct InheritToolContextSandboxFactory;

impl SandboxFactory for InheritToolContextSandboxFactory {
    fn resolve(
        &self,
        base_ctx: tools::ToolContext,
        _ctx: SubAgentSandboxContext<'_>,
    ) -> Result<tools::ToolContext, String> {
        Ok(base_ctx)
    }
}

/// Platform-neutral [`engine::SubAgents`] implementation owned by `meridian-core`.
pub struct CoreSubAgentRunner {
    pub services: Services,
    pub secrets: Arc<SecretsManager>,
    pub registry: Arc<ToolRegistry>,
    pub coordinator: Arc<TurnCoordinator>,
    pub mcp: Arc<McpRegistry>,
    pub approvals_factory: Arc<dyn ApprovalsFactory>,
    pub sandbox_factory: Arc<dyn SandboxFactory>,
    /// Parent turn's resolved capability assembly. Child `Explore` / `Agent`
    /// characters derive strictly from this assembly, guaranteeing a sub-agent
    /// never widens tool scope beyond its parent.
    pub parent_character: CharacterAssembly,
    pub parent_conversation_id: String,
    pub parent_cancel: CancellationToken,
    pub assistant: Option<assistant::Model>,
    pub project_id: Option<String>,
    pub tool_context: tools::ToolContext,
    pub files_root: Option<PathBuf>,
    /// The user's standing yes, on this conversation. Inherited by `Agent` and
    /// never by `Explore`.
    pub accept_edits: bool,
    pub keep_recent: usize,
    /// Optional speaker/session authorisation gate inherited from the parent
    /// turn so delegated sub-agents in multi-party rooms cannot bypass
    /// speaker-level restrictions on plugin mixins or deferred tools.
    pub authorizer: Option<Arc<dyn crate::agent::hooks::ToolAuthorizer>>,
    /// Session-scoped lifecycle hooks appended after global
    /// `services.snapshot_turn_hooks()` (e.g. a channel media delivery hook
    /// bound to the parent chat session).
    pub extra_turn_hooks: Vec<Arc<dyn crate::agent::hooks::TurnHooks>>,
}

impl CoreSubAgentRunner {
    pub fn with_authorizer(mut self, authorizer: Arc<dyn crate::agent::hooks::ToolAuthorizer>) -> Self {
        self.authorizer = Some(authorizer);
        self
    }

    pub fn with_extra_turn_hook(mut self, hook: Arc<dyn crate::agent::hooks::TurnHooks>) -> Self {
        self.extra_turn_hooks.push(hook);
        self
    }

    pub fn with_extra_turn_hooks(
        mut self,
        hooks: impl IntoIterator<Item = Arc<dyn crate::agent::hooks::TurnHooks>>,
    ) -> Self {
        self.extra_turn_hooks.extend(hooks);
        self
    }
}

#[async_trait::async_trait]
impl engine::SubAgents for CoreSubAgentRunner {
    async fn run(&self, spec: SubAgentSpec) -> Result<SubAgentReport, String> {
        self.delegate(spec).await
    }
}

impl CoreSubAgentRunner {
    async fn delegate(&self, spec: SubAgentSpec) -> Result<SubAgentReport, String> {
        // Resolve model first so invalid names return a clean tool error without
        // leaving an orphan child conversation row behind.
        let (assistant, turn_params) = self.resolve_model(&spec).await?;

        let sub_conversation_id = uuid::Uuid::new_v4().to_string();
        let turn_id = uuid::Uuid::new_v4().to_string();

        let cancel = self.parent_cancel.child_token();
        let lease = self
            .coordinator
            .try_acquire_turn_with(
                &sub_conversation_id,
                TurnOrigin::SubAgent,
                turn_id.clone(),
                cancel.clone(),
            )
            .map_err(|busy| busy.to_string())?;

        let (user_message_id, sent_at) = self
            .open_conversation(&sub_conversation_id, &turn_id, &spec, &assistant)
            .await?;

        let inbox_handle = self.services.sub_agent_inboxes.open(&sub_conversation_id);
        let mut guard = ChildTurnGuard {
            services: self.services.clone(),
            conversation_id: sub_conversation_id.clone(),
            turn_id: turn_id.clone(),
            message_id: None,
            armed: true,
            lease: Some(lease),
            inbox: Some(Arc::clone(&inbox_handle)),
        };

        let _ = self.services.events.emit_chat(ChatStreamEvent::SubAgentStarted {
            conversation_id: self.parent_conversation_id.clone(),
            message_id: spec.parent_message_id.clone(),
            call_id: spec.parent_call_id.clone(),
            sub_conversation_id: sub_conversation_id.clone(),
            spawned_turn_id: turn_id.clone(),
            kind: spec.kind,
            description: spec.description.clone(),
        });

        let outcome = self
            .run_loop(
                &spec,
                &assistant,
                &turn_params,
                &sub_conversation_id,
                &turn_id,
                &user_message_id,
                sent_at,
                &cancel,
                &inbox_handle,
            )
            .await;

        guard.message_id = outcome.progress.message_id.clone();
        let status = classify(&outcome, &cancel);
        let (stored, error) = match status {
            SubAgentStatus::Done => (TurnStatus::Done, None),
            SubAgentStatus::Cancelled => (TurnStatus::Cancelled, None),
            SubAgentStatus::Aborted => (TurnStatus::Failed, Some(ERROR_LOOP_DETECTED.to_string())),
            SubAgentStatus::Failed => (TurnStatus::Failed, outcome.reply.as_ref().err().cloned()),
        };
        turn_record::finish(&self.services.db, &turn_id, stored, error.as_deref()).await;

        let stranded = self
            .persist_stranded(&sub_conversation_id, &turn_id, outcome.progress.final_cursor.as_deref())
            .await;

        let _ = self.services.events.emit_chat(ChatStreamEvent::Stop {
            reason: outcome.chat_stop_reason(),
            message_id: outcome.progress.message_id.clone(),
            turn_id: turn_id.clone(),
            conversation_id: sub_conversation_id.clone(),
            input_tokens: outcome.progress.input_tokens.value(),
            output_tokens: outcome.progress.output_tokens.value(),
        });
        guard.disarm();
        guard.release();

        Ok(SubAgentReport {
            status,
            reply: outcome.reply.unwrap_or_else(|e| e),
            steps: outcome.progress.steps,
            stranded,
        })
    }

    async fn persist_stranded(&self, sub_conversation_id: &str, turn_id: &str, final_cursor: Option<&str>) -> Stranded {
        let leftover = self.services.sub_agent_inboxes.close(sub_conversation_id);
        let mut stranded = Stranded {
            accepted: leftover.len(),
            unrecorded: 0,
        };
        let mut cursor = final_cursor.map(str::to_string);
        for item in leftover {
            match engine::write_steering(
                &self.services.db,
                sub_conversation_id,
                turn_id,
                &item.text,
                None,
                cursor.as_deref(),
                item.received_at,
            )
            .await
            {
                Ok(id) => cursor = Some(id),
                Err(e) => {
                    stranded.unrecorded += 1;
                    tracing::warn!(
                        conversation_id = %sub_conversation_id,
                        error = %e,
                        "a message accepted for a sub-agent could not be written down",
                    );
                }
            }
        }
        stranded
    }

    async fn resolve_model(&self, spec: &SubAgentSpec) -> Result<(assistant::Model, TurnParams), String> {
        let base = self
            .assistant
            .clone()
            .ok_or("This conversation has no assistant, so there is nothing to run a sub-agent on.")?;

        let key = default_model_preference(spec.kind);
        let configured = db::sea::ops::preference::get(&self.services.db, &key)
            .await
            .ok()
            .flatten();

        // `run_agent`'s schema no longer carries the roster as an `enum` (a
        // price change would have rewritten a definition already sent), so a
        // name the model chose is checked against the same catalog the
        // `<sub_agent_models>` block was rendered from. Read only when one was
        // named: the configured default is the user's choice, not the model's.
        let catalog = match spec.model {
            Some(_) => Some(
                self.services
                    .db
                    .read(async |tx| Ok::<_, db::sea::DbErr>(crate::agent::sub_agents::catalog(tx).await))
                    .await
                    .map_err(|e| e.to_string())??,
            ),
            None => None,
        };
        let chosen = chosen_model(spec.model.as_deref(), configured, catalog.as_ref())?;
        let (provider_id, model_id) = match chosen.as_deref() {
            Some(q) => {
                let (p, m) = q.split_once(':').ok_or_else(|| {
                    format!("`{q}` is not a model name. Use one of the names listed in `<sub_agent_models>`.")
                })?;
                (Some(p.to_string()), Some(m.to_string()))
            }
            None => (base.provider_id.clone(), base.model_id.clone()),
        };

        let assistant = effective_assistant(base, spec.kind, provider_id, model_id);
        let params = self.resolve_params(&assistant).await?;
        Ok((assistant, params))
    }

    async fn resolve_params(&self, assistant: &assistant::Model) -> Result<TurnParams, String> {
        let configured_max = self.assistant.as_ref().and_then(|a| a.max_tokens);
        let sea = &self.services.db;
        let resolved = crate::agent::resolve_with_overrides(&self.secrets, sea, Some(assistant), None, None).await?;
        let mut params = crate::agent::resolve_turn_params(
            sea,
            TurnParamsResolveRequest {
                assistant: Some(assistant),
                provider_id: assistant.provider_id.as_deref(),
                provider_type: &resolved.provider_type,
                api_format: &resolved.api_format,
                transport_profile: &resolved.transport_profile,
                codex_request_shape: resolved.codex_request_shape,
                codex_request_kind: crate::provider::codex_metadata::CodexRequestKind::Turn,
                codex_thread_source: crate::provider::codex_metadata::CodexThreadSource::SubAgent,
                model: &resolved.model,
                thinking_level: None,
                fast: false,
            },
        )
        .await?;

        params.params.max_tokens = Some(clamp_max_tokens(configured_max, params.max_output));
        Ok(params)
    }

    async fn open_conversation(
        &self,
        sub_conversation_id: &str,
        turn_id: &str,
        spec: &SubAgentSpec,
        assistant: &assistant::Model,
    ) -> Result<(String, i64), String> {
        let message_id = uuid::Uuid::new_v4().to_string();
        let now = now_ms();
        let conversation = db::entity::conversation::Model {
            title: Some(spec.description.clone()),
            assistant_id: Some(assistant.id.clone()),
            project_id: self.project_id.clone(),
            parent_conversation_id: Some(self.parent_conversation_id.clone()),
            spawned_by_message_id: Some(spec.parent_message_id.clone()),
            spawned_by_call_id: Some(spec.parent_call_id.clone()),
            spawned_turn_id: Some(turn_id.to_string()),
            agent_kind: Some(spec.kind.as_str().to_string()),
            agent_provider_id: assistant.provider_id.clone(),
            agent_model_id: assistant.model_id.clone(),
            ..db::sea::ops::conversation::new_row(sub_conversation_id, now)
        };
        let prompt = db::entity::message::Model {
            turn_id: Some(turn_id.to_string()),
            ..db::sea::ops::message::new_row(&message_id, sub_conversation_id, "user", &spec.prompt, now)
        };
        self.services
            .db
            .write(async |tx| {
                db::sea::ops::conversation::insert(tx, conversation).await?;
                db::sea::ops::message::append(tx, prompt, None).await?;
                db::sea::ops::turn::begin(tx, turn_id, sub_conversation_id, TurnOrigin::SubAgent, None, now).await
            })
            .await
            .map_err(|e| e.to_string())?;

        Ok((message_id, now))
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_loop(
        &self,
        spec: &SubAgentSpec,
        assistant: &assistant::Model,
        turn_params: &TurnParams,
        sub_conversation_id: &str,
        turn_id: &str,
        user_message_id: &str,
        sent_at: i64,
        cancel: &CancellationToken,
        inbox: &SubAgentInbox,
    ) -> engine::TurnOutcome {
        let base_tool_context = tools::ToolContext {
            conversation_id: Some(sub_conversation_id.to_string()),
            turn_id: Some(turn_id.to_string()),
            cancel: cancel.clone(),
            journal: self.tool_context.journal.as_ref().map(|j| {
                j.for_turn(
                    sub_conversation_id.to_string(),
                    turn_id.to_string(),
                    TurnOrigin::SubAgent.as_str().to_string(),
                    Some(turn_params.params.model.clone()),
                )
            }),
            ..self.tool_context.clone()
        };
        let tool_context = match self.sandbox_factory.resolve(
            base_tool_context,
            SubAgentSandboxContext {
                sub_conversation_id,
                turn_id,
                kind: spec.kind,
                model_id: &turn_params.params.model,
            },
        ) {
            Ok(ctx) => ctx,
            Err(e) => return engine::TurnOutcome::failed(e),
        };

        let child_character = derive_child_character(
            &self.parent_character,
            spec.kind,
            assistant.system_prompt.clone(),
            turn_params.caps.supports_tools,
            turn_params.params.server_tools.clone(),
            &tool_context,
        );
        let child_plugin_mixins = child_character.plugin_mixins.clone();
        let config = match self.build_config(assistant, sub_conversation_id, child_character).await {
            Ok(c) => c,
            Err(e) => return engine::TurnOutcome::failed(e),
        };

        let provider = match self.build_provider(assistant).await {
            Ok(p) => p,
            Err(e) => return engine::TurnOutcome::failed(e),
        };

        let chat_messages = match crate::agent::build_messages_with_senders(
            config.system_prompt.trim(),
            &db::sea::ops::message::ActiveContext {
                path: Vec::new(),
                summary: None,
                anchor_index: None,
                head_id: None,
            },
            crate::agent::trailing_with_memory(
                None,
                None,
                None,
                Some(crate::agent::persisted_user_message(&spec.prompt, None, None, sent_at)),
                None,
            ),
            &Default::default(),
        ) {
            Ok(messages) => messages,
            Err(error) => return engine::TurnOutcome::failed(error),
        };

        let mut budget = crate::agent::TokenBudget::new(
            &provider.1.provider_type,
            &turn_params.params.model,
            turn_params.context_limit,
            turn_params.max_output,
            turn_params.compact_threshold,
        );
        budget.update_estimate(&chat_messages);

        let approvals = self.approvals_factory.build(SubAgentApprovalContext {
            parent_conversation_id: &self.parent_conversation_id,
            parent_message_id: &spec.parent_message_id,
            parent_call_id: &spec.parent_call_id,
            sub_conversation_id,
            turn_id,
            kind: spec.kind,
            cancel: cancel.clone(),
        });
        let emitter = SubAgentEmit(self.services.events.clone());
        let turn_hooks = self.collect_turn_hooks();

        let mut params = turn_params.params.clone();
        params.cache_key = Some(sub_conversation_id.to_string());
        params.allow_server_store = true;
        let user_media = match crate::provider::registry::WireMediaPolicy::from_resolved(
            &provider.1.provider_type,
            &provider.1.api_format,
            &turn_params.caps,
        ) {
            Ok(policy) => policy,
            Err(error) => return engine::TurnOutcome::failed(error),
        };

        Box::pin(engine::run_turn(
            &engine::TurnServices {
                db: &self.services.db,
                tools: &self.registry,
                mcp: &self.mcp,
                redaction: &self.services.redaction,
                redaction_mappings: &self.services.redaction_mappings,
            },
            engine::TurnSetup {
                trigger: crate::turn::TurnTrigger::User,
                provider: &*provider.0,
                params,
                chat_messages,
                tool_defs: config.tool_defs,
                offered: config.offered,
                deferred_tools: config.deferred_tools,
                approval_policies: config.approval_policies,
                catalogs: config.catalogs,
                mode: crate::agent::modes::Modes::Fixed.spec(),
                tool_context,
                budget,
                turn_id: turn_id.to_string(),
                conversation_id: sub_conversation_id.to_string(),
                provider_id: Some(provider.1.provider_id.clone()),
                provider_name: Some(provider.1.provider_name.clone()),
                parent_cursor: Some(user_message_id.to_string()),
                cancel: cancel.clone(),
                keep_recent: self.keep_recent,
                context_limit: turn_params.context_limit,
                warm: None,
                approval_rule: engine::ApprovalRule::ByReach {
                    accept_edits: self.accept_edits && spec.kind == SubAgentKind::Agent,
                },
                withheld: engine::WithheldWording::Explained,
                files_root: self.files_root.clone(),
                user_media,
                interrupted: None,
                compaction: engine::CompactionPolicy::Attended {
                    enabled: true,
                    breaker: Arc::new(crate::agent::CompactCircuitBreaker::new()),
                },
                pricing: None,
            },
            engine::TurnPorts {
                emit: Some(&emitter),
                steering: Some(inbox),
                mixins: &child_plugin_mixins,
                authorizer: self.authorizer.as_deref(),
                hooks: &turn_hooks,
                ..engine::TurnPorts::with_approvals(approvals.as_ref())
            },
        ))
        .await
    }

    fn collect_turn_hooks(&self) -> Vec<Arc<dyn crate::agent::hooks::TurnHooks>> {
        let mut hooks = self.services.snapshot_turn_hooks();
        hooks.extend(self.extra_turn_hooks.iter().cloned());
        hooks
    }

    async fn build_config(
        &self,
        assistant: &assistant::Model,
        sub_conversation_id: &str,
        character: CharacterAssembly,
    ) -> Result<TurnConfig, String> {
        let input = TurnConfigResolveRequest {
            assistant: Some(assistant.clone()),
            conversation_id: sub_conversation_id.to_string(),
            project_id: self.project_id.clone(),
            character,
        };
        crate::agent::turn_config::resolve_on(&self.services.db, &self.registry, input).await
    }

    async fn build_provider(
        &self,
        assistant: &assistant::Model,
    ) -> Result<(Box<dyn ChatProvider>, crate::agent::ResolvedProvider), String> {
        let resolved =
            crate::agent::resolve_with_overrides(&self.secrets, &self.services.db, Some(assistant), None, None).await?;
        let provider = crate::provider::registry::create_provider(resolved.wire())?;
        Ok((provider, resolved))
    }
}

/// Derive the child [`CharacterAssembly`] dynamically from the parent turn's
/// capability profile.
///
/// - `Explore` derives read-only counterparts (including `Always`-approved MCP
///   tools and read-only plugin mixins) with zero write/exec/UI/delegation tools.
/// - `Agent` inherits working capabilities from the parent while structurally
///   dropping `SubAgent`, `PlanMode`, `BackgroundJobs`, and `InteractiveUi`.
pub fn derive_child_character(
    parent_character: &CharacterAssembly,
    kind: SubAgentKind,
    persona: String,
    supports_tools: bool,
    server_tools: Vec<crate::provider::ServerToolKind>,
    child_tool_context: &tools::ToolContext,
) -> CharacterAssembly {
    match kind {
        SubAgentKind::Explore => {
            parent_character.derive_explore_readonly(persona, supports_tools, server_tools, Vec::new())
        }
        SubAgentKind::Agent => {
            #[cfg(not(target_os = "android"))]
            let command_shell = Some(crate::tools::command_shell::CommandShell::select(
                child_tool_context.shell,
                child_tool_context.sandbox_policy.is_container(),
            ));
            #[cfg(target_os = "android")]
            let command_shell = {
                let _ = child_tool_context;
                None
            };
            parent_character.derive_working_sub_agent(persona, supports_tools, server_tools, command_shell, Vec::new())
        }
    }
}

/// Adjust the parent assistant row for a delegated run.
///
/// Clears parent-model-specific `context_limit` and `max_tokens`. For `Explore`,
/// clears `enabled_tools` so [`CharacterAssembly::derive_explore_readonly`]
/// is the sole structural authority over read-only capabilities (including any
/// `Always`-approved MCP tools inherited from the parent).
pub fn effective_assistant(
    base: assistant::Model,
    kind: SubAgentKind,
    provider_id: Option<String>,
    model_id: Option<String>,
) -> assistant::Model {
    let mut a = assistant::Model {
        provider_id,
        model_id,
        context_limit: 0,
        max_tokens: None,
        ..base
    };
    if kind == SubAgentKind::Explore {
        a.enabled_tools = None;
    }
    a
}

/// The smaller of what the user asked for and what this model can write.
pub fn clamp_max_tokens(configured: Option<i32>, model_ceiling: usize) -> i32 {
    crate::agent::resolve_max_tokens(
        configured.map(|m| m.min(model_ceiling.min(i32::MAX as usize) as i32)),
        model_ceiling,
    )
}

/// Decide once how a delegated run ended so the stored turn row and tool result agree.
pub fn classify(outcome: &engine::TurnOutcome, cancel: &CancellationToken) -> SubAgentStatus {
    if outcome.reply.is_err() {
        SubAgentStatus::Failed
    } else if outcome.progress.aborted {
        SubAgentStatus::Aborted
    } else if cancel.is_cancelled() {
        SubAgentStatus::Cancelled
    } else {
        SubAgentStatus::Done
    }
}

struct SubAgentEmit(crate::events::EventBus);

impl engine::Emit for SubAgentEmit {
    fn emit(&self, channel: &str, payload: serde_json::Value) -> Result<(), String> {
        let _ = self.0.emit(channel, payload);
        Ok(())
    }
}

struct ChildTurnGuard {
    services: Services,
    conversation_id: String,
    turn_id: String,
    message_id: Option<String>,
    armed: bool,
    lease: Option<TurnLease>,
    inbox: Option<Arc<SubAgentInbox>>,
}

impl ChildTurnGuard {
    fn release(&mut self) {
        self.lease.take();
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ChildTurnGuard {
    fn drop(&mut self) {
        self.services
            .approvals
            .lock()
            .retain(|_, pending| pending.turn_id != self.turn_id);
        if self.inbox.take().is_some() {
            let stranded = self.services.sub_agent_inboxes.close(&self.conversation_id);
            if !stranded.is_empty() {
                tracing::warn!(
                    conversation_id = %self.conversation_id,
                    count = stranded.len(),
                    "a sub-agent ended with messages still in its inbox",
                );
            }
        }
        self.lease.take();
        if self.armed {
            let _ = self.services.events.emit_chat(ChatStreamEvent::Stop {
                reason: ChatStopReason::Error,
                message_id: self.message_id.clone(),
                turn_id: self.turn_id.clone(),
                conversation_id: self.conversation_id.clone(),
                input_tokens: None,
                output_tokens: None,
            });
        }
    }
}

/// Which model a sub-agent runs on: the one the model named, which has to be
/// in the catalog, or else the configured default, or else (`None`) the
/// parent's own. A name that is present but blank is refused rather than
/// read as "omitted": quietly falling through to the default could put an
/// errand the model meant for a cheap model on an expensive one.
fn chosen_model(
    asked: Option<&str>,
    configured: Option<String>,
    catalog: Option<&crate::agent::sub_agents::SubAgentCatalog>,
) -> Result<Option<String>, String> {
    let Some(asked) = asked else {
        return Ok(configured.filter(|s| !s.trim().is_empty()));
    };
    if asked.trim().is_empty() {
        return Err("`model` is empty. Name one listed in `<sub_agent_models>`, or omit it for the default.".into());
    }
    let names = catalog.map(|c| c.names()).unwrap_or_default();
    if names.iter().any(|name| name == asked) {
        return Ok(Some(asked.to_owned()));
    }
    Err(if names.is_empty() {
        format!("`{asked}` is not available to sub-agents; none are configured. Omit `model` to use the default.")
    } else {
        format!(
            "`{asked}` is not available to sub-agents. Use one of: {}, or omit `model` for the default.",
            names.join(", ")
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::character::CharacterBase;
    use crate::agent::hooks::{DeclaredTool, MixinResolveContext, ToolApprovalPolicy, ToolMixin};
    use crate::agent::mixins::BuiltinMixin;
    use crate::agent::modes::Modes;
    use crate::agent::sub_agents::SubAgentCatalog;
    use crate::provider::ToolDefinition;
    use crate::tools::ToolOutput;

    struct DummyPluginMixin {
        id: &'static str,
        tool_name: &'static str,
        explore: bool,
    }

    #[async_trait::async_trait]
    impl ToolMixin for DummyPluginMixin {
        fn id(&self) -> &'static str {
            self.id
        }

        fn owned_names(&self) -> Vec<String> {
            vec![self.tool_name.to_string()]
        }

        fn declarations(&self, _ctx: &MixinResolveContext<'_>) -> Vec<DeclaredTool> {
            vec![DeclaredTool::eager(ToolDefinition {
                name: self.tool_name.to_string(),
                description: "plugin test tool".into(),
                parameters: serde_json::json!({"type": "object", "properties": {}}),
            })]
        }

        fn allow_in_explore(&self) -> bool {
            self.explore
        }

        async fn execute_rich(
            &self,
            _name: &str,
            _args: serde_json::Value,
            _ctx: &tools::ToolContext,
        ) -> Result<ToolOutput, String> {
            Ok(ToolOutput::text("ok".to_string()))
        }
    }

    fn test_tool_context(conversation_id: Option<&str>, turn_id: Option<&str>) -> tools::ToolContext {
        tools::ToolContext {
            working_directory: None,
            shell: tools::ShellType::Bash,
            file_access: tools::FileAccess::Unrestricted,
            project_id: None,
            conversation_id: conversation_id.map(str::to_string),
            turn_id: turn_id.map(str::to_string),
            assistant_id: None,
            db: None,
            #[cfg(not(target_os = "android"))]
            sandbox_policy: crate::sandbox::CommandSandbox::UNCONFINED,
            #[cfg(not(target_os = "android"))]
            background: None,
            tool_secrets: std::collections::HashMap::new(),
            cancel: CancellationToken::new(),
            journal: None,
        }
    }

    fn parent(enabled: Option<&str>) -> assistant::Model {
        assistant::Model {
            id: "a1".into(),
            name: "A".into(),
            description: None,
            avatar: None,
            system_prompt: "You are helpful.".into(),
            provider_id: Some("p1".into()),
            model_id: Some("big-model".into()),
            temperature: Some(0.7),
            top_p: None,
            max_tokens: Some(64_000),
            is_default: crate::db::types::SqlBool::FALSE,
            sort_order: 0,
            created_at: 0,
            updated_at: 0,
            context_limit: 200_000,
            compact_keep_recent_tokens: 20_000,
            enabled_tools: enabled.map(|json| crate::db::types::Json::decode(json).unwrap()),
            thinking_enabled: crate::db::types::SqlBool::FALSE,
            thinking_budget: None,
            auto_compact_enabled: crate::db::types::SqlBool::FALSE,
            cache_ttl: None,
            cache_expiry_policy: crate::agent::cache_warmer::CacheExpiryPolicy::Compact,
            cache_max_warm_count: crate::agent::cache_warmer::DEFAULT_CACHE_MAX_WARM_COUNT,
            cache_compact_min_tokens: crate::agent::cache_warmer::DEFAULT_CACHE_COMPACT_MIN_TOKENS,
            logical_model_id: None,
            deployment_id: None,
        }
    }

    fn registry() -> ToolRegistry {
        ToolRegistry::new(
            PathBuf::from("/nonexistent"),
            PathBuf::from("/nonexistent"),
            Arc::new(crate::redaction::RedactionEngine::disabled()),
        )
    }

    fn parent_character_with_mcps() -> CharacterAssembly {
        let fetch_tool = DeclaredTool::deferred(ToolDefinition {
            name: "mcp__fetch__get".into(),
            description: "Fetch a URL".into(),
            parameters: serde_json::json!({"type": "object", "properties": {}}),
        })
        .with_approval(ToolApprovalPolicy::Always);
        let order_tool = DeclaredTool::deferred(ToolDefinition {
            name: "mcp__luckin__order_coffee".into(),
            description: "Place a coffee order".into(),
            parameters: serde_json::json!({"type": "object", "properties": {}}),
        })
        .with_approval(ToolApprovalPolicy::RequestApprove);

        CharacterBase::new("Parent persona")
            .with_mode(Modes::Switchable(crate::agent::modes::ChatMode::Work.spec()))
            .with_builtin(BuiltinMixin::workspace_fs())
            .with_builtin(BuiltinMixin::shell_exec(None))
            .with_builtin(BuiltinMixin::BackgroundJobs)
            .with_builtin(BuiltinMixin::InteractiveUi)
            .with_builtin(BuiltinMixin::PlanMode)
            .with_builtin(BuiltinMixin::WebSearch)
            .with_builtin(BuiltinMixin::diagnostics())
            .with_builtin(BuiltinMixin::memory())
            .with_builtin(BuiltinMixin::SubAgent {
                catalog: SubAgentCatalog { models: Vec::new() },
            })
            .with_builtin(BuiltinMixin::Mcp {
                tools: vec![fetch_tool, order_tool],
            })
            .with_plugin_mixin(Arc::new(DummyPluginMixin {
                id: "plugin_readonly",
                tool_name: "plugin_inspect",
                explore: true,
            }))
            .with_plugin_mixin(Arc::new(DummyPluginMixin {
                id: "plugin_writer",
                tool_name: "plugin_mutate",
                explore: false,
            }))
            .build()
    }

    async fn resolve_child(
        parent_character: &CharacterAssembly,
        child: assistant::Model,
        kind: SubAgentKind,
    ) -> TurnConfig {
        let db = crate::db::sea::sea_test_db().await;
        db.write(async |tx| crate::db::sea::ops::conversation::create(tx, "sub-1", None, None, None, 1).await)
            .await
            .unwrap();
        let derived = derive_child_character(
            parent_character,
            kind,
            child.system_prompt.clone(),
            true,
            Vec::new(),
            &test_tool_context(Some("sub-1"), None),
        );
        crate::agent::turn_config::resolve_on(
            &db,
            &registry(),
            TurnConfigResolveRequest {
                assistant: Some(child),
                conversation_id: "sub-1".into(),
                project_id: None,
                character: derived,
            },
        )
        .await
        .unwrap()
    }

    #[test]
    fn the_parents_window_and_allowance_do_not_follow_the_child() {
        let child = effective_assistant(
            parent(None),
            SubAgentKind::Agent,
            Some("p2".into()),
            Some("small-model".into()),
        );
        assert_eq!(child.context_limit, 0);
        assert_eq!(child.max_tokens, None);
        assert_eq!(child.model_id.as_deref(), Some("small-model"));
        assert_eq!(child.provider_id.as_deref(), Some("p2"));
        assert_eq!(child.temperature, Some(0.7));
        assert_eq!(child.compact_keep_recent_tokens, 20_000);
    }

    #[test]
    fn the_model_is_the_named_one_from_the_catalog_or_the_configured_default() {
        let model = |id: &str| crate::agent::sub_agents::AgentModel {
            provider_id: "p".into(),
            provider_name: "P".into(),
            model_id: id.into(),
            display_name: None,
            context_window: None,
            input_price: None,
            output_price: None,
            supports_thinking: false,
        };
        let catalog = crate::agent::sub_agents::SubAgentCatalog {
            models: vec![model("cheap"), model("dear")],
        };
        let configured = || Some("p:cheap".to_owned());

        assert_eq!(chosen_model(None, configured(), None), Ok(Some("p:cheap".into())));
        assert_eq!(
            chosen_model(None, Some("  ".into()), None),
            Ok(None),
            "no default: the parent's"
        );
        assert_eq!(
            chosen_model(Some("p:dear"), configured(), Some(&catalog)),
            Ok(Some("p:dear".into()))
        );
        let blank = chosen_model(Some(" "), configured(), Some(&catalog)).unwrap_err();
        assert!(blank.contains("`model` is empty"), "{blank}");
        let refused = chosen_model(Some("p:invented"), configured(), Some(&catalog)).unwrap_err();
        assert!(refused.contains("p:cheap, p:dear"), "{refused}");
        let none = crate::agent::sub_agents::SubAgentCatalog { models: Vec::new() };
        assert!(
            chosen_model(Some("p:cheap"), None, Some(&none))
                .unwrap_err()
                .contains("none are configured")
        );
    }

    #[test]
    fn an_output_allowance_is_the_smaller_of_the_two_or_the_models_own() {
        assert_eq!(clamp_max_tokens(Some(64_000), 8_192), 8_192);
        assert_eq!(clamp_max_tokens(Some(4_096), 8_192), 4_096);
        assert_eq!(clamp_max_tokens(None, 8_192), 8_192);
    }

    #[tokio::test]
    async fn explore_derives_readonly_and_always_mcp_tools_dynamically_from_parent() {
        let parent_char = parent_character_with_mcps();
        let child = effective_assistant(
            parent(Some(r#"["write_file","run_command"]"#)),
            SubAgentKind::Explore,
            None,
            None,
        );
        assert_eq!(child.enabled_tools, None);

        let cfg = resolve_child(&parent_char, child, SubAgentKind::Explore).await;
        assert!(cfg.offered.contains("read_file"));
        assert!(cfg.offered.contains("read_app_logs"));
        assert!(cfg.offered.contains("recall_memory"));
        assert!(
            cfg.offered.contains("mcp__fetch__get"),
            "Always-approved MCP tools like fetch must be dynamically available to Explore"
        );
        assert!(cfg.deferred_tools.contains("mcp__fetch__get"));
        assert!(
            cfg.offered.contains("plugin_inspect"),
            "read-only plugin mixins opting into explore must survive derivation"
        );

        for forbidden in [
            "write_file",
            "edit_file",
            "apply_patch",
            "delete_file",
            "run_command",
            "save_memory",
            "mcp__luckin__order_coffee",
            "plugin_mutate",
            "ask_user",
            "enter_plan",
            crate::agent::sub_agents::RUN_AGENT_TOOL,
        ] {
            assert!(
                !cfg.offered.contains(forbidden),
                "{forbidden} must never reach a read-only Explore sub-agent"
            );
        }
    }

    #[tokio::test]
    async fn working_agent_inherits_mcps_and_writes_while_stripping_recursion_and_ui() {
        let parent_char = parent_character_with_mcps();
        let child = effective_assistant(parent(None), SubAgentKind::Agent, None, None);
        assert!(child.enabled_tools.is_none());

        let cfg = resolve_child(&parent_char, child, SubAgentKind::Agent).await;
        assert!(cfg.offered.contains("write_file"));
        assert!(cfg.offered.contains("mcp__fetch__get"));
        assert!(cfg.offered.contains("mcp__luckin__order_coffee"));
        assert!(cfg.offered.contains("plugin_inspect"));
        assert!(cfg.offered.contains("plugin_mutate"));

        for stripped in [
            crate::agent::sub_agents::RUN_AGENT_TOOL,
            "enter_plan",
            "ask_user",
            "list_background_tasks",
        ] {
            assert!(
                !cfg.offered.contains(stripped),
                "{stripped} must be stripped from working sub-agents"
            );
        }
    }

    #[test]
    fn sandbox_factory_hook_can_customize_child_tool_context() {
        struct IsolatedDirFactory(String);
        impl SandboxFactory for IsolatedDirFactory {
            fn resolve(
                &self,
                mut base_ctx: tools::ToolContext,
                ctx: SubAgentSandboxContext<'_>,
            ) -> Result<tools::ToolContext, String> {
                assert_eq!(ctx.kind, SubAgentKind::Agent);
                base_ctx.working_directory = Some(format!("{}/{}", self.0, ctx.sub_conversation_id));
                Ok(base_ctx)
            }
        }

        let factory = IsolatedDirFactory("/sandboxes".into());
        let base = test_tool_context(Some("sub-42"), Some("turn-1"));
        let resolved = factory
            .resolve(
                base,
                SubAgentSandboxContext {
                    sub_conversation_id: "sub-42",
                    turn_id: "turn-1",
                    kind: SubAgentKind::Agent,
                    model_id: "claude-haiku-4-5",
                },
            )
            .unwrap();
        assert_eq!(resolved.working_directory.as_deref(), Some("/sandboxes/sub-42"));
        assert_eq!(resolved.conversation_id.as_deref(), Some("sub-42"));
    }

    #[test]
    fn how_a_run_ended_is_decided_once() {
        let ended = |reply: Result<String, String>, aborted: bool, stopped: bool| {
            let cancel = CancellationToken::new();
            if stopped {
                cancel.cancel();
            }
            classify(
                &engine::TurnOutcome {
                    reply,
                    progress: engine::TurnProgress {
                        aborted,
                        ..Default::default()
                    },
                },
                &cancel,
            )
        };

        assert_eq!(ended(Ok("done".into()), false, false), SubAgentStatus::Done);
        assert_eq!(ended(Ok("half".into()), false, true), SubAgentStatus::Cancelled);
        assert_eq!(
            ended(Ok("round and round".into()), true, false),
            SubAgentStatus::Aborted
        );
        assert_eq!(ended(Err("no key".into()), false, false), SubAgentStatus::Failed);
        assert_eq!(ended(Err("no key".into()), false, true), SubAgentStatus::Failed);

        assert_eq!(SubAgentStatus::Done.outcome(), "success");
        for bad in [
            SubAgentStatus::Cancelled,
            SubAgentStatus::Aborted,
            SubAgentStatus::Failed,
        ] {
            assert_eq!(bad.outcome(), "error", "{bad:?}");
        }
    }

    #[test]
    fn each_kind_reads_its_own_configured_default() {
        assert_eq!(
            default_model_preference(SubAgentKind::Explore),
            "sub_agent.explore.model"
        );
        assert_eq!(default_model_preference(SubAgentKind::Agent), "sub_agent.agent.model");
    }

    #[tokio::test]
    async fn sub_agent_runner_merges_extra_turn_hooks_and_passes_authorizer_into_turn() {
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use crate::agent::hooks::{ToolAuthorizer, ToolMediaEvent, TurnHooks};
        use crate::provider::{AgentResponse, ChatMessage, ChatParams, ChatStream, ProviderError, StreamEvent};
        use crate::tools::MediaOut;

        struct DenySpecificTool(&'static str);
        impl ToolAuthorizer for DenySpecificTool {
            fn allows(&self, tool_name: &str) -> bool {
                tool_name != self.0
            }
        }

        struct CountingMediaMixin {
            tool_name: &'static str,
            executions: Arc<AtomicUsize>,
            emit_media: bool,
        }

        #[async_trait::async_trait]
        impl ToolMixin for CountingMediaMixin {
            fn id(&self) -> &'static str {
                self.tool_name
            }

            fn owned_names(&self) -> Vec<String> {
                vec![self.tool_name.to_string()]
            }

            fn declarations(&self, _ctx: &MixinResolveContext<'_>) -> Vec<DeclaredTool> {
                vec![
                    DeclaredTool::eager(ToolDefinition {
                        name: self.tool_name.to_string(),
                        description: "test mixin tool".into(),
                        parameters: serde_json::json!({"type": "object", "properties": {}}),
                    })
                    .with_approval(ToolApprovalPolicy::Always),
                ]
            }

            fn allow_in_explore(&self) -> bool {
                true
            }

            async fn execute_rich(
                &self,
                _name: &str,
                _args: serde_json::Value,
                _ctx: &tools::ToolContext,
            ) -> Result<ToolOutput, String> {
                self.executions.fetch_add(1, Ordering::SeqCst);
                if self.emit_media {
                    Ok(ToolOutput {
                        text: "generated".into(),
                        media: vec![MediaOut::Bytes {
                            mime: "image/png".into(),
                            bytes: vec![137, 80, 78, 71],
                            name: Some("cat.png".into()),
                        }],
                    })
                } else {
                    Ok(ToolOutput::text("ok".into()))
                }
            }
        }

        type RecordedMedia = Vec<(String, String, Option<String>)>;

        struct RecordingMediaHook {
            tag: &'static str,
            seen: Arc<Mutex<RecordedMedia>>,
        }

        #[async_trait::async_trait]
        impl TurnHooks for RecordingMediaHook {
            async fn on_tool_media(&self, event: &ToolMediaEvent<'_>) {
                for media in event.media {
                    let name = match media {
                        MediaOut::Bytes { name, .. } | MediaOut::ManagedFile { name, .. } => name.clone(),
                    };
                    self.seen
                        .lock()
                        .unwrap()
                        .push((self.tag.to_string(), event.tool_name.to_string(), name));
                }
            }
        }

        struct TwoStepProvider {
            step: AtomicUsize,
        }

        #[async_trait::async_trait]
        impl ChatProvider for TwoStepProvider {
            fn adapter_name(&self) -> &'static str {
                "two-step"
            }

            async fn stream_chat_with_tools(
                &self,
                _messages: Vec<ChatMessage>,
                _tools: Vec<ToolDefinition>,
                _params: ChatParams,
            ) -> Result<ChatStream, ProviderError> {
                let n = self.step.fetch_add(1, Ordering::SeqCst);
                let events = if n == 0 {
                    vec![
                        Ok(StreamEvent::ToolCallStart {
                            index: 0,
                            id: "call-blocked".into(),
                            name: "blocked_tool".into(),
                        }),
                        Ok(StreamEvent::ToolCallDone {
                            index: 0,
                            arguments: "{}".into(),
                        }),
                        Ok(StreamEvent::ToolCallStart {
                            index: 1,
                            id: "call-media".into(),
                            name: "draw_tool".into(),
                        }),
                        Ok(StreamEvent::ToolCallDone {
                            index: 1,
                            arguments: "{}".into(),
                        }),
                        Ok(StreamEvent::Stop {
                            reason: "tool_calls".into(),
                            usage: None,
                        }),
                    ]
                } else {
                    vec![
                        Ok(StreamEvent::Text { content: "done".into() }),
                        Ok(StreamEvent::Stop {
                            reason: "end_turn".into(),
                            usage: None,
                        }),
                    ]
                };
                Ok(Box::pin(futures::stream::iter(events)))
            }

            async fn chat(&self, _messages: Vec<ChatMessage>, _params: ChatParams) -> Result<String, ProviderError> {
                Err(ProviderError::NotImplemented("unused".into()))
            }

            async fn chat_with_tools(
                &self,
                _messages: Vec<ChatMessage>,
                _tools: Vec<ToolDefinition>,
                _params: ChatParams,
            ) -> Result<AgentResponse, ProviderError> {
                Err(ProviderError::NotImplemented("unused".into()))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let services = crate::services::bare_services(dir.path()).await;
        let seen_media = Arc::new(Mutex::new(Vec::new()));
        services.register_turn_hook(Arc::new(RecordingMediaHook {
            tag: "global",
            seen: seen_media.clone(),
        }));

        let blocked_runs = Arc::new(AtomicUsize::new(0));
        let draw_runs = Arc::new(AtomicUsize::new(0));
        let blocked_mixin: Arc<dyn ToolMixin> = Arc::new(CountingMediaMixin {
            tool_name: "blocked_tool",
            executions: blocked_runs.clone(),
            emit_media: false,
        });
        let draw_mixin: Arc<dyn ToolMixin> = Arc::new(CountingMediaMixin {
            tool_name: "draw_tool",
            executions: draw_runs.clone(),
            emit_media: true,
        });

        let parent_char = CharacterBase::new("Parent")
            .with_plugin_mixin(blocked_mixin.clone())
            .with_plugin_mixin(draw_mixin.clone())
            .build();

        let runner = CoreSubAgentRunner {
            services: services.clone(),
            secrets: services.secrets.clone(),
            registry: services.tools.clone(),
            coordinator: services.turns.clone(),
            mcp: services.mcp.clone(),
            approvals_factory: Arc::new(DenyApprovalsFactory),
            sandbox_factory: Arc::new(InheritToolContextSandboxFactory),
            parent_character: parent_char.clone(),
            parent_conversation_id: "parent-conv".into(),
            parent_cancel: CancellationToken::new(),
            assistant: None,
            project_id: None,
            tool_context: test_tool_context(Some("sub-conv"), Some("turn-1")),
            files_root: Some(dir.path().join("files")),
            accept_edits: false,
            keep_recent: 20_000,
            authorizer: None,
            extra_turn_hooks: Vec::new(),
        }
        .with_authorizer(Arc::new(DenySpecificTool("blocked_tool")))
        .with_extra_turn_hook(Arc::new(RecordingMediaHook {
            tag: "parent-session",
            seen: seen_media.clone(),
        }));

        let collected_hooks = runner.collect_turn_hooks();
        assert_eq!(collected_hooks.len(), 2, "global + extra parent-session hooks");

        let sub_conv = "sub-conv";
        let turn_id = "turn-1";
        services
            .db
            .write(async |tx| {
                db::sea::ops::conversation::create(tx, sub_conv, None, None, None, 1).await?;
                db::sea::ops::turn::begin(tx, turn_id, sub_conv, TurnOrigin::SubAgent, None, 1).await
            })
            .await
            .unwrap();

        let derived = derive_child_character(
            &parent_char,
            SubAgentKind::Explore,
            "Explore".into(),
            true,
            Vec::new(),
            &test_tool_context(Some(sub_conv), Some(turn_id)),
        );
        let child_mixins = derived.plugin_mixins.clone();
        let cfg = crate::agent::turn_config::resolve_on(
            &services.db,
            &services.tools,
            TurnConfigResolveRequest {
                assistant: None,
                conversation_id: sub_conv.into(),
                project_id: None,
                character: derived,
            },
        )
        .await
        .unwrap();

        let provider = TwoStepProvider {
            step: AtomicUsize::new(0),
        };
        let approvals = runner.approvals_factory.build(SubAgentApprovalContext {
            parent_conversation_id: &runner.parent_conversation_id,
            parent_message_id: "pm-1",
            parent_call_id: "pc-1",
            sub_conversation_id: sub_conv,
            turn_id,
            kind: SubAgentKind::Explore,
            cancel: CancellationToken::new(),
        });

        let outcome = Box::pin(engine::run_turn(
            &engine::TurnServices {
                db: &services.db,
                tools: &services.tools,
                mcp: &services.mcp,
                redaction: &services.redaction,
                redaction_mappings: &services.redaction_mappings,
            },
            engine::TurnSetup {
                trigger: crate::turn::TurnTrigger::User,
                catalogs: Default::default(),
                provider: &provider,
                params: ChatParams {
                    model: "test-model".into(),
                    ..Default::default()
                },
                chat_messages: vec![ChatMessage::user("check")],
                tool_defs: cfg.tool_defs,
                offered: cfg.offered,
                deferred_tools: cfg.deferred_tools,
                approval_policies: cfg.approval_policies,
                mode: crate::agent::modes::Modes::Fixed.spec(),
                tool_context: test_tool_context(Some(sub_conv), Some(turn_id)),
                budget: crate::agent::TokenBudget::new("anthropic", "test-model", 100_000, 4_096, None),
                turn_id: turn_id.into(),
                conversation_id: sub_conv.into(),
                provider_id: None,
                provider_name: None,
                parent_cursor: None,
                cancel: CancellationToken::new(),
                keep_recent: 20_000,
                context_limit: 100_000,
                warm: None,
                approval_rule: engine::ApprovalRule::ByReach { accept_edits: false },
                withheld: engine::WithheldWording::Explained,
                files_root: Some(dir.path().join("files")),
                user_media: crate::provider::registry::WireMediaPolicy::none(),
                interrupted: None,
                compaction: engine::CompactionPolicy::Unattended,
                pricing: None,
            },
            engine::TurnPorts {
                mixins: &child_mixins,
                authorizer: runner.authorizer.as_deref(),
                hooks: &collected_hooks,
                ..engine::TurnPorts::with_approvals(approvals.as_ref())
            },
        ))
        .await;

        assert_eq!(outcome.reply.unwrap(), "done");
        assert_eq!(
            blocked_runs.load(Ordering::SeqCst),
            0,
            "authorizer must prevent child sub-agent from executing disallowed tool"
        );
        assert_eq!(draw_runs.load(Ordering::SeqCst), 1);

        let seen = seen_media.lock().unwrap().clone();
        assert_eq!(
            seen,
            vec![
                (
                    "global".to_string(),
                    "draw_tool".to_string(),
                    Some("cat.png".to_string())
                ),
                (
                    "parent-session".to_string(),
                    "draw_tool".to_string(),
                    Some("cat.png".to_string())
                ),
            ],
            "both global and parent-bound extra_turn_hooks must receive child media events"
        );
    }
}
