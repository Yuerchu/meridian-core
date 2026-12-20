use serde::{Deserialize, Serialize};

const STORAGE_VERSION: u32 = 1;
pub const GOOGLE_OPENAI_CHAT_PROTOCOL: &str = "openai_chat_completions";
pub const GOOGLE_GENERATE_CONTENT_PROTOCOL: &str = "google_generate_content";
/// The stateless Google Interactions wire requires every model-generated step
/// to be sent back verbatim on the next turn.
pub const GOOGLE_INTERACTIONS_PROTOCOL: &str = "google_interactions";
/// The Responses API as reached through ChatGPT's Codex backend.
///
/// Its own protocol rather than plain `responses`, because what makes this state
/// meaningful is `store: false`: the upstream keeps nothing, so the reasoning
/// has to travel with the next request. A provider that stores its own responses
/// produces none of this.
pub const CODEX_RESPONSES_PROTOCOL: &str = "codex_responses";
/// The Responses API reached as an ordinary API (OpenAI, xAI, DeepSeek, etc.).
///
/// Supports both stateless `store: false` turns (carrying encrypted reasoning
/// items when requested) and opt-in stateful `store: true` turns (carrying the
/// upstream `response_id` for `previous_response_id` chaining), plus optional
/// assistant message `phase`.
pub const RESPONSES_PROTOCOL: &str = "responses";

/// Provider-owned continuation state attached to one assistant message.
///
/// It is a domain object: wire DTOs convert into it, and the database codec
/// below converts it into a versioned storage DTO. It is never an IPC DTO.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderState {
    pub version: u32,
    pub producer: ProviderStateProducer,
    pub payload: ProviderStatePayload,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderStateProducer {
    pub vendor: String,
    pub protocol: String,
    pub model: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderStatePayload {
    GoogleThoughtSignatures {
        signatures: Vec<GoogleThoughtSignature>,
    },
    /// Raw model-generated Interactions steps, including thought summaries,
    /// function calls and provider-tool calls/results. The API's stateless
    /// replay contract requires these steps in their original order.
    ///
    /// When the provider enables `store: true`, `interaction_id` records the
    /// completed upstream interaction ID for `previous_interaction_id` chaining
    /// (scoped to `provider_id`), while `steps` remain available for fallback
    /// replay if the server-side retention window expires or `store` is turned off.
    GoogleInteractionsSteps {
        steps: Vec<GoogleInteractionStep>,
        interaction_id: Option<String>,
        provider_id: Option<String>,
    },
    /// The signature alone, from before whole blocks were kept. Still read for
    /// rows written then; nothing writes it any more.
    AnthropicThinkingSignature {
        signature: String,
    },
    /// Every content block of one Messages-API assistant turn that is neither
    /// `text` nor a client `tool_use`, verbatim and in order: `thinking` with
    /// its signature, `redacted_thinking`, `server_tool_use` and the result
    /// blocks a server tool produced.
    ///
    /// Kept raw for the same reason as [`CodexReasoningItem`]: the API wants
    /// these back exactly as it sent them, and a block it adds next year must
    /// survive the round trip without anyone here having heard of it.
    AnthropicContentBlocks {
        blocks: Vec<AnthropicContentBlock>,
        /// Local provider row ID that produced these signed/opaque blocks,
        /// preventing cross-provider replay when two providers serve the same
        /// model name. `None` on legacy rows written before this existed.
        provider_id: Option<String>,
        /// Canonical SHA-256 hex digest of the wire prefix (`system`, `tools`,
        /// and preceding `messages`, excluding `cache_control`) under which this
        /// turn's blocks were produced. `None` on legacy rows written before
        /// digest tracking existed.
        prefix_digest: Option<String>,
    },
    /// Reasoning items alone, from before an assistant message's phase had
    /// anywhere to live. Still read for rows written then; nothing writes it
    /// any more — see [`ProviderStatePayload::ResponsesTurn`].
    CodexReasoning {
        items: Vec<CodexReasoningItem>,
    },
    /// What one Responses-API assistant turn has to hand back on the next
    /// request: the reasoning items a `store: false` turn produced, the phase
    /// its message carried, and (when `store: true` is opted in) the completed
    /// upstream `response_id` for `previous_response_id` chaining.
    ///
    /// These live in one payload because a single turn can produce multiple
    /// facts and [`ProviderStateAccumulator`] holds exactly one payload.
    ResponsesTurn {
        /// Whole items, opaque and encrypted. See [`CodexReasoningItem`].
        reasoning: Vec<CodexReasoningItem>,
        /// `None` means the upstream did not say, which is not the same as
        /// either label — see [`ResponseMessagePhase`].
        phase: Option<ResponseMessagePhase>,
        /// Upstream `resp_...` ID returned on `response.completed` when
        /// `store: true` was honoured by the server. Never set on Codex.
        response_id: Option<String>,
        /// Local provider row ID that produced `response_id`, preventing
        /// cross-provider or cross-account `previous_response_id` chaining.
        provider_id: Option<String>,
    },
}

/// Whether an assistant message was interim narration or the answer itself.
///
/// OpenAI documents this on both the input and the output shape, and asks for
/// it *back*: "for models like `gpt-5.3-codex` and beyond, when sending
/// follow-up requests, preserve and resend phase on all assistant messages —
/// dropping it can degrade performance". So it is a fact the upstream states
/// and we return, never one derived here: a row could be labelled from whether
/// it ended in a tool call and would be wrong exactly where the model cared.
///
/// Absent is its own answer and the common one. Codex says the same thing about
/// its own copy — "providers do not emit this consistently, so callers must
/// treat `None` as phase unknown" — and omitting the field is what a model that
/// has never heard of it expects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResponseMessagePhase {
    /// Mid-turn text: more tool calls or more output may follow.
    Commentary,
    /// The turn's terminal answer.
    FinalAnswer,
}

impl ResponseMessagePhase {
    pub fn as_wire(self) -> &'static str {
        match self {
            Self::Commentary => "commentary",
            Self::FinalAnswer => "final_answer",
        }
    }

    /// `None` for a label this app has not heard of. Storing it unread and
    /// sending it back would be handing the upstream a string we cannot say is
    /// still one of its own.
    pub fn from_wire(value: &str) -> Option<Self> {
        match value {
            "commentary" => Some(Self::Commentary),
            "final_answer" => Some(Self::FinalAnswer),
            _ => None,
        }
    }
}

/// One reasoning item, exactly as the upstream sent it.
///
/// Stored as raw JSON rather than as fields we picked out. The payload is
/// encrypted and meant only to be handed back, so there is nothing to gain by
/// understanding it — and a schema we invented would silently drop whatever the
/// upstream adds next, which is the one thing that must not happen to a blob
/// whose whole purpose is to survive a round trip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexReasoningItem {
    /// Where this item sat in the response's `output` array.
    ///
    /// Kept because order is not free to choose. Reasoning and the calls it led
    /// to have to go back in the order they came out; a turn with two reasoning
    /// items and two calls, replayed with the reasoning bunched at the front, is
    /// a different conversation from the one that happened. Recording the index
    /// costs nothing now and cannot be reconstructed later.
    pub position: usize,
    pub item_json: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoogleThoughtSignature {
    pub location: GoogleSignatureLocation,
    pub signature: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoogleInteractionStep {
    pub position: usize,
    pub step_json: String,
}

/// One Anthropic content block, exactly as the upstream sent it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnthropicContentBlock {
    /// Where this block sat in the response's `content` array. Order is not
    /// free to choose: thinking has to precede everything, and a server tool's
    /// result has to follow the call that produced it.
    pub position: usize,
    /// The block as a JSON object string.
    pub block_json: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GoogleSignatureLocation {
    Message,
    ContentPart { index: usize },
    ToolCall { index: usize, call_id: Option<String> },
}

/// The only representation allowed to cross the persistence boundary.
#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum StoredProviderStateV1 {
    GoogleThoughtSignatures {
        version: u32,
        producer: StoredProviderStateProducer,
        payload: StoredGoogleThoughtSignaturesPayload,
    },
    GoogleInteractionsSteps {
        version: u32,
        producer: StoredProviderStateProducer,
        payload: StoredGoogleInteractionsStepsPayload,
    },
    AnthropicThinkingSignature {
        version: u32,
        producer: StoredProviderStateProducer,
        payload: StoredAnthropicThinkingSignaturePayload,
    },
    AnthropicContentBlocks {
        version: u32,
        producer: StoredProviderStateProducer,
        payload: StoredAnthropicContentBlocksPayload,
    },
    CodexReasoning {
        version: u32,
        producer: StoredProviderStateProducer,
        payload: StoredCodexReasoningPayload,
    },
    ResponsesTurn {
        version: u32,
        producer: StoredProviderStateProducer,
        payload: StoredResponsesTurnPayload,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredResponsesTurnPayload {
    reasoning: Vec<StoredCodexReasoningItem>,
    /// Omitted rather than written as null, so a row whose upstream said
    /// nothing is the same shape as a row from before this existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    phase: Option<StoredResponseMessagePhase>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    response_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    provider_id: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum StoredResponseMessagePhase {
    Commentary,
    FinalAnswer,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredAnthropicContentBlocksPayload {
    blocks: Vec<StoredAnthropicContentBlock>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    provider_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prefix_digest: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredAnthropicContentBlock {
    position: usize,
    block_json: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredProviderStateProducer {
    vendor: String,
    protocol: String,
    model: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredGoogleThoughtSignaturesPayload {
    signatures: Vec<StoredGoogleThoughtSignature>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredGoogleInteractionsStepsPayload {
    steps: Vec<StoredGoogleInteractionStep>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    interaction_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    provider_id: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredGoogleInteractionStep {
    position: usize,
    step_json: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredAnthropicThinkingSignaturePayload {
    signature: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredCodexReasoningPayload {
    items: Vec<StoredCodexReasoningItem>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredCodexReasoningItem {
    position: usize,
    item_json: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredGoogleThoughtSignature {
    location: StoredGoogleSignatureLocation,
    signature: String,
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum StoredGoogleSignatureLocation {
    Message(StoredGoogleMessageLocation),
    ContentPart(StoredGoogleContentPartLocation),
    ToolCall(StoredGoogleToolCallLocation),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredGoogleMessageLocation {
    #[serde(rename = "type")]
    kind: StoredGoogleMessageLocationKind,
}

#[derive(Serialize, Deserialize)]
enum StoredGoogleMessageLocationKind {
    #[serde(rename = "message")]
    Message,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredGoogleContentPartLocation {
    #[serde(rename = "type")]
    kind: StoredGoogleContentPartLocationKind,
    index: usize,
}

#[derive(Serialize, Deserialize)]
enum StoredGoogleContentPartLocationKind {
    #[serde(rename = "content_part")]
    ContentPart,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredGoogleToolCallLocation {
    #[serde(rename = "type")]
    kind: StoredGoogleToolCallLocationKind,
    index: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    call_id: Option<String>,
}

#[derive(Serialize, Deserialize)]
enum StoredGoogleToolCallLocationKind {
    #[serde(rename = "tool_call")]
    ToolCall,
}

/// Typed provider-state changes emitted by streaming wire adapters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderStateUpdate {
    /// A whole block, announced once its `content_block_stop` has arrived —
    /// deltas are folded together by the adapter, which is the only place that
    /// knows which delta type extends which field.
    AnthropicContentBlock {
        model: String,
        position: usize,
        block_json: String,
        provider_id: Option<String>,
        prefix_digest: Option<String>,
    },
    /// A whole reasoning item, not a delta — the Responses API sends it complete
    /// on `response.output_item.done`, so there is nothing to accumulate.
    CodexReasoningItem {
        model: String,
        position: usize,
        item_json: String,
    },
    /// A whole reasoning item from an ordinary `store: false` Responses API
    /// turn (OpenAI / xAI), tagged with its vendor and protocol.
    ResponsesReasoningItem {
        vendor: String,
        protocol: String,
        model: String,
        position: usize,
        item_json: String,
    },
    /// The phase off a completed `message` output item.
    ///
    /// Carries its vendor and protocol because the same Responses adapter
    /// serves OpenAI, xAI, and DeepSeek as well as Codex.
    ResponsesMessagePhase {
        vendor: String,
        protocol: String,
        model: String,
        phase: ResponseMessagePhase,
    },
    /// The completed response ID (`resp_...`) persisted on the upstream server
    /// when `store: true` was requested and honoured.
    ResponsesStoredId {
        vendor: String,
        protocol: String,
        model: String,
        response_id: String,
        provider_id: Option<String>,
    },
    GoogleThoughtSignatureDelta {
        protocol: String,
        model: String,
        location: GoogleSignatureLocation,
        delta: String,
    },
    GoogleInteractionsStep {
        model: String,
        position: usize,
        step_json: String,
    },
    /// The completed interaction ID persisted on Google's servers when
    /// `store: true` was requested and honoured.
    GoogleInteractionStoredId {
        model: String,
        interaction_id: String,
        provider_id: Option<String>,
    },
}

impl ProviderState {
    pub fn from_storage_json(raw: &str) -> Result<Self, String> {
        let stored: StoredProviderStateV1 =
            serde_json::from_str(raw).map_err(|e| format!("invalid provider-state JSON: {e}"))?;
        let state = Self::from(stored);
        state.validate()?;
        Ok(state)
    }

    pub fn to_storage_json(&self) -> Result<String, String> {
        self.validate()?;
        serde_json::to_string(&StoredProviderStateV1::from(self))
            .map_err(|e| format!("could not encode provider state: {e}"))
    }

    pub fn anthropic_signature_for(&self, model: &str) -> Option<&str> {
        if self.producer.vendor != "anthropic" || self.producer.protocol != "messages" || self.producer.model != model {
            return None;
        }
        match &self.payload {
            ProviderStatePayload::AnthropicThinkingSignature { signature } => Some(signature),
            _ => None,
        }
    }

    /// The blocks to replay, in the order they were produced. Model-matched
    /// like the signature: a thinking block signed by one model is rejected
    /// by another, and a server tool's result belongs to the turn that ran it.
    pub fn anthropic_blocks_for(&self, model: &str) -> Option<&[AnthropicContentBlock]> {
        self.anthropic_blocks_for_provider(model, None)
    }

    /// Model- and provider-scoped lookup for Anthropic content blocks.
    ///
    /// If both the stored state and the caller carry a `provider_id`, they must
    /// match — preventing signed blocks from one endpoint/account from being
    /// replayed to a different deployment serving the same model name. Legacy
    /// rows whose `provider_id` is `None` remain replayable to their model.
    pub fn anthropic_blocks_for_provider(
        &self,
        model: &str,
        provider_id: Option<&str>,
    ) -> Option<&[AnthropicContentBlock]> {
        if self.producer.vendor != "anthropic" || self.producer.protocol != "messages" || self.producer.model != model {
            return None;
        }
        match &self.payload {
            ProviderStatePayload::AnthropicContentBlocks {
                blocks,
                provider_id: stored_provider,
                ..
            } => {
                if let (Some(stored), Some(current)) = (stored_provider.as_deref(), provider_id)
                    && stored != current
                {
                    return None;
                }
                Some(blocks)
            }
            _ => None,
        }
    }

    /// Canonical prefix digest stored alongside Anthropic content blocks, if
    /// present and matching `(model, provider_id)`.
    pub fn anthropic_prefix_digest(&self, model: &str, provider_id: Option<&str>) -> Option<&str> {
        if self.producer.vendor != "anthropic" || self.producer.protocol != "messages" || self.producer.model != model {
            return None;
        }
        match &self.payload {
            ProviderStatePayload::AnthropicContentBlocks {
                provider_id: stored_provider,
                prefix_digest,
                ..
            } => {
                if let (Some(stored), Some(current)) = (stored_provider.as_deref(), provider_id)
                    && stored != current
                {
                    return None;
                }
                prefix_digest.as_deref()
            }
            _ => None,
        }
    }

    /// Whether a raw Anthropic content block JSON object is a prefix-bound
    /// thinking block (`thinking` or `redacted_thinking`).
    pub fn is_anthropic_thinking_block_json(block_json: &str) -> bool {
        serde_json::from_str::<serde_json::Value>(block_json)
            .ok()
            .and_then(|v| v.get("type").and_then(|t| t.as_str()).map(str::to_string))
            .is_some_and(|t| matches!(t.as_str(), "thinking" | "redacted_thinking"))
    }

    /// Return a copy of this state with Anthropic `thinking` and
    /// `redacted_thinking` blocks removed, or `None` if nothing remains (or
    /// for legacy `AnthropicThinkingSignature`). Non-Anthropic states are
    /// returned unchanged.
    ///
    /// Used after the user explicitly confirms a prefix-breaking configuration
    /// change (e.g. editing System Prompt or toggling tools): the persisted
    /// `reasoning_content` column keeps the human-readable thinking in the UI,
    /// while the wire blocks bound to the old prefix are dropped so the next
    /// GA Anthropic request does not fail with HTTP 400.
    pub fn strip_anthropic_thinking(&self) -> Option<Self> {
        match &self.payload {
            ProviderStatePayload::AnthropicThinkingSignature { .. } => None,
            ProviderStatePayload::AnthropicContentBlocks {
                blocks, provider_id, ..
            } => {
                let remaining: Vec<AnthropicContentBlock> = blocks
                    .iter()
                    .filter(|block| !Self::is_anthropic_thinking_block_json(&block.block_json))
                    .cloned()
                    .collect();
                if remaining.is_empty() {
                    None
                } else {
                    Some(Self {
                        version: self.version,
                        producer: self.producer.clone(),
                        payload: ProviderStatePayload::AnthropicContentBlocks {
                            blocks: remaining,
                            provider_id: provider_id.clone(),
                            prefix_digest: None,
                        },
                    })
                }
            }
            _ => Some(self.clone()),
        }
    }

    /// The tools the stored Anthropic blocks name in a `tool_reference` (a
    /// server tool search's results), when those blocks are replayed to
    /// `model` on `provider_id` (`anthropic_blocks_for_provider`, the same
    /// test the adapter applies). The API expands each one from the request's
    /// `tools` and refuses a request where one is missing, so every name here
    /// has to stay declared for as long as these blocks are sent. A call's own
    /// `input` is the model's arguments and is not looked into.
    pub fn anthropic_tool_references(&self, model: &str, provider_id: Option<&str>) -> Result<Vec<String>, String> {
        fn walk(value: &serde_json::Value, out: &mut Vec<String>) {
            match value {
                serde_json::Value::Array(items) => items.iter().for_each(|item| walk(item, out)),
                serde_json::Value::Object(map) => {
                    let kind = map.get("type").and_then(|t| t.as_str());
                    if kind == Some("tool_reference")
                        && let Some(name) = map.get("tool_name").and_then(|n| n.as_str())
                    {
                        out.push(name.to_owned());
                    }
                    let is_call = matches!(kind, Some("tool_use" | "server_tool_use"));
                    map.iter()
                        .filter(|(key, _)| !(is_call && key.as_str() == "input"))
                        .for_each(|(_, v)| walk(v, out));
                }
                _ => {}
            }
        }
        let Some(blocks) = self.anthropic_blocks_for_provider(model, provider_id) else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        for block in blocks {
            let value: serde_json::Value = serde_json::from_str(&block.block_json)
                .map_err(|e| format!("stored Anthropic block {} is not JSON: {e}", block.position))?;
            walk(&value, &mut out);
        }
        Ok(out)
    }

    /// Whether this state carries cryptographically prefix-bound thinking
    /// blocks (Anthropic `thinking` / `redacted_thinking` or legacy thinking
    /// signatures). Mutating any message ahead of such a row breaks prefix
    /// verification and triggers an upstream 400.
    pub fn has_prefix_bound_thinking(&self) -> bool {
        match &self.payload {
            ProviderStatePayload::AnthropicThinkingSignature { .. } => true,
            ProviderStatePayload::AnthropicContentBlocks { blocks, .. } => blocks
                .iter()
                .any(|block| Self::is_anthropic_thinking_block_json(&block.block_json)),
            _ => false,
        }
    }

    /// Whether this state carries Anthropic prefix-bound thinking matching an
    /// optional `(provider_id, model_id)` filter.
    pub fn matches_anthropic_thinking_scope(&self, provider_id: Option<&str>, model_id: Option<&str>) -> bool {
        if !self.has_prefix_bound_thinking() {
            return false;
        }
        if let Some(model) = model_id
            && self.producer.model != model
        {
            return false;
        }
        if let Some(target_provider) = provider_id {
            match &self.payload {
                ProviderStatePayload::AnthropicContentBlocks {
                    provider_id: Some(stored_provider),
                    ..
                } if stored_provider != target_provider => return false,
                _ => {}
            }
        }
        true
    }

    pub fn google_signatures_for(&self, protocol: &str, model: &str) -> Option<&[GoogleThoughtSignature]> {
        if self.producer.vendor != "google" || self.producer.protocol != protocol || self.producer.model != model {
            return None;
        }
        match &self.payload {
            ProviderStatePayload::GoogleThoughtSignatures { signatures } => Some(signatures),
            _ => None,
        }
    }

    pub fn google_interaction_steps_for(&self, model: &str) -> Option<&[GoogleInteractionStep]> {
        if self.producer.vendor != "google"
            || self.producer.protocol != GOOGLE_INTERACTIONS_PROTOCOL
            || self.producer.model != model
        {
            return None;
        }
        match &self.payload {
            ProviderStatePayload::GoogleInteractionsSteps { steps, .. } if !steps.is_empty() => Some(steps),
            _ => None,
        }
    }

    /// Completed upstream interaction ID suitable for `previous_interaction_id`,
    /// scoped to `provider_id` so two Google provider rows cannot chain across
    /// accounts or endpoints.
    pub fn google_interaction_id_for(&self, provider_id: Option<&str>) -> Option<&str> {
        if self.producer.vendor != "google" || self.producer.protocol != GOOGLE_INTERACTIONS_PROTOCOL {
            return None;
        }
        match &self.payload {
            ProviderStatePayload::GoogleInteractionsSteps {
                interaction_id: Some(id),
                provider_id: stored_provider,
                ..
            } if stored_provider.as_deref() == provider_id => Some(id.as_str()),
            _ => None,
        }
    }

    /// The reasoning to replay, in the order it was produced.
    ///
    /// Model-matched like the two above: reasoning from one model is not
    /// something another can be asked to continue from, and the upstream would
    /// reject it. Switching models mid-conversation therefore starts the
    /// reasoning chain over rather than sending something that cannot be used.
    pub fn codex_reasoning_for(&self, model: &str) -> Option<&[CodexReasoningItem]> {
        self.responses_reasoning_for("openai", CODEX_RESPONSES_PROTOCOL, model)
    }

    /// Model-, vendor-, and protocol-matched encrypted reasoning items for a
    /// `store: false` Responses API turn.
    pub fn responses_reasoning_for(&self, vendor: &str, protocol: &str, model: &str) -> Option<&[CodexReasoningItem]> {
        if self.producer.vendor != vendor || self.producer.protocol != protocol || self.producer.model != model {
            return None;
        }
        match &self.payload {
            ProviderStatePayload::CodexReasoning { items } => Some(items),
            ProviderStatePayload::ResponsesTurn { reasoning, .. } if !reasoning.is_empty() => Some(reasoning),
            _ => None,
        }
    }

    /// Completed upstream response ID (`resp_...`) suitable for
    /// `previous_response_id`, scoped to `vendor` and `provider_id` so two
    /// provider rows / accounts cannot chain across each other.
    pub fn responses_stored_id_for(&self, vendor: &str, provider_id: Option<&str>) -> Option<&str> {
        if self.producer.vendor != vendor || self.producer.protocol != RESPONSES_PROTOCOL {
            return None;
        }
        match &self.payload {
            ProviderStatePayload::ResponsesTurn {
                response_id: Some(id),
                provider_id: stored_provider,
                ..
            } if stored_provider.as_deref() == provider_id => Some(id.as_str()),
            _ => None,
        }
    }

    /// The phase to send back with this turn's assistant message.
    ///
    /// **Not model-matched, which is the one place this parts company with the
    /// reasoning above.** That is an encrypted blob bound to the model that
    /// produced it, and handing another one back is a 400. A phase is a plain
    /// label about what an assistant message *was* — the next model is being
    /// shown that message either way, and withholding the label from it is
    /// precisely the degradation the field exists to prevent. The vendor and
    /// protocol checks are what keep it off a reply that came from somewhere
    /// else entirely.
    pub fn responses_phase(&self) -> Option<ResponseMessagePhase> {
        if !matches!(self.producer.vendor.as_str(), "openai" | "xai" | "deepseek")
            || !matches!(
                self.producer.protocol.as_str(),
                RESPONSES_PROTOCOL | CODEX_RESPONSES_PROTOCOL
            )
        {
            return None;
        }
        match &self.payload {
            ProviderStatePayload::ResponsesTurn { phase, .. } => *phase,
            _ => None,
        }
    }

    fn validate(&self) -> Result<(), String> {
        if self.version != STORAGE_VERSION {
            return Err(format!("unsupported provider-state version {}", self.version));
        }
        if self.producer.vendor.is_empty() || self.producer.protocol.is_empty() || self.producer.model.is_empty() {
            return Err("provider-state producer is incomplete".into());
        }
        match &self.payload {
            ProviderStatePayload::GoogleThoughtSignatures { signatures } => {
                if self.producer.vendor != "google"
                    || !matches!(
                        self.producer.protocol.as_str(),
                        GOOGLE_OPENAI_CHAT_PROTOCOL | GOOGLE_GENERATE_CONTENT_PROTOCOL
                    )
                {
                    return Err("Google thought signatures have the wrong producer".into());
                }
                if signatures.is_empty() || signatures.iter().any(|s| s.signature.is_empty()) {
                    return Err("Google thought signatures are empty".into());
                }
            }
            ProviderStatePayload::GoogleInteractionsSteps {
                steps,
                interaction_id,
                provider_id,
            } => {
                if self.producer.vendor != "google" || self.producer.protocol != GOOGLE_INTERACTIONS_PROTOCOL {
                    return Err("Google Interactions steps have the wrong producer".into());
                }
                if steps.iter().any(|step| step.step_json.is_empty()) {
                    return Err("Google Interactions steps are empty".into());
                }
                if interaction_id.as_deref().is_some_and(str::is_empty) {
                    return Err("Google Interactions stored id is empty".into());
                }
                if provider_id.as_deref().is_some_and(str::is_empty) {
                    return Err("Google Interactions provider_id is empty".into());
                }
                if provider_id.is_some() && interaction_id.is_none() {
                    return Err("Google Interactions provider_id requires an interaction_id".into());
                }
                if steps.is_empty() && interaction_id.is_none() {
                    return Err("Google Interactions steps are empty".into());
                }
            }
            ProviderStatePayload::AnthropicThinkingSignature { signature } => {
                if self.producer.vendor != "anthropic" || self.producer.protocol != "messages" {
                    return Err("Anthropic thinking signature has the wrong producer".into());
                }
                if signature.is_empty() {
                    return Err("Anthropic thinking signature is empty".into());
                }
            }
            ProviderStatePayload::AnthropicContentBlocks {
                blocks,
                provider_id,
                prefix_digest,
            } => {
                if self.producer.vendor != "anthropic" || self.producer.protocol != "messages" {
                    return Err("Anthropic content blocks have the wrong producer".into());
                }
                if blocks.is_empty() || blocks.iter().any(|block| block.block_json.is_empty()) {
                    return Err("Anthropic content blocks are empty".into());
                }
                if provider_id.as_deref().is_some_and(str::is_empty) {
                    return Err("Anthropic content blocks provider_id is empty".into());
                }
                if prefix_digest.as_deref().is_some_and(str::is_empty) {
                    return Err("Anthropic content blocks prefix_digest is empty".into());
                }
            }
            ProviderStatePayload::CodexReasoning { items } => {
                if self.producer.vendor != "openai" || self.producer.protocol != CODEX_RESPONSES_PROTOCOL {
                    return Err("Codex reasoning has the wrong producer".into());
                }
                if items.is_empty() || items.iter().any(|item| item.item_json.is_empty()) {
                    return Err("Codex reasoning is empty".into());
                }
            }
            ProviderStatePayload::ResponsesTurn {
                reasoning,
                phase,
                response_id,
                provider_id,
            } => {
                if !matches!(self.producer.vendor.as_str(), "openai" | "xai" | "deepseek")
                    || !matches!(
                        self.producer.protocol.as_str(),
                        RESPONSES_PROTOCOL | CODEX_RESPONSES_PROTOCOL
                    )
                {
                    return Err("a Responses turn has the wrong producer".into());
                }
                if self.producer.protocol == CODEX_RESPONSES_PROTOCOL && self.producer.vendor != "openai" {
                    return Err("Codex Responses turn must use the openai vendor".into());
                }
                if reasoning.iter().any(|item| item.item_json.is_empty()) {
                    return Err("Responses reasoning is empty".into());
                }
                if response_id.as_deref().is_some_and(str::is_empty) {
                    return Err("Responses stored id is empty".into());
                }
                if provider_id.as_deref().is_some_and(str::is_empty) {
                    return Err("Responses provider_id is empty".into());
                }
                if provider_id.is_some() && response_id.is_none() {
                    return Err("Responses provider_id requires a response_id".into());
                }
                // Codex is always `store: false` and never carries a server-stored response_id.
                if response_id.is_some() && self.producer.protocol != RESPONSES_PROTOCOL {
                    return Err("Codex Responses turn cannot carry a server-stored response_id".into());
                }
                if reasoning.is_empty() && phase.is_none() && response_id.is_none() {
                    return Err("a Responses turn carries nothing".into());
                }
            }
        }
        Ok(())
    }
}

impl From<&ProviderState> for StoredProviderStateV1 {
    fn from(state: &ProviderState) -> Self {
        let producer = || StoredProviderStateProducer {
            vendor: state.producer.vendor.clone(),
            protocol: state.producer.protocol.clone(),
            model: state.producer.model.clone(),
        };
        match &state.payload {
            ProviderStatePayload::GoogleThoughtSignatures { signatures } => {
                StoredProviderStateV1::GoogleThoughtSignatures {
                    version: state.version,
                    producer: producer(),
                    payload: StoredGoogleThoughtSignaturesPayload {
                        signatures: signatures
                            .iter()
                            .map(|item| StoredGoogleThoughtSignature {
                                location: StoredGoogleSignatureLocation::from(&item.location),
                                signature: item.signature.clone(),
                            })
                            .collect(),
                    },
                }
            }
            ProviderStatePayload::GoogleInteractionsSteps {
                steps,
                interaction_id,
                provider_id,
            } => StoredProviderStateV1::GoogleInteractionsSteps {
                version: state.version,
                producer: producer(),
                payload: StoredGoogleInteractionsStepsPayload {
                    steps: steps
                        .iter()
                        .map(|step| StoredGoogleInteractionStep {
                            position: step.position,
                            step_json: step.step_json.clone(),
                        })
                        .collect(),
                    interaction_id: interaction_id.clone(),
                    provider_id: provider_id.clone(),
                },
            },
            ProviderStatePayload::AnthropicThinkingSignature { signature } => {
                StoredProviderStateV1::AnthropicThinkingSignature {
                    version: state.version,
                    producer: producer(),
                    payload: StoredAnthropicThinkingSignaturePayload {
                        signature: signature.clone(),
                    },
                }
            }
            ProviderStatePayload::AnthropicContentBlocks {
                blocks,
                provider_id,
                prefix_digest,
            } => StoredProviderStateV1::AnthropicContentBlocks {
                version: state.version,
                producer: producer(),
                payload: StoredAnthropicContentBlocksPayload {
                    blocks: blocks
                        .iter()
                        .map(|block| StoredAnthropicContentBlock {
                            position: block.position,
                            block_json: block.block_json.clone(),
                        })
                        .collect(),
                    provider_id: provider_id.clone(),
                    prefix_digest: prefix_digest.clone(),
                },
            },
            ProviderStatePayload::CodexReasoning { items } => StoredProviderStateV1::CodexReasoning {
                version: state.version,
                producer: producer(),
                payload: StoredCodexReasoningPayload {
                    items: items
                        .iter()
                        .map(|item| StoredCodexReasoningItem {
                            position: item.position,
                            item_json: item.item_json.clone(),
                        })
                        .collect(),
                },
            },
            ProviderStatePayload::ResponsesTurn {
                reasoning,
                phase,
                response_id,
                provider_id,
            } => StoredProviderStateV1::ResponsesTurn {
                version: state.version,
                producer: producer(),
                payload: StoredResponsesTurnPayload {
                    reasoning: reasoning
                        .iter()
                        .map(|item| StoredCodexReasoningItem {
                            position: item.position,
                            item_json: item.item_json.clone(),
                        })
                        .collect(),
                    phase: phase.map(StoredResponseMessagePhase::from),
                    response_id: response_id.clone(),
                    provider_id: provider_id.clone(),
                },
            },
        }
    }
}

impl From<ResponseMessagePhase> for StoredResponseMessagePhase {
    fn from(phase: ResponseMessagePhase) -> Self {
        match phase {
            ResponseMessagePhase::Commentary => Self::Commentary,
            ResponseMessagePhase::FinalAnswer => Self::FinalAnswer,
        }
    }
}

impl From<StoredResponseMessagePhase> for ResponseMessagePhase {
    fn from(phase: StoredResponseMessagePhase) -> Self {
        match phase {
            StoredResponseMessagePhase::Commentary => Self::Commentary,
            StoredResponseMessagePhase::FinalAnswer => Self::FinalAnswer,
        }
    }
}

impl From<StoredProviderStateV1> for ProviderState {
    fn from(stored: StoredProviderStateV1) -> Self {
        let (version, producer, payload) = match stored {
            StoredProviderStateV1::GoogleThoughtSignatures {
                version,
                producer,
                payload,
            } => (
                version,
                producer,
                ProviderStatePayload::GoogleThoughtSignatures {
                    signatures: payload
                        .signatures
                        .into_iter()
                        .map(|item| GoogleThoughtSignature {
                            location: GoogleSignatureLocation::from(item.location),
                            signature: item.signature,
                        })
                        .collect(),
                },
            ),
            StoredProviderStateV1::GoogleInteractionsSteps {
                version,
                producer,
                payload,
            } => (
                version,
                producer,
                ProviderStatePayload::GoogleInteractionsSteps {
                    steps: payload
                        .steps
                        .into_iter()
                        .map(|step| GoogleInteractionStep {
                            position: step.position,
                            step_json: step.step_json,
                        })
                        .collect(),
                    interaction_id: payload.interaction_id,
                    provider_id: payload.provider_id,
                },
            ),
            StoredProviderStateV1::AnthropicThinkingSignature {
                version,
                producer,
                payload,
            } => (
                version,
                producer,
                ProviderStatePayload::AnthropicThinkingSignature {
                    signature: payload.signature,
                },
            ),
            StoredProviderStateV1::AnthropicContentBlocks {
                version,
                producer,
                payload,
            } => (
                version,
                producer,
                ProviderStatePayload::AnthropicContentBlocks {
                    blocks: payload
                        .blocks
                        .into_iter()
                        .map(|block| AnthropicContentBlock {
                            position: block.position,
                            block_json: block.block_json,
                        })
                        .collect(),
                    provider_id: payload.provider_id,
                    prefix_digest: payload.prefix_digest,
                },
            ),
            StoredProviderStateV1::CodexReasoning {
                version,
                producer,
                payload,
            } => (
                version,
                producer,
                ProviderStatePayload::CodexReasoning {
                    items: payload
                        .items
                        .into_iter()
                        .map(|item| CodexReasoningItem {
                            position: item.position,
                            item_json: item.item_json,
                        })
                        .collect(),
                },
            ),
            StoredProviderStateV1::ResponsesTurn {
                version,
                producer,
                payload,
            } => (
                version,
                producer,
                ProviderStatePayload::ResponsesTurn {
                    reasoning: payload
                        .reasoning
                        .into_iter()
                        .map(|item| CodexReasoningItem {
                            position: item.position,
                            item_json: item.item_json,
                        })
                        .collect(),
                    phase: payload.phase.map(ResponseMessagePhase::from),
                    response_id: payload.response_id,
                    provider_id: payload.provider_id,
                },
            ),
        };
        Self {
            version,
            producer: ProviderStateProducer {
                vendor: producer.vendor,
                protocol: producer.protocol,
                model: producer.model,
            },
            payload,
        }
    }
}

impl From<&GoogleSignatureLocation> for StoredGoogleSignatureLocation {
    fn from(location: &GoogleSignatureLocation) -> Self {
        match location {
            GoogleSignatureLocation::Message => Self::Message(StoredGoogleMessageLocation {
                kind: StoredGoogleMessageLocationKind::Message,
            }),
            GoogleSignatureLocation::ContentPart { index } => Self::ContentPart(StoredGoogleContentPartLocation {
                kind: StoredGoogleContentPartLocationKind::ContentPart,
                index: *index,
            }),
            GoogleSignatureLocation::ToolCall { index, call_id } => Self::ToolCall(StoredGoogleToolCallLocation {
                kind: StoredGoogleToolCallLocationKind::ToolCall,
                index: *index,
                call_id: call_id.clone(),
            }),
        }
    }
}

impl From<StoredGoogleSignatureLocation> for GoogleSignatureLocation {
    fn from(location: StoredGoogleSignatureLocation) -> Self {
        match location {
            StoredGoogleSignatureLocation::Message(_) => Self::Message,
            StoredGoogleSignatureLocation::ContentPart(location) => Self::ContentPart { index: location.index },
            StoredGoogleSignatureLocation::ToolCall(location) => Self::ToolCall {
                index: location.index,
                call_id: location.call_id,
            },
        }
    }
}

#[derive(Default)]
pub struct ProviderStateAccumulator {
    state: Option<ProviderState>,
}

impl ProviderStateAccumulator {
    pub fn apply(&mut self, update: ProviderStateUpdate) -> Result<(), String> {
        match update {
            ProviderStateUpdate::AnthropicContentBlock {
                model,
                position,
                block_json,
                provider_id,
                prefix_digest,
            } => {
                if block_json.is_empty() {
                    return Ok(());
                }
                let arriving = AnthropicContentBlock { position, block_json };
                match self.state.as_mut() {
                    None => {
                        self.state = Some(ProviderState {
                            version: STORAGE_VERSION,
                            producer: ProviderStateProducer {
                                vendor: "anthropic".into(),
                                protocol: "messages".into(),
                                model,
                            },
                            payload: ProviderStatePayload::AnthropicContentBlocks {
                                blocks: vec![arriving],
                                provider_id,
                                prefix_digest,
                            },
                        });
                    }
                    Some(ProviderState {
                        producer,
                        payload:
                            ProviderStatePayload::AnthropicContentBlocks {
                                blocks,
                                provider_id: existing_provider,
                                prefix_digest: existing_digest,
                            },
                        ..
                    }) if producer.model == model && *existing_provider == provider_id => {
                        // One announcement per block, but a repeat at the same
                        // index would otherwise be replayed twice.
                        match blocks.iter_mut().find(|block| block.position == arriving.position) {
                            Some(existing) => *existing = arriving,
                            None => blocks.push(arriving),
                        }
                        if existing_digest.is_none() {
                            *existing_digest = prefix_digest;
                        }
                        blocks.sort_by_key(|block| block.position);
                    }
                    Some(_) => return Err("a response mixed incompatible provider state".into()),
                }
            }
            ProviderStateUpdate::CodexReasoningItem {
                model,
                position,
                item_json,
            } => {
                if item_json.is_empty() {
                    return Ok(());
                }
                let arriving = CodexReasoningItem { position, item_json };
                match self.state.as_mut() {
                    None => {
                        self.state = Some(ProviderState {
                            version: STORAGE_VERSION,
                            producer: ProviderStateProducer {
                                vendor: "openai".into(),
                                protocol: CODEX_RESPONSES_PROTOCOL.into(),
                                model,
                            },
                            payload: ProviderStatePayload::ResponsesTurn {
                                reasoning: vec![arriving],
                                phase: None,
                                response_id: None,
                                provider_id: None,
                            },
                        });
                    }
                    Some(ProviderState {
                        producer,
                        payload: ProviderStatePayload::ResponsesTurn { reasoning, .. },
                        ..
                    }) if producer.vendor == "openai"
                        && producer.model == model
                        && producer.protocol == CODEX_RESPONSES_PROTOCOL =>
                    {
                        // The upstream announces an item once, but a repeat
                        // would otherwise be replayed twice at the same index.
                        match reasoning.iter_mut().find(|item| item.position == arriving.position) {
                            Some(existing) => *existing = arriving,
                            None => reasoning.push(arriving),
                        }
                    }
                    Some(_) => return Err("a response mixed incompatible provider state".into()),
                }
            }
            ProviderStateUpdate::ResponsesReasoningItem {
                vendor,
                protocol,
                model,
                position,
                item_json,
            } => {
                if item_json.is_empty() {
                    return Ok(());
                }
                let arriving = CodexReasoningItem { position, item_json };
                match self.state.as_mut() {
                    None => {
                        self.state = Some(ProviderState {
                            version: STORAGE_VERSION,
                            producer: ProviderStateProducer {
                                vendor,
                                protocol,
                                model,
                            },
                            payload: ProviderStatePayload::ResponsesTurn {
                                reasoning: vec![arriving],
                                phase: None,
                                response_id: None,
                                provider_id: None,
                            },
                        });
                    }
                    Some(ProviderState {
                        producer,
                        payload: ProviderStatePayload::ResponsesTurn { reasoning, .. },
                        ..
                    }) if producer.vendor == vendor && producer.model == model && producer.protocol == protocol => {
                        match reasoning.iter_mut().find(|item| item.position == arriving.position) {
                            Some(existing) => *existing = arriving,
                            None => reasoning.push(arriving),
                        }
                        reasoning.sort_by_key(|item| item.position);
                    }
                    Some(_) => return Err("a response mixed incompatible provider state".into()),
                }
            }
            ProviderStateUpdate::ResponsesMessagePhase {
                vendor,
                protocol,
                model,
                phase,
            } => {
                match self.state.as_mut() {
                    None => {
                        self.state = Some(ProviderState {
                            version: STORAGE_VERSION,
                            producer: ProviderStateProducer {
                                vendor,
                                protocol,
                                model,
                            },
                            payload: ProviderStatePayload::ResponsesTurn {
                                reasoning: Vec::new(),
                                phase: Some(phase),
                                response_id: None,
                                provider_id: None,
                            },
                        });
                    }
                    Some(ProviderState {
                        producer,
                        payload: ProviderStatePayload::ResponsesTurn { phase: existing, .. },
                        ..
                    }) if producer.vendor == vendor && producer.model == model && producer.protocol == protocol => {
                        // **The last message item's phase wins, and that is a
                        // limitation rather than a choice.** One round is one
                        // response and one row, whose `content` is every
                        // message item of that response joined — so only one
                        // label can travel with it. A response that narrates
                        // and then answers gets `final_answer`, which is what
                        // the merged text ends as; the narration inside it is
                        // labelled with the answer's phase and nothing here can
                        // say otherwise without splitting the row.
                        *existing = Some(phase);
                    }
                    Some(_) => return Err("a response mixed incompatible provider state".into()),
                }
            }
            ProviderStateUpdate::ResponsesStoredId {
                vendor,
                protocol,
                model,
                response_id,
                provider_id,
            } => {
                if response_id.is_empty() {
                    return Ok(());
                }
                match self.state.as_mut() {
                    None => {
                        self.state = Some(ProviderState {
                            version: STORAGE_VERSION,
                            producer: ProviderStateProducer {
                                vendor,
                                protocol,
                                model,
                            },
                            payload: ProviderStatePayload::ResponsesTurn {
                                reasoning: Vec::new(),
                                phase: None,
                                response_id: Some(response_id),
                                provider_id,
                            },
                        });
                    }
                    Some(ProviderState {
                        producer,
                        payload:
                            ProviderStatePayload::ResponsesTurn {
                                response_id: existing_id,
                                provider_id: existing_provider,
                                ..
                            },
                        ..
                    }) if producer.vendor == vendor && producer.model == model && producer.protocol == protocol => {
                        *existing_id = Some(response_id);
                        *existing_provider = provider_id;
                    }
                    Some(_) => return Err("a response mixed incompatible provider state".into()),
                }
            }
            ProviderStateUpdate::GoogleThoughtSignatureDelta {
                protocol,
                model,
                location,
                delta,
            } => {
                if delta.is_empty() {
                    return Ok(());
                }
                match self.state.as_mut() {
                    None => {
                        self.state = Some(ProviderState {
                            version: STORAGE_VERSION,
                            producer: ProviderStateProducer {
                                vendor: "google".into(),
                                protocol,
                                model,
                            },
                            payload: ProviderStatePayload::GoogleThoughtSignatures {
                                signatures: vec![GoogleThoughtSignature {
                                    location,
                                    signature: delta,
                                }],
                            },
                        });
                    }
                    Some(ProviderState {
                        producer,
                        payload: ProviderStatePayload::GoogleThoughtSignatures { signatures },
                        ..
                    }) if producer.protocol == protocol && producer.model == model => {
                        if let Some(existing) = signatures.iter_mut().find(|s| same_location(&s.location, &location)) {
                            merge_location(&mut existing.location, location);
                            existing.signature.push_str(&delta);
                        } else {
                            signatures.push(GoogleThoughtSignature {
                                location,
                                signature: delta,
                            });
                        }
                    }
                    Some(_) => return Err("a response mixed incompatible provider state".into()),
                }
            }
            ProviderStateUpdate::GoogleInteractionsStep {
                model,
                position,
                step_json,
            } => {
                if step_json.is_empty() {
                    return Ok(());
                }
                let arriving = GoogleInteractionStep { position, step_json };
                match self.state.as_mut() {
                    None => {
                        self.state = Some(ProviderState {
                            version: STORAGE_VERSION,
                            producer: ProviderStateProducer {
                                vendor: "google".into(),
                                protocol: GOOGLE_INTERACTIONS_PROTOCOL.into(),
                                model,
                            },
                            payload: ProviderStatePayload::GoogleInteractionsSteps {
                                steps: vec![arriving],
                                interaction_id: None,
                                provider_id: None,
                            },
                        });
                    }
                    Some(ProviderState {
                        producer,
                        payload: ProviderStatePayload::GoogleInteractionsSteps { steps, .. },
                        ..
                    }) if producer.model == model && producer.protocol == GOOGLE_INTERACTIONS_PROTOCOL => {
                        match steps.iter_mut().find(|step| step.position == arriving.position) {
                            Some(existing) => *existing = arriving,
                            None => steps.push(arriving),
                        }
                        steps.sort_by_key(|step| step.position);
                    }
                    Some(_) => return Err("a response mixed incompatible provider state".into()),
                }
            }
            ProviderStateUpdate::GoogleInteractionStoredId {
                model,
                interaction_id,
                provider_id,
            } => {
                if interaction_id.is_empty() {
                    return Ok(());
                }
                match self.state.as_mut() {
                    None => {
                        self.state = Some(ProviderState {
                            version: STORAGE_VERSION,
                            producer: ProviderStateProducer {
                                vendor: "google".into(),
                                protocol: GOOGLE_INTERACTIONS_PROTOCOL.into(),
                                model,
                            },
                            payload: ProviderStatePayload::GoogleInteractionsSteps {
                                steps: Vec::new(),
                                interaction_id: Some(interaction_id),
                                provider_id,
                            },
                        });
                    }
                    Some(ProviderState {
                        producer,
                        payload:
                            ProviderStatePayload::GoogleInteractionsSteps {
                                interaction_id: existing_id,
                                provider_id: existing_provider,
                                ..
                            },
                        ..
                    }) if producer.model == model && producer.protocol == GOOGLE_INTERACTIONS_PROTOCOL => {
                        *existing_id = Some(interaction_id);
                        *existing_provider = provider_id;
                    }
                    Some(_) => return Err("a response mixed incompatible provider state".into()),
                }
            }
        }
        Ok(())
    }

    pub fn finish(self) -> Option<ProviderState> {
        self.state
    }
}

fn same_location(a: &GoogleSignatureLocation, b: &GoogleSignatureLocation) -> bool {
    match (a, b) {
        (GoogleSignatureLocation::Message, GoogleSignatureLocation::Message) => true,
        (GoogleSignatureLocation::ContentPart { index: a }, GoogleSignatureLocation::ContentPart { index: b }) => {
            a == b
        }
        (GoogleSignatureLocation::ToolCall { index: a, .. }, GoogleSignatureLocation::ToolCall { index: b, .. }) => {
            a == b
        }
        _ => false,
    }
}

fn merge_location(existing: &mut GoogleSignatureLocation, incoming: GoogleSignatureLocation) {
    if let (
        GoogleSignatureLocation::ToolCall { call_id: current, .. },
        GoogleSignatureLocation::ToolCall { call_id: incoming, .. },
    ) = (existing, incoming)
        && current.is_none()
    {
        *current = incoming;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_references_come_from_search_results_not_from_call_arguments() {
        let mut acc = ProviderStateAccumulator::default();
        for (position, block_json) in [
            r#"{"type":"server_tool_use","id":"srvtoolu_1","name":"tool_search_tool_bm25","input":{"query":"x"}}"#,
            r#"{"type":"tool_search_tool_result","tool_use_id":"srvtoolu_1","content":{"type":"tool_search_tool_search_result","tool_references":[{"type":"tool_reference","tool_name":"mcp_x"}]}}"#,
            r#"{"type":"tool_use","id":"toolu_1","name":"write_file","input":{"text":{"type":"tool_reference","tool_name":"not_a_reference"}}}"#,
        ]
        .into_iter()
        .enumerate()
        {
            acc.apply(ProviderStateUpdate::AnthropicContentBlock {
                model: "claude-opus-5-5".into(),
                position,
                block_json: block_json.into(),
                provider_id: None,
                prefix_digest: None,
            })
            .unwrap();
        }
        let state = acc.finish().unwrap();
        assert_eq!(
            state.anthropic_tool_references("claude-opus-5-5", None).unwrap(),
            ["mcp_x"]
        );
        assert!(
            state
                .anthropic_tool_references("claude-sonnet-5-5", None)
                .unwrap()
                .is_empty(),
            "blocks another model will not be sent refer to nothing"
        );
    }

    #[test]
    fn storage_round_trip_is_versioned_and_typed() {
        let mut acc = ProviderStateAccumulator::default();
        acc.apply(ProviderStateUpdate::GoogleThoughtSignatureDelta {
            protocol: GOOGLE_OPENAI_CHAT_PROTOCOL.into(),
            model: "gemini-3.7-flash".into(),
            location: GoogleSignatureLocation::ToolCall {
                index: 0,
                call_id: Some("call-1".into()),
            },
            delta: "sig".into(),
        })
        .unwrap();
        let state = acc.finish().unwrap();
        let raw = state.to_storage_json().unwrap();
        assert_eq!(ProviderState::from_storage_json(&raw).unwrap(), state);
        assert!(raw.contains("google_thought_signatures"));
    }

    #[test]
    fn google_interactions_steps_round_trip_for_stateless_replay() {
        let mut acc = ProviderStateAccumulator::default();
        acc.apply(ProviderStateUpdate::GoogleInteractionsStep {
            model: "gemini-3.8-flash".into(),
            position: 0,
            step_json: r#"{"type":"thought","summary":[{"type":"text","text":"reason"}]}"#.into(),
        })
        .unwrap();
        acc.apply(ProviderStateUpdate::GoogleInteractionsStep {
            model: "gemini-3.8-flash".into(),
            position: 1,
            step_json: r#"{"type":"model_output","content":[{"type":"text","text":"answer"}]}"#.into(),
        })
        .unwrap();
        let state = acc.finish().unwrap();
        let raw = state.to_storage_json().unwrap();
        assert!(raw.contains("google_interactions_steps"));
        assert_eq!(ProviderState::from_storage_json(&raw).unwrap(), state);
        assert_eq!(state.google_interaction_steps_for("gemini-3.8-flash").unwrap().len(), 2);
    }

    #[test]
    fn native_content_part_state_round_trips_with_its_protocol() {
        let mut acc = ProviderStateAccumulator::default();
        acc.apply(ProviderStateUpdate::GoogleThoughtSignatureDelta {
            protocol: GOOGLE_GENERATE_CONTENT_PROTOCOL.into(),
            model: "gemini-3.7-flash".into(),
            location: GoogleSignatureLocation::ContentPart { index: 2 },
            delta: "native-sig".into(),
        })
        .unwrap();
        let state = acc.finish().unwrap();
        let raw = state.to_storage_json().unwrap();
        let restored = ProviderState::from_storage_json(&raw).unwrap();
        assert_eq!(restored, state);
        assert!(raw.contains("google_generate_content"));
        assert!(raw.contains("content_part"));
    }

    #[test]
    fn unknown_storage_version_is_rejected() {
        let raw = r#"{"version":2,"producer":{"vendor":"anthropic","protocol":"messages","model":"m"},"kind":"anthropic_thinking_signature","payload":{"signature":"sig"}}"#;
        assert!(ProviderState::from_storage_json(raw).unwrap_err().contains("version"));
    }

    fn valid_stored_google_state() -> serde_json::Value {
        serde_json::json!({
            "version": 1,
            "producer": {
                "vendor": "google",
                "protocol": GOOGLE_OPENAI_CHAT_PROTOCOL,
                "model": "gemini-3.7-flash"
            },
            "kind": "google_thought_signatures",
            "payload": {
                "signatures": [{
                    "location": { "type": "message" },
                    "signature": "sig"
                }]
            }
        })
    }

    fn rejects_stored_value(value: serde_json::Value) {
        let raw = serde_json::to_string(&value).unwrap();
        assert!(ProviderState::from_storage_json(&raw).is_err(), "{raw}");
    }

    #[test]
    fn unknown_top_level_provider_state_fields_are_rejected() {
        let mut value = valid_stored_google_state();
        value["future"] = serde_json::json!(true);
        rejects_stored_value(value);
    }

    #[test]
    fn unknown_nested_provider_state_fields_are_rejected() {
        let mut producer = valid_stored_google_state();
        producer["producer"]["future"] = serde_json::json!(true);
        rejects_stored_value(producer);

        let mut payload = valid_stored_google_state();
        payload["payload"]["future"] = serde_json::json!(true);
        rejects_stored_value(payload);

        let mut signature = valid_stored_google_state();
        signature["payload"]["signatures"][0]["future"] = serde_json::json!(true);
        rejects_stored_value(signature);

        let mut location = valid_stored_google_state();
        location["payload"]["signatures"][0]["location"]["future"] = serde_json::json!(true);
        rejects_stored_value(location);
    }

    #[test]
    fn unknown_codex_item_fields_are_rejected() {
        let mut acc = ProviderStateAccumulator::default();
        acc.apply(codex_item(0, "rs_strict")).unwrap();
        let mut value: serde_json::Value =
            serde_json::from_str(&acc.finish().unwrap().to_storage_json().unwrap()).unwrap();
        value["payload"]["reasoning"][0]["future"] = serde_json::json!(true);
        rejects_stored_value(value);
    }

    fn phase_update(protocol: &str, phase: ResponseMessagePhase) -> ProviderStateUpdate {
        ProviderStateUpdate::ResponsesMessagePhase {
            vendor: "openai".into(),
            protocol: protocol.into(),
            model: "gpt-5.6".into(),
            phase,
        }
    }

    /// The reasoning and the phase are two facts about one reply, so they share
    /// a payload — holding them as two would be the "mixed incompatible" error,
    /// which is meant for two vendors.
    #[test]
    fn a_turns_reasoning_and_phase_live_in_one_payload() {
        let mut acc = ProviderStateAccumulator::default();
        acc.apply(codex_item(0, "rs_1")).unwrap();
        acc.apply(phase_update(
            CODEX_RESPONSES_PROTOCOL,
            ResponseMessagePhase::FinalAnswer,
        ))
        .unwrap();
        let state = acc.finish().unwrap();

        assert_eq!(state.codex_reasoning_for("gpt-5.6").unwrap().len(), 1);
        assert_eq!(state.responses_phase(), Some(ResponseMessagePhase::FinalAnswer));

        let raw = state.to_storage_json().unwrap();
        assert!(raw.contains("responses_turn"));
        assert!(raw.contains("final_answer"));
        assert_eq!(ProviderState::from_storage_json(&raw).unwrap(), state);
    }

    /// The ordinary Responses API stores its own reasoning, so a phase is all
    /// there is to keep — and it is kept under its own protocol.
    #[test]
    fn a_phase_alone_is_state_worth_storing() {
        let mut acc = ProviderStateAccumulator::default();
        acc.apply(phase_update(RESPONSES_PROTOCOL, ResponseMessagePhase::Commentary))
            .unwrap();
        let state = acc.finish().unwrap();

        assert_eq!(state.responses_phase(), Some(ResponseMessagePhase::Commentary));
        // Not the Codex shape, so nothing replayable came back with it.
        assert!(state.codex_reasoning_for("gpt-5.6").is_none());
        assert_eq!(
            ProviderState::from_storage_json(&state.to_storage_json().unwrap()).unwrap(),
            state
        );
    }

    /// One round is one row whose content is every message item joined, so only
    /// one label can travel with it; the one the response ended on is the one
    /// the merged text ends as.
    #[test]
    fn the_last_message_items_phase_is_the_one_kept() {
        let mut acc = ProviderStateAccumulator::default();
        acc.apply(phase_update(RESPONSES_PROTOCOL, ResponseMessagePhase::Commentary))
            .unwrap();
        acc.apply(phase_update(RESPONSES_PROTOCOL, ResponseMessagePhase::FinalAnswer))
            .unwrap();
        assert_eq!(
            acc.finish().unwrap().responses_phase(),
            Some(ResponseMessagePhase::FinalAnswer)
        );
    }

    /// Unlike the reasoning beside it, the phase is a plain label rather than a
    /// blob bound to the model that made it: the next model is shown that
    /// message either way, and withholding the label is the degradation the
    /// field exists to prevent.
    #[test]
    fn a_phase_survives_a_model_switch_while_the_reasoning_does_not() {
        let mut acc = ProviderStateAccumulator::default();
        acc.apply(codex_item(0, "rs_1")).unwrap();
        acc.apply(phase_update(
            CODEX_RESPONSES_PROTOCOL,
            ResponseMessagePhase::FinalAnswer,
        ))
        .unwrap();
        let state = acc.finish().unwrap();

        assert!(state.codex_reasoning_for("gpt-5.4").is_none());
        assert_eq!(state.responses_phase(), Some(ResponseMessagePhase::FinalAnswer));
    }

    /// Another vendor's reply has no phase to give, whatever it stored.
    #[test]
    fn another_vendors_state_offers_no_phase() {
        let mut acc = ProviderStateAccumulator::default();
        acc.apply(anthropic_block(
            0,
            r#"{"type":"thinking","thinking":"hm","signature":"sig"}"#,
        ))
        .unwrap();
        assert!(acc.finish().unwrap().responses_phase().is_none());
    }

    /// Rows written before the phase had anywhere to live still read.
    #[test]
    fn legacy_codex_reasoning_rows_still_read() {
        let raw = r#"{"version":1,"producer":{"vendor":"openai","protocol":"codex_responses","model":"gpt-5.6"},"kind":"codex_reasoning","payload":{"items":[{"position":0,"item_json":"{\"type\":\"reasoning\"}"}]}}"#;
        let state = ProviderState::from_storage_json(raw).unwrap();
        assert_eq!(state.codex_reasoning_for("gpt-5.6").unwrap().len(), 1);
        assert!(state.responses_phase().is_none());
    }

    /// Ordinary `store: false` Responses API turns (OpenAI / xAI) now store
    /// encrypted reasoning under `RESPONSES_PROTOCOL`, while Codex turns must
    /// never carry a server-stored `response_id`.
    #[test]
    fn reasoning_under_plain_responses_round_trips_and_codex_rejects_stored_id() {
        let mut acc = ProviderStateAccumulator::default();
        acc.apply(ProviderStateUpdate::ResponsesReasoningItem {
            vendor: "xai".into(),
            protocol: RESPONSES_PROTOCOL.into(),
            model: "grok-4.6".into(),
            position: 0,
            item_json: r#"{"type":"reasoning","id":"rs_1","encrypted_content":"enc"}"#.into(),
        })
        .unwrap();
        let state = acc.finish().unwrap();
        let raw = state.to_storage_json().unwrap();
        let restored = ProviderState::from_storage_json(&raw).unwrap();
        assert_eq!(restored, state);
        assert_eq!(
            restored
                .responses_reasoning_for("xai", RESPONSES_PROTOCOL, "grok-4.6")
                .unwrap()
                .len(),
            1
        );
        assert!(
            restored
                .responses_reasoning_for("openai", RESPONSES_PROTOCOL, "grok-4.6")
                .is_none()
        );

        let illegal_codex = ProviderState {
            version: STORAGE_VERSION,
            producer: ProviderStateProducer {
                vendor: "openai".into(),
                protocol: CODEX_RESPONSES_PROTOCOL.into(),
                model: "gpt-5.6".into(),
            },
            payload: ProviderStatePayload::ResponsesTurn {
                reasoning: Vec::new(),
                phase: None,
                response_id: Some("resp_1".into()),
                provider_id: Some("prov-1".into()),
            },
        };
        assert!(illegal_codex.to_storage_json().is_err());
    }

    #[test]
    fn responses_stored_id_is_scoped_by_vendor_and_provider_id() {
        let mut acc = ProviderStateAccumulator::default();
        acc.apply(ProviderStateUpdate::ResponsesStoredId {
            vendor: "openai".into(),
            protocol: RESPONSES_PROTOCOL.into(),
            model: "gpt-5.6".into(),
            response_id: "resp_123".into(),
            provider_id: Some("prov-a".into()),
        })
        .unwrap();
        acc.apply(phase_update(RESPONSES_PROTOCOL, ResponseMessagePhase::FinalAnswer))
            .unwrap();
        let state = acc.finish().unwrap();
        let raw = state.to_storage_json().unwrap();
        let restored = ProviderState::from_storage_json(&raw).unwrap();
        assert_eq!(restored, state);
        assert_eq!(
            restored.responses_stored_id_for("openai", Some("prov-a")),
            Some("resp_123")
        );
        assert_eq!(restored.responses_stored_id_for("openai", Some("prov-b")), None);
        assert_eq!(restored.responses_stored_id_for("xai", Some("prov-a")), None);
        assert_eq!(restored.responses_phase(), Some(ResponseMessagePhase::FinalAnswer));
    }

    #[test]
    fn google_interaction_stored_id_is_scoped_by_provider_id() {
        let mut acc = ProviderStateAccumulator::default();
        acc.apply(ProviderStateUpdate::GoogleInteractionStoredId {
            model: "gemini-3.8-flash".into(),
            interaction_id: "ix_456".into(),
            provider_id: Some("prov-g1".into()),
        })
        .unwrap();
        let state = acc.finish().unwrap();
        let raw = state.to_storage_json().unwrap();
        let restored = ProviderState::from_storage_json(&raw).unwrap();
        assert_eq!(restored, state);
        assert_eq!(restored.google_interaction_id_for(Some("prov-g1")), Some("ix_456"));
        assert_eq!(restored.google_interaction_id_for(Some("prov-g2")), None);
    }

    /// A turn that captured neither is not a row.
    #[test]
    fn an_empty_responses_turn_is_refused() {
        let state = ProviderState {
            version: STORAGE_VERSION,
            producer: ProviderStateProducer {
                vendor: "openai".into(),
                protocol: RESPONSES_PROTOCOL.into(),
                model: "gpt-5.6".into(),
            },
            payload: ProviderStatePayload::ResponsesTurn {
                reasoning: Vec::new(),
                phase: None,
                response_id: None,
                provider_id: None,
            },
        };
        assert!(state.to_storage_json().is_err());
    }

    #[test]
    fn state_is_only_replayed_to_its_producing_model() {
        let mut acc = ProviderStateAccumulator::default();
        acc.apply(ProviderStateUpdate::GoogleThoughtSignatureDelta {
            protocol: GOOGLE_OPENAI_CHAT_PROTOCOL.into(),
            model: "gemini-3.7-flash".into(),
            location: GoogleSignatureLocation::Message,
            delta: "sig".into(),
        })
        .unwrap();
        let state = acc.finish().unwrap();
        assert!(
            state
                .google_signatures_for(GOOGLE_OPENAI_CHAT_PROTOCOL, "gemini-3.7-flash")
                .is_some()
        );
        assert!(
            state
                .google_signatures_for(GOOGLE_GENERATE_CONTENT_PROTOCOL, "gemini-3.7-flash")
                .is_none()
        );
        assert!(
            state
                .google_signatures_for(GOOGLE_OPENAI_CHAT_PROTOCOL, "gemini-3.6-flash")
                .is_none()
        );
        assert!(state.anthropic_signature_for("gemini-3.7-flash").is_none());
    }

    fn codex_item(position: usize, id: &str) -> ProviderStateUpdate {
        ProviderStateUpdate::CodexReasoningItem {
            model: "gpt-5.6".into(),
            position,
            item_json: serde_json::json!({
                "type": "reasoning",
                "id": id,
                "encrypted_content": "opaque-blob",
            })
            .to_string(),
        }
    }

    /// The blob has to come back byte-for-byte: it is encrypted, and the only
    /// thing that can be done with it is hand it back.
    #[test]
    fn codex_reasoning_survives_storage_verbatim() {
        let mut acc = ProviderStateAccumulator::default();
        acc.apply(codex_item(0, "rs_1")).unwrap();
        acc.apply(codex_item(2, "rs_2")).unwrap();
        let state = acc.finish().unwrap();

        let json = state.to_storage_json().unwrap();
        let back = ProviderState::from_storage_json(&json).unwrap();
        assert_eq!(back, state);

        let items = back.codex_reasoning_for("gpt-5.6").unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].position, 0);
        assert_eq!(items[1].position, 2);
        assert!(items[0].item_json.contains("opaque-blob"));
    }

    /// Position is kept because replay order is not free to choose: reasoning
    /// and the calls it led to have to go back in the order they came out.
    #[test]
    fn out_of_order_arrival_keeps_each_items_own_position() {
        let mut acc = ProviderStateAccumulator::default();
        acc.apply(codex_item(3, "rs_late")).unwrap();
        acc.apply(codex_item(1, "rs_early")).unwrap();
        let state = acc.finish().unwrap();

        let items = state.codex_reasoning_for("gpt-5.6").unwrap();
        assert_eq!(items.iter().map(|i| i.position).collect::<Vec<_>>(), vec![3, 1]);
    }

    /// A repeat at the same index revises rather than duplicating — replaying an
    /// item twice would put two copies of the same reasoning into the next
    /// request.
    #[test]
    fn a_repeated_position_revises_rather_than_appends() {
        let mut acc = ProviderStateAccumulator::default();
        acc.apply(codex_item(0, "first")).unwrap();
        acc.apply(codex_item(0, "revised")).unwrap();
        let state = acc.finish().unwrap();

        let items = state.codex_reasoning_for("gpt-5.6").unwrap();
        assert_eq!(items.len(), 1);
        assert!(items[0].item_json.contains("revised"));
    }

    /// Reasoning from one model cannot be continued by another — the upstream
    /// would reject it, so the chain starts over instead.
    #[test]
    fn codex_reasoning_is_not_offered_to_another_model_or_protocol() {
        let mut acc = ProviderStateAccumulator::default();
        acc.apply(codex_item(0, "rs_1")).unwrap();
        let mut state = acc.finish().unwrap();

        assert!(state.codex_reasoning_for("gpt-5.6").is_some());
        assert!(state.codex_reasoning_for("gpt-5.4").is_none());

        // The same vendor over the ordinary Responses API stores its own
        // reasoning, so this state does not belong to it either.
        state.producer.protocol = "responses".into();
        assert!(state.codex_reasoning_for("gpt-5.6").is_none());
    }

    /// Two providers' state in one reply is a bug worth failing on, not merging.
    #[test]
    fn codex_reasoning_will_not_mix_with_another_vendors_state() {
        let mut acc = ProviderStateAccumulator::default();
        acc.apply(codex_item(0, "rs_1")).unwrap();
        let err = acc
            .apply(ProviderStateUpdate::AnthropicContentBlock {
                model: "claude".into(),
                position: 0,
                block_json: r#"{"type":"thinking","thinking":"","signature":"sig"}"#.into(),
                provider_id: None,
                prefix_digest: None,
            })
            .unwrap_err();
        assert!(err.contains("mixed incompatible"));
    }

    fn anthropic_block(position: usize, block_json: &str) -> ProviderStateUpdate {
        ProviderStateUpdate::AnthropicContentBlock {
            model: "claude-opus-5".into(),
            position,
            block_json: block_json.into(),
            provider_id: None,
            prefix_digest: None,
        }
    }

    /// Blocks go back in the order they came out, whatever order the stream
    /// announced them in, and survive the database verbatim.
    #[test]
    fn anthropic_blocks_round_trip_in_position_order() {
        let mut acc = ProviderStateAccumulator::default();
        acc.apply(anthropic_block(
            2,
            r#"{"type":"web_search_tool_result","tool_use_id":"srvtoolu_1","content":[]}"#,
        ))
        .unwrap();
        acc.apply(anthropic_block(
            0,
            r#"{"type":"thinking","thinking":"hm","signature":"sig"}"#,
        ))
        .unwrap();
        acc.apply(anthropic_block(
            1,
            r#"{"type":"server_tool_use","id":"srvtoolu_1","name":"web_search","input":{"query":"x"}}"#,
        ))
        .unwrap();
        let state = acc.finish().unwrap();

        let blocks = state.anthropic_blocks_for("claude-opus-5").unwrap();
        assert_eq!(blocks.iter().map(|b| b.position).collect::<Vec<_>>(), [0, 1, 2]);
        assert!(
            state.anthropic_blocks_for("claude-sonnet-5").is_none(),
            "signed for one model"
        );
        assert!(
            state.anthropic_signature_for("claude-opus-5").is_none(),
            "not the legacy shape"
        );

        let raw = state.to_storage_json().unwrap();
        assert!(raw.contains("anthropic_content_blocks"));
        assert_eq!(ProviderState::from_storage_json(&raw).unwrap(), state);
    }

    /// The signature-only rows written before blocks were kept still read.
    #[test]
    fn legacy_anthropic_signature_rows_still_read() {
        let raw = r#"{"version":1,"producer":{"vendor":"anthropic","protocol":"messages","model":"m"},"kind":"anthropic_thinking_signature","payload":{"signature":"sig"}}"#;
        let state = ProviderState::from_storage_json(raw).unwrap();
        assert_eq!(state.anthropic_signature_for("m"), Some("sig"));
        assert!(state.anthropic_blocks_for("m").is_none());
    }

    /// Storage refuses a producer that does not match the payload, so a
    /// hand-edited row cannot make one vendor's state look like another's.
    #[test]
    fn stored_codex_reasoning_must_name_its_own_producer() {
        let mut acc = ProviderStateAccumulator::default();
        acc.apply(codex_item(0, "rs_1")).unwrap();
        let mut state = acc.finish().unwrap();

        state.producer.vendor = "anthropic".into();
        assert!(state.to_storage_json().is_err());
    }

    /// An empty item says nothing and is not worth a row.
    #[test]
    fn an_empty_codex_item_is_ignored() {
        let mut acc = ProviderStateAccumulator::default();
        acc.apply(ProviderStateUpdate::CodexReasoningItem {
            model: "gpt-5.6".into(),
            position: 0,
            item_json: String::new(),
        })
        .unwrap();
        assert!(acc.finish().is_none());
    }
}
