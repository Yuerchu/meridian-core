use crate::agent::model_config::EffectiveModelConfig;
use std::sync::Arc;

use crate::db::entity::{assistant, provider as provider_entity};
use crate::db::sea::cap::Db;
use crate::db::sea::ops::{preference, provider as provider_ops};
use crate::provider::registry::{CredentialKind, LocalInferenceBackend};
use crate::provider::{self, ChatParams, ProviderCapabilities, ServerToolKind};
use crate::secrets::{SecretName, SecretScope, SecretsManager};

pub fn provider_secret_name(provider_id: &str) -> String {
    format!("PROVIDER_{}_KEY", provider_id.replace('-', "_").to_uppercase())
}

/// An assistant override may only narrow the answering model's window.
///
/// A number on the assistant used to replace the model's window outright, so a
/// 1M Gemini default carried into a 128k on-device file and the GPU runtime
/// allocated past WebGPU's 2 GiB buffer limit. `None` means nobody configured
/// a window at all — the caller turns that into the existing settings error.
pub fn context_limit_for_turn(asked: Option<usize>, model_window: Option<usize>) -> Option<usize> {
    match (asked, model_window) {
        (Some(asked), Some(window)) => Some(asked.min(window)),
        (Some(asked), None) => Some(asked),
        (None, Some(window)) => Some(window),
        (None, None) => None,
    }
}

pub async fn get_provider_api_key(secrets: &SecretsManager, provider_id: &str) -> Option<String> {
    let key = provider_secret_name(provider_id);
    match secrets.get(&SecretScope::Global, &SecretName::new(&key).unwrap()).await {
        Ok(value) => value,
        Err(e) => {
            // Callers turn a None into "API Key not set", which sends a user who
            // definitely set one to enter it again — and re-entering rewrites the
            // store under a fresh passphrase, taking the other providers' keys
            // with it. The distinction between "absent" and "unreadable" only
            // exists here.
            tracing::error!(
                provider_id = %provider_id,
                secret_name = %key,
                error = %e,
                "stored API key could not be read; it will look as though none was set"
            );
            None
        }
    }
}

/// Secrets exposed to tool executors (web_search provider selection + service
/// API keys). A read that fails leaves its key out, as before.
pub async fn build_tool_secrets(secrets: &Arc<SecretsManager>, db: &Db) -> std::collections::HashMap<String, String> {
    let search_provider = preference::get(db, "search_provider").await.ok().flatten();
    let mut map = std::collections::HashMap::new();
    for key in ["SERVICE_TAVILY_KEY", "SERVICE_ZHIPU_SEARCH_KEY"] {
        if let Ok(name) = SecretName::new(key)
            && let Ok(Some(val)) = secrets.get(&SecretScope::Global, &name).await
        {
            map.insert(key.to_string(), val);
        }
    }
    if let Some(sp) = search_provider {
        map.insert("SEARCH_PROVIDER".to_string(), sp);
    }
    map
}

/// A provider row and a model as a destination: the credential from the
/// secret store and the Codex version override.
async fn destination(
    secrets: &Arc<SecretsManager>,
    db: &Db,
    provider: provider_entity::Model,
    model: String,
) -> Result<ResolvedProvider, String> {
    let codex_client_version = codex_client_version(db, provider.codex_request_shape.get()).await;
    let google_compat_thinking_mode = google_compat_thinking_mode(
        db,
        provider.provider_type == provider::registry::ProviderType::Google
            && provider.api_format == provider::registry::ApiFormat::ChatCompletions,
    )
    .await;
    let google_include_thoughts_when_off = google_include_thoughts_when_off(
        db,
        provider.provider_type == provider::registry::ProviderType::Google
            && provider.api_format == provider::registry::ApiFormat::GeminiGenerateContent,
    )
    .await;
    let credential = resolve_credential(secrets, &provider).await?;
    let server_store = resolve_server_store(&provider)?;
    Ok(ResolvedProvider {
        base_url: provider.base_url.trim_end_matches('/').to_string(),
        provider_id: provider.id,
        provider_name: provider.name,
        provider_type: provider.provider_type.as_str().to_string(),
        credential,
        model,
        api_format: provider.api_format.as_str().to_string(),
        transport_profile: provider.transport_profile.as_str().to_string(),
        codex_request_shape: provider.codex_request_shape.get(),
        local_backend: provider.local_backend,
        codex_client_version,
        google_compat_thinking_mode,
        google_include_thoughts_when_off,
        server_store,
    })
}

/// Read the opt-in server-side state toggle from `provider.config_json`,
/// gated strictly by each vendor's documented protocol support:
/// - OpenAI Responses (`standard`, non-Codex, non-OpenRouter): `"responses.store"`
/// - xAI Responses (`standard`, non-Codex): `"responses.store"`
/// - Google Gemini Interactions: `"interactions.store"`
/// - DeepSeek, OpenRouter, ChatGPT Codex, and all other protocols: always `false`.
fn resolve_server_store(provider: &provider_entity::Model) -> Result<bool, String> {
    use crate::provider::registry::{ApiFormat, ProviderType, TransportProfile};

    if provider.codex_request_shape.get() || provider.transport_profile != TransportProfile::Standard {
        return Ok(false);
    }
    if provider.catalog_id.as_deref() == Some("openrouter") {
        return Ok(false);
    }
    let key = match (provider.provider_type, provider.api_format) {
        (ProviderType::Openai | ProviderType::Xai, ApiFormat::Responses) => "responses.store",
        (ProviderType::Google, ApiFormat::GeminiInteractions) => "interactions.store",
        _ => return Ok(false),
    };
    let Some(raw) = provider.config_json.as_deref() else {
        return Ok(false);
    };
    let map: std::collections::BTreeMap<String, serde_json::Value> = serde_json::from_str(raw)
        .map_err(|error| format!("provider `{}` has invalid persisted config_json: {error}", provider.id))?;
    match map.get(key) {
        None | Some(serde_json::Value::Null) => Ok(false),
        Some(serde_json::Value::Bool(enabled)) => Ok(*enabled),
        Some(_) => Err(format!(
            "provider `{}` config_json.{key} must be a boolean",
            provider.id
        )),
    }
}

pub async fn resolve_provider_config(
    secrets: &Arc<SecretsManager>,
    db: &Db,
    assistant: Option<&assistant::Model>,
) -> Result<ResolvedProvider, String> {
    if let Some(provider_id) = assistant.and_then(|a| a.provider_id.as_deref()) {
        let provider = provider_ops::get(db, provider_id)
            .await
            .map_err(|e| format!("Provider not found: {e}"))?
            .ok_or_else(|| format!("Provider not found: {provider_id}"))?;
        let model = assistant
            .and_then(|a| a.model_id.clone())
            .ok_or("No model configured. Go to Settings → Assistant to set a model.")?;
        return destination(secrets, db, provider, model).await;
    }

    // Fallback: first enabled provider.
    // Still only the first enabled provider, and still all-or-nothing on it.
    // A damaged row or unreadable credential is reported as itself rather than
    // being relabelled "no provider configured" or silently moving to a
    // different endpoint.
    let providers = provider_ops::list(db)
        .await
        .map_err(|error| format!("could not read configured providers: {error}"))?;
    let p = providers
        .into_iter()
        .find(|p| p.is_enabled.get())
        .ok_or("No provider configured. Go to Settings → Provider to add one.")?;
    let model = assistant
        .and_then(|a| a.model_id.clone())
        .ok_or("No model configured. Go to Settings → Assistant to set a model.")?;
    destination(secrets, db, p, model).await
}

/// Where a request is going, once the caller's overrides have had their say.
pub struct ResolvedProvider {
    /// Which configured provider row this resolved to, and what it was called.
    ///
    /// Carried out rather than discarded, because the rows a turn writes record
    /// it: `messages.provider_id` has existed since migration 1 and was never
    /// filled in on a reply, so no report could say which upstream produced
    /// what. The fallback branch made that worse — it picks the first enabled
    /// provider and used to return only its settings, so a turn that took that
    /// path had no id to record even in principle.
    ///
    /// The name travels beside the id because `messages.provider_id` is
    /// `ON DELETE SET NULL`: deleting a provider silently un-attributes every
    /// reply it ever produced.
    pub provider_id: String,
    pub provider_name: String,
    pub provider_type: String,
    pub base_url: String,
    pub credential: provider::Credential,
    pub model: String,
    pub api_format: String,
    /// Which wire this row speaks. Travels beside `api_format` because the two
    /// together pick the adapter — the format alone cannot separate OpenAI's
    /// Responses API from ChatGPT's Codex backend, which are both `responses`.
    pub transport_profile: String,
    /// Whether this row's requests are shaped exactly the way Codex shapes its
    /// own. Picks no adapter — see `registry::ProviderWire` and migration 63.
    pub codex_request_shape: bool,
    /// The user's `codex.client_version` override.
    ///
    /// Global rather than per-row, and read here because this is the one place
    /// that already holds a connection when a provider is resolved. `None` is
    /// the ordinary case and takes `codex_identity::DEFAULT_CODEX_CLIENT_VERSION`.
    pub codex_client_version: Option<String>,
    pub local_backend: Option<LocalInferenceBackend>,
    pub google_compat_thinking_mode: provider::openai_compat::GoogleCompatThinkingMode,
    pub google_include_thoughts_when_off: bool,
    pub server_store: bool,
}

impl ResolvedProvider {
    /// Everything `create_provider` needs, borrowed from the resolution.
    ///
    /// One place rather than six literals: the five call sites that build a
    /// provider from a resolved row were the exact set that would otherwise
    /// each have to remember the new field.
    pub fn wire(&self) -> provider::registry::ProviderWire<'_> {
        provider::registry::ProviderWire {
            provider_type: &self.provider_type,
            base_url: &self.base_url,
            credential: &self.credential,
            api_format: &self.api_format,
            transport_profile: &self.transport_profile,
            codex_request_shape: self.codex_request_shape,
            codex_client_version: self.codex_client_version.as_deref(),
            local_backend: self.local_backend,
            google_compat_thinking_mode: self.google_compat_thinking_mode,
            google_include_thoughts_when_off: self.google_include_thoughts_when_off,
            provider_id: Some(&self.provider_id),
            server_store: self.server_store,
        }
    }
}

/// The Codex release the user told us to claim, if they told us anything.
///
/// Read only when a row asks for the Codex shape: an install that never turns
/// the switch on pays no query for it. A read that *fails* is treated as no
/// override rather than as an error — the default is a working value, and
/// refusing the turn over an unreadable cosmetic preference would be worse than
/// sending the version we shipped with.
async fn codex_client_version(db: &Db, wanted: bool) -> Option<String> {
    if !wanted {
        return None;
    }
    preference::get(db, provider::codex_identity::CODEX_CLIENT_VERSION_PREF)
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(error = %error, "could not read the Codex client version override");
            None
        })
}

async fn google_compat_thinking_mode(db: &Db, wanted: bool) -> provider::openai_compat::GoogleCompatThinkingMode {
    use provider::openai_compat::{GOOGLE_COMPAT_THINKING_MODE_PREF, GoogleCompatThinkingMode};
    if !wanted {
        return GoogleCompatThinkingMode::Auto;
    }
    let raw = preference::get(db, GOOGLE_COMPAT_THINKING_MODE_PREF)
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(error = %error, "could not read the Google compat thinking mode preference");
            None
        });
    match raw.as_deref() {
        Some(value) if !value.trim().is_empty() => GoogleCompatThinkingMode::parse(value).unwrap_or_else(|error| {
            tracing::warn!(error = %error, "ignoring invalid Google compat thinking mode preference");
            GoogleCompatThinkingMode::Auto
        }),
        _ => GoogleCompatThinkingMode::Auto,
    }
}

async fn google_include_thoughts_when_off(db: &Db, wanted: bool) -> bool {
    if !wanted {
        return false;
    }
    let raw = preference::get(
        db,
        provider::google_generate_content::GOOGLE_INCLUDE_THOUGHTS_WHEN_OFF_PREF,
    )
    .await
    .unwrap_or_else(|error| {
        tracing::warn!(error = %error, "could not read the Google include_thoughts_when_off preference");
        None
    });
    preference::parse_bool(
        provider::google_generate_content::GOOGLE_INCLUDE_THOUGHTS_WHEN_OFF_PREF,
        raw.as_deref(),
        false,
    )
    .unwrap_or_else(|error| {
        tracing::warn!(error = %error, "ignoring invalid Google include_thoughts_when_off preference");
        false
    })
}

/// The credential for a provider row, by whatever route its login uses.
///
/// One place rather than three, because the "API Key not set" message it can
/// produce has to keep appearing for every provider that does need one. Folding
/// the bypass into each call site is how a login that needs no key ends up
/// letting a misconfigured API-key provider through as an anonymous request.
/// Blocking: the secret store reads a file.
async fn resolve_credential(
    secrets: &SecretsManager,
    provider: &provider_entity::Model,
) -> Result<provider::Credential, String> {
    provider::registry::validate_stored_contract(
        provider.provider_type.as_str(),
        provider.api_format.as_str(),
        provider.transport_profile.as_str(),
        provider.credential_kind.as_str(),
    )?;
    match provider.credential_kind {
        CredentialKind::ApiKey => get_provider_api_key(secrets, &provider.id)
            .await
            .map(provider::Credential::ApiKey)
            .ok_or_else(|| format!("API Key not set for provider '{}'", provider.name)),
        CredentialKind::GoogleVertexServiceAccount => get_provider_api_key(secrets, &provider.id)
            .await
            .map(provider::Credential::GoogleVertexServiceAccount)
            .ok_or_else(|| format!("Vertex Service Account JSON not set for provider '{}'", provider.name)),
        CredentialKind::CodexCli => {
            let home = crate::codex_auth::storage::find_codex_home()
                .ok_or("Could not work out where the Codex CLI keeps its login (no home directory).")?;
            // Resolved, not validated: whether the login is present, usable, or
            // needs renewing is decided when a request actually needs a token.
            // Reading the file here would put a disk hit on every turn setup and
            // would report "not logged in" for a session that a refresh could
            // have saved.
            Ok(provider::Credential::ChatGpt(
                crate::codex_auth::registry().get(crate::codex_auth::StoreId::CodexCli { home }),
            ))
        }
        // Reserved: the in-app login writes to a store this app owns. Nothing
        // creates such a row yet, and the manager refuses it with a message
        // rather than pretending.
        CredentialKind::ChatgptOauth => Ok(provider::Credential::ChatGpt(crate::codex_auth::registry().get(
            crate::codex_auth::StoreId::MeridianOwned {
                provider_id: provider.id.clone(),
                slot: "default".into(),
            },
        ))),
        CredentialKind::None => Ok(provider::Credential::None),
    }
}

/// The assistant's provider and model, with a caller's choices layered on top.
///
/// Two overrides that do not compose the way they look like they might. A model
/// override replaces only the name — the endpoint and the key stay whatever the
/// assistant resolved. A provider override replaces the endpoint, the key and
/// the wire format together, because a key is meaningless against a different
/// host, and it leaves the model name alone. So "same model, different endpoint"
/// and "same endpoint, different model" are both expressible, which is what the
/// model picker in the composer actually offers.
pub async fn resolve_with_overrides(
    secrets: &Arc<SecretsManager>,
    db: &Db,
    assistant: Option<&assistant::Model>,
    model_override: Option<String>,
    provider_override: Option<&str>,
) -> Result<ResolvedProvider, String> {
    if let Some(pid) = provider_override {
        // Both overrides together name a complete destination, so the
        // assistant is not consulted at all. Resolving it first anyway is not
        // just wasted work — its gaps still fail the call. The auto reviewer
        // passes no assistant on purpose, and used to be answered "No model
        // configured" on every review while the pair the user had picked sat
        // unread in the overrides.
        if let Some(model) = model_override {
            return resolve_named(secrets, db, pid, model).await;
        }
        // The identity moves with the endpoint. A row attributed to the
        // assistant's standing choice while the request went somewhere else
        // would be worse than no attribution at all — it would look measured.
        let resolved = resolve_provider_config(secrets, db, assistant).await?;
        return resolve_named(secrets, db, pid, resolved.model).await;
    }

    let mut resolved = resolve_provider_config(secrets, db, assistant).await?;
    if let Some(m) = model_override {
        resolved.model = m;
    }
    Ok(resolved)
}

/// A provider row plus a model name — everything a request needs, with no
/// assistant in the picture. This being total is what lets the pair of
/// overrides above skip the assistant resolution entirely.
async fn resolve_named(
    secrets: &Arc<SecretsManager>,
    db: &Db,
    provider_id: &str,
    model: String,
) -> Result<ResolvedProvider, String> {
    let provider = provider_ops::get(db, provider_id)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("provider {provider_id} not found"))?;
    destination(secrets, db, provider, model).await
}

/// For the passes that only read a conversation and write prose about it —
/// summarisation, extraction, titles, automatic review.
///
/// Thinking comes off so an inherited budget cannot meet or exceed max_tokens
/// (Anthropic 400s when budget_tokens >= max_tokens), and so a throwaway pass is
/// not paid for in reasoning tokens.
///
/// **The provider-side tools come off with it, and that is not merely thrift.**
/// A summariser handed `web_search` is a background request that can go out to
/// the open internet, on a query the model composed out of whatever it was
/// summarising, billed per call and reported to nobody. For `auto_review` it is
/// worse than that: it is shown a projection built from untrusted tool output,
/// its verdict goes back into the chat, and it needs no approval to search — the
/// same exfiltration path the `FileAccess` rule for that module exists to close,
/// reopened through a different door. These passes write prose; none of them has
/// any use for a tool.
///
/// The cache key goes too. It names the transcript's prefix, and none of these
/// requests sends that prefix — pinning them to the server holding it buys
/// nothing and makes the claim in the architecture notes ("only the two real
/// loops set one") false.
pub(crate) fn without_thinking(params: ChatParams) -> ChatParams {
    ChatParams {
        thinking_enabled: false,
        thinking_budget: None,
        thinking_effort: None,
        server_tools: Vec::new(),
        cache_key: None,
        cache_ttl: None,
        cache_read_only_tail: false,
        allow_server_store: false,
        ..params
    }
}

/// Everything a request needs beyond the messages: the wire parameters plus the
/// limits the token budget is derived from. Assistant settings, the per-model
/// config row and the catalog are layered here once, so no call site invents a
/// value of its own — a summarisation request is filtered against the same
/// capabilities as the turn it summarises.
#[derive(Debug)]
pub struct TurnParams {
    pub params: ChatParams,
    pub caps: ProviderCapabilities,
    pub context_limit: usize,
    pub max_output: usize,
    /// `None` leaves the budget free to derive its own threshold.
    pub compact_threshold: Option<usize>,
    /// Effective prompt cache lifetime for this model/protocol and active TTL
    /// selection (`None` when the upstream's lifetime is unknown).
    pub cache_ttl_duration: Option<std::time::Duration>,
    /// Handed back so callers that also need pricing don't query it twice.
    /// Already resolved against the model's profile — see
    /// `agent::model_config::effective`, which is the only place the override
    /// switch is read.
    pub model_config: Option<EffectiveModelConfig>,
}

pub struct TurnParamsResolveRequest<'a> {
    pub assistant: Option<&'a assistant::Model>,
    /// The provider actually used this turn, which a per-request override may
    /// have moved away from the assistant's own.
    pub provider_id: Option<&'a str>,
    pub provider_type: &'a str,
    pub api_format: &'a str,
    /// Which wire this turn will really go out on, so the capabilities reflect
    /// what can actually be sent rather than what the family supports in general.
    pub transport_profile: &'a str,
    /// And what shape the body takes once it is there. Same reason as the line
    /// above: under the Codex shape the adapter sends no sampling parameters,
    /// so a resolution that still reported them as available would let
    /// `filter_params` pass a temperature nothing puts on the wire.
    pub codex_request_shape: bool,
    /// Why this request is being made, for the Codex turn metadata. Ignored
    /// unless `codex_request_shape` is on, and never invented: a summariser
    /// says `Compaction` rather than borrowing the turn's own word.
    pub codex_request_kind: provider::codex_metadata::CodexRequestKind,
    /// Where the conversation came from, likewise.
    pub codex_thread_source: provider::codex_metadata::CodexThreadSource,
    pub model: &'a str,
    pub thinking_level: Option<&'a str>,
    pub fast: bool,
}

/// Which provider-side tools this turn actually asks for.
///
/// What the user switched on, after proving every stored name belongs to this
/// model's closed capability list. The stored list outlives the thing it names:
/// switching a model from Responses to chat-completions can leave
/// `["web_search"]` behind. Treating that as empty looks exactly like the tool
/// was deliberately switched off, so stale names and malformed JSON fail the
/// turn and point back to the damaged setting.
fn enabled_server_tools(
    model_config: Option<&EffectiveModelConfig>,
    caps: &ProviderCapabilities,
) -> Result<Vec<ServerToolKind>, String> {
    let Some(raw) = model_config.and_then(|mc| mc.server_tools.as_deref()) else {
        return Ok(Vec::new());
    };
    let requested = serde_json::from_str::<Vec<ServerToolKind>>(raw)
        .map_err(|error| format!("stored model server_tools is invalid: {error}"))?;
    let unsupported: Vec<ServerToolKind> = requested
        .iter()
        .copied()
        .filter(|tool| !caps.server_tools.contains(tool))
        .collect();
    if !unsupported.is_empty() {
        return Err(format!(
            "stored model server_tools contains unsupported tools: {}",
            unsupported
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    Ok(requested)
}

/// The output ceiling a request asks for, decided in one place for every caller.
///
/// The assistant's own `max_tokens` when it set one; otherwise the model's
/// maximum output — `max_output_tokens` on the model page, or the catalog's
/// figure for that model, which `resolve_turn_params` has already refused to
/// go without. There is no third answer: an adapter that needs the field
/// (Anthropic) refuses a request that arrives without it rather than guessing
/// one, because a guessed ceiling cuts answers short without saying so.
pub fn resolve_max_tokens(assistant_override: Option<i32>, model_max_output: usize) -> i32 {
    match assistant_override.filter(|m| *m > 0) {
        Some(configured) => configured,
        None => model_max_output.min(i32::MAX as usize) as i32,
    }
}

/// Single source of truth for resolving effective [`ProviderCapabilities`] for
/// one `(provider, model)` pair, shared by `resolve_turn_params` and the
/// Settings UI (`get_provider_capabilities`).
///
/// Resolution order:
/// 1. L1 protocol-level safe default (`registry::get_capabilities`)
/// 2. Local model metadata (`local_model::apply_capabilities`)
/// 3. L2 `models.dev` derived capabilities (`model_profiles.derived_capabilities`)
/// 4. L3 user profile overrides (`model_profiles.capability_overrides`)
/// 5. L3b deployment overrides (`model_configs.capability_overrides`)
/// 6. Wire protocol ceiling narrowing (`narrow_to_wire_protocol` + local adapter)
pub async fn resolve_effective_capabilities(
    db: &Db,
    provider_id: Option<&str>,
    provider_type: &str,
    api_format: &str,
    transport_profile: &str,
    codex_request_shape: bool,
    model: &str,
    derived_capabilities: Option<&str>,
    profile_overrides: Option<&str>,
    deployment_overrides: Option<&str>,
) -> Result<(ProviderCapabilities, Option<provider::local_model::ModelInfo>), String> {
    let mut caps = provider::registry::get_capabilities(provider_type, api_format, transport_profile, model)?;
    let local_info = provider::local_model::apply_capabilities(db, provider_id, provider_type, &mut caps).await?;
    provider::capabilities::apply_overrides(&mut caps, derived_capabilities)?;
    provider::capabilities::apply_overrides(&mut caps, profile_overrides)?;
    provider::capabilities::apply_overrides(&mut caps, deployment_overrides)?;
    if local_info.is_some() {
        provider::local_model::narrow_to_adapter(&mut caps);
    }
    provider::capabilities::narrow_to_wire_protocol(
        provider_type,
        Some(api_format),
        Some(transport_profile),
        codex_request_shape,
        model,
        &mut caps,
    );
    Ok((caps, local_info))
}

pub async fn resolve_turn_params(db: &Db, input: TurnParamsResolveRequest<'_>) -> Result<TurnParams, String> {
    let TurnParamsResolveRequest {
        assistant,
        provider_id,
        provider_type,
        api_format,
        transport_profile,
        codex_request_shape,
        codex_request_kind,
        codex_thread_source,
        model,
        thinking_level,
        fast,
    } = input;

    // Not a silent fallback. A pool timeout here used to be indistinguishable
    // from "this model has no config row": the turn would drop through to the
    // catalog defaults and run with a different context limit, output ceiling
    // and capability set than the user configured. Failing visibly beats
    // quietly changing the parameters of the request.
    let model_config = match provider_id {
        Some(pid) => crate::agent::model_config::load_one(db, pid, model)
            .await
            .map_err(|e| format!("could not read the stored config for '{model}': {e}"))?,
        None => None,
    };

    let (caps, local_info) = resolve_effective_capabilities(
        db,
        provider_id,
        provider_type,
        api_format,
        transport_profile,
        codex_request_shape,
        model,
        model_config.as_ref().and_then(|mc| mc.derived_capabilities.as_deref()),
        model_config.as_ref().and_then(|mc| mc.capability_overrides.as_deref()),
        model_config
            .as_ref()
            .and_then(|mc| mc.deployment_capability_overrides.as_deref()),
    )
    .await?;

    let model_window = model_config
        .as_ref()
        .map(|mc| mc.context_window as usize)
        .or_else(|| caps.max_context_tokens.map(|t| t as usize));
    let asked = assistant
        .filter(|a| a.context_limit > 0)
        .map(|a| a.context_limit as usize);
    if let (Some(asked), Some(window)) = (asked, model_window)
        && asked > window
    {
        tracing::debug!(
            asked,
            window,
            "assistant context override exceeds the answering model's window; using the model's"
        );
    }
    let context_limit = context_limit_for_turn(asked, model_window).ok_or_else(|| {
        format!("No context window known for '{model}'. Go to Settings → Provider → Model to set one.")
    })?;
    let max_output = model_config
        .as_ref()
        .and_then(|mc| mc.max_output_tokens.map(|t| t as usize))
        .or_else(|| caps.max_output_tokens.map(|t| t as usize))
        .ok_or_else(|| {
            format!("No max output tokens known for '{model}'. Go to Settings → Provider → Model to set one.")
        })?;

    if let Some(ref info) = local_info {
        let context = i32::try_from(context_limit).map_err(|_| "runtime context exceeds the native API range")?;
        info.validate_context(context).map_err(|error| error.to_string())?;
        if max_output > context_limit {
            return Err("output budget exceeds the configured local context budget".into());
        }
    }
    let server_tools = enabled_server_tools(model_config.as_ref(), &caps)?;

    let (thinking_enabled, thinking_budget, thinking_effort) = provider::capabilities::resolve_thinking(
        assistant.map(|a| a.thinking_enabled.get()).unwrap_or(false),
        assistant.and_then(|a| a.thinking_budget),
        thinking_level,
    )?;

    let requested_cache_ttl = assistant
        .and_then(|a| a.cache_ttl)
        .or_else(|| model_config.as_ref().and_then(|mc| mc.cache_ttl))
        .or(caps.default_cache_ttl);

    let configured_strategy = crate::agent::deferred_tools::read_anthropic_search_strategy(db).await?;
    let base_url = match provider_id {
        Some(pid) => crate::db::sea::ops::provider::get(db, pid)
            .await
            .map_err(|e| format!("could not read provider '{pid}': {e}"))?
            .map(|p| p.base_url),
        None => None,
    };
    let anthropic_tool_search_strategy = configured_strategy.effective(base_url.as_deref().unwrap_or(""), model);

    let mut params = ChatParams {
        model: model.to_string(),
        temperature: assistant.and_then(|a| a.temperature.map(|t| t as f64)),
        top_p: assistant.and_then(|a| a.top_p.map(|t| t as f64)),
        max_tokens: Some(resolve_max_tokens(assistant.and_then(|a| a.max_tokens), max_output)),
        thinking_enabled,
        thinking_budget,
        thinking_effort,
        fast,
        cache_ttl: requested_cache_ttl,
        server_tools,
        anthropic_tool_search_strategy,
        // Assembled only for a row that asked for the Codex shape: an ordinary
        // OpenAI request must not grow a header describing this app's sandbox,
        // and an install that never turns the switch on never mints an
        // installation id. The turn's own ids are added by the caller, which is
        // the layer that has them.
        codex_turn: match codex_request_shape {
            true => provider::codex_metadata::for_install(db, codex_request_kind, codex_thread_source).await,
            false => None,
        },
        context_limit: Some(context_limit as i32),
        // thinking_style and verbosity are derived from the catalog by
        // filter_params below, not supplied by the caller.
        ..Default::default()
    };
    provider::capabilities::filter_params(&mut params, &caps)?;

    // DeepSeek mutual exclusion: DeepSeek Responses API rejects combining
    // `tool_search` with DeepSeek web_search / url_context server tools.
    // Downgrade seamlessly to the universal client dual-tool gateway.
    let is_deepseek = provider_type == "deepseek" || model.to_ascii_lowercase().starts_with("deepseek");
    if is_deepseek && !params.server_tools.is_empty() {
        params.deferred_tool_mode = provider::DeferredToolMode::None;
    }

    let cache_ttl_duration = params.cache_ttl.map(provider::PromptCacheTtl::duration).or_else(|| {
        caps.default_cache_ttl_secs
            .map(|secs| std::time::Duration::from_secs(u64::from(secs)))
    });

    Ok(TurnParams {
        params,
        caps,
        context_limit,
        max_output,
        compact_threshold: model_config.as_ref().map(|mc| mc.compact_threshold as usize),
        cache_ttl_duration,
        model_config,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::sea::ops::model_config::{FlatModelConfig, seed_flat};
    use crate::db::sea::sea_test_db;
    use crate::db::types::SqlBool;
    use crate::provider::registry::{ApiFormat, ProviderType, TransportProfile};

    fn provider_row(
        provider_type: ProviderType,
        name: &str,
        base_url: &str,
        api_format: ApiFormat,
    ) -> provider_entity::Model {
        provider_entity::Model {
            id: "p1".into(),
            name: name.into(),
            provider_type,
            base_url: base_url.into(),
            is_enabled: SqlBool::TRUE,
            sort_order: 0,
            created_at: 0,
            updated_at: 0,
            api_format,
            catalog_id: None,
            credential_kind: CredentialKind::ApiKey,
            transport_profile: TransportProfile::Standard,
            icon: None,
            codex_request_shape: SqlBool::FALSE,
            local_backend: None,
            capability_domain: crate::provider::CapabilityDomain::Chat,
            config_json: None,
        }
    }

    async fn seed(db: &Db, provider: provider_entity::Model, config: Option<FlatModelConfig<'_>>) {
        db.write(async |tx| {
            provider_ops::create(tx, provider).await?;
            if let Some(config) = config {
                seed_flat(tx, &config).await?;
            }
            Ok::<_, crate::db::sea::DbErr>(())
        })
        .await
        .unwrap();
    }

    fn decimal(raw: &str) -> crate::decimal::Decimal {
        raw.parse().unwrap()
    }

    /// One rule for the output ceiling: the assistant's override when it set
    /// one, otherwise the model's maximum — never a number from nowhere.
    #[test]
    fn the_output_ceiling_is_the_override_or_the_model_maximum() {
        assert_eq!(resolve_max_tokens(Some(2_000), 64_000), 2_000);
        assert_eq!(resolve_max_tokens(None, 64_000), 64_000);
        assert_eq!(
            resolve_max_tokens(Some(0), 64_000),
            64_000,
            "a zero override is no override"
        );
    }

    /// An assistant override may only narrow the answering model. A larger
    /// number used to replace the window outright, which is how a 1M Gemini
    /// default reached a 128k on-device file.
    #[test]
    fn an_assistant_context_override_cannot_exceed_the_model_window() {
        assert_eq!(context_limit_for_turn(Some(1_000_000), Some(128_000)), Some(128_000));
        assert_eq!(context_limit_for_turn(Some(64_000), Some(128_000)), Some(64_000));
        assert_eq!(context_limit_for_turn(None, Some(128_000)), Some(128_000));
        assert_eq!(context_limit_for_turn(Some(1_000_000), None), Some(1_000_000));
        assert_eq!(context_limit_for_turn(None, None), None);
    }

    #[test]
    fn test_provider_secret_name() {
        assert_eq!(provider_secret_name("my-provider-1"), "PROVIDER_MY_PROVIDER_1_KEY");
    }

    fn assistant_with(temperature: Option<f32>) -> assistant::Model {
        assistant::Model {
            id: "a1".into(),
            name: "A".into(),
            description: None,
            avatar: None,
            system_prompt: String::new(),
            provider_id: None,
            model_id: None,
            temperature,
            top_p: None,
            max_tokens: None,
            is_default: crate::db::types::SqlBool::FALSE,
            sort_order: 0,
            created_at: 0,
            updated_at: 0,
            context_limit: 0,
            compact_keep_recent_tokens: 20_000,
            enabled_tools: None,
            thinking_enabled: crate::db::types::SqlBool::TRUE,
            thinking_budget: Some(4096),
            auto_compact_enabled: crate::db::types::SqlBool::TRUE,
            cache_ttl: None,
            cache_expiry_policy: crate::agent::cache_warmer::CacheExpiryPolicy::Compact,
            cache_max_warm_count: crate::agent::cache_warmer::DEFAULT_CACHE_MAX_WARM_COUNT,
            cache_compact_min_tokens: crate::agent::cache_warmer::DEFAULT_CACHE_COMPACT_MIN_TOKENS,
            logical_model_id: None,
            deployment_id: None,
        }
    }

    async fn resolve_for(db: &Db, model: &str, assistant: &assistant::Model) -> TurnParams {
        seed(
            db,
            provider_row(ProviderType::Openai, "OpenAI", "https://api.openai.com", ApiFormat::Responses),
            Some(FlatModelConfig {
                model_id: model,
                context_window: 200_000,
                compact_threshold: 160_000,
                max_output_tokens: Some(64_000),
                capability_overrides: match model {
                    "o3" => Some(r#"{"supports_thinking":true,"thinking_style":"effort_only","supported_efforts":["low","medium","high"],"supports_temperature":false,"supports_top_p":false}"#),
                    "gpt-4o" => Some(r#"{"supports_thinking":false,"supports_temperature":true,"supports_top_p":true}"#),
                    _ => None,
                },
                ..Default::default()
            }),
        )
        .await;
        resolve_turn_params(
            db,
            TurnParamsResolveRequest {
                assistant: Some(assistant),
                provider_id: Some("p1"),
                provider_type: "openai",
                api_format: "responses",
                transport_profile: "standard",
                codex_request_shape: false,
                codex_request_kind: provider::codex_metadata::CodexRequestKind::Turn,
                codex_thread_source: provider::codex_metadata::CodexThreadSource::User,
                model,
                thinking_level: None,
                fast: false,
            },
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn gemini_25_turn_resolution_preserves_budget_and_the_off_capability() {
        let db = sea_test_db().await;
        seed(
            &db,
            provider_row(
                ProviderType::Google,
                "Google",
                "https://generativelanguage.googleapis.com",
                ApiFormat::GeminiGenerateContent,
            ),
            None,
        )
        .await;
        for (model, supports_off) in [
            ("gemini-2.5-pro", false),
            ("gemini-2.5-flash", true),
            ("gemini-2.5-flash-lite", true),
        ] {
            let patch = format!(
                r#"{{"supports_thinking":true,"thinking_style":"budget","supports_thinking_off":{supports_off}}}"#
            );
            db.write(async |tx| {
                seed_flat(
                    tx,
                    &FlatModelConfig {
                        id: model,
                        model_id: model,
                        context_window: 1_048_576,
                        compact_threshold: 900_000,
                        max_output_tokens: Some(65_536),
                        capability_overrides: Some(&patch),
                        ..Default::default()
                    },
                )
                .await
            })
            .await
            .unwrap();
            for budget in [None, Some(-1), Some(4097)] {
                let mut assistant = assistant_with(None);
                assistant.thinking_budget = budget;
                let turn = resolve_turn_params(
                    &db,
                    TurnParamsResolveRequest {
                        assistant: Some(&assistant),
                        provider_id: Some("p1"),
                        provider_type: "google",
                        api_format: "gemini_generate_content",
                        transport_profile: "standard",
                        codex_request_shape: false,
                        codex_request_kind: provider::codex_metadata::CodexRequestKind::Turn,
                        codex_thread_source: provider::codex_metadata::CodexThreadSource::User,
                        model,
                        thinking_level: None,
                        fast: false,
                    },
                )
                .await
                .unwrap();
                assert_eq!(turn.params.thinking_style, provider::ThinkingStyle::Budget);
                assert!(turn.params.thinking_enabled);
                assert_eq!(turn.params.thinking_budget, budget);
                assert_eq!(turn.params.thinking_effort, None);
                assert_eq!(turn.params.supports_thinking_off, supports_off);

                let summarising = without_thinking(turn.params);
                assert!(!summarising.thinking_enabled);
                assert_eq!(summarising.thinking_budget, None);
                assert_eq!(summarising.thinking_effort, None);
                assert_eq!(summarising.thinking_style, provider::ThinkingStyle::Budget);
                assert_eq!(summarising.supports_thinking_off, supports_off, "{model}");
            }
        }
    }

    #[tokio::test]
    async fn google_override_cannot_reintroduce_server_tools_on_chat_completions() {
        let db = sea_test_db().await;
        seed(
            &db,
            provider_row(
                ProviderType::Google,
                "Google Compat",
                "https://generativelanguage.googleapis.com/v1beta/openai",
                ApiFormat::ChatCompletions,
            ),
            Some(FlatModelConfig {
                model_id: "gemini-3.7-flash",
                context_window: 1_048_576,
                compact_threshold: 0,
                max_output_tokens: Some(65_536),
                capability_overrides: Some(r#"{"server_tools": ["google_search"], "thinking_style": "budget"}"#),
                ..Default::default()
            }),
        )
        .await;
        let assistant = assistant_with(None);
        let turn = resolve_turn_params(
            &db,
            TurnParamsResolveRequest {
                assistant: Some(&assistant),
                provider_id: Some("p1"),
                provider_type: "google",
                api_format: "chat_completions",
                transport_profile: "standard",
                codex_request_shape: false,
                codex_request_kind: provider::codex_metadata::CodexRequestKind::Turn,
                codex_thread_source: provider::codex_metadata::CodexThreadSource::User,
                model: "gemini-3.7-flash",
                thinking_level: None,
                fast: false,
            },
        )
        .await
        .unwrap();
        assert!(turn.caps.server_tools.is_empty());
        assert_eq!(turn.caps.thinking_style, provider::ThinkingStyle::EffortOnly);
    }

    #[tokio::test]
    async fn a_model_that_rejects_temperature_never_sees_one() {
        let db = sea_test_db().await;
        let assistant = assistant_with(Some(0.7));

        let turn = resolve_for(&db, "o3", &assistant).await;

        assert_eq!(turn.params.temperature, None);
    }

    #[tokio::test]
    async fn dropping_thinking_leaves_the_rest_of_the_turn_alone() {
        let db = sea_test_db().await;
        let assistant = assistant_with(Some(0.7));

        let turn = resolve_for(&db, "gpt-4o", &assistant).await;
        let summarising = without_thinking(turn.params.clone());

        assert_eq!(summarising.temperature, turn.params.temperature);
        assert_eq!(summarising.max_tokens, turn.params.max_tokens);
        assert_eq!(summarising.model, turn.params.model);
        assert!(!summarising.thinking_enabled);
        assert_eq!(summarising.thinking_budget, None);
        assert_eq!(summarising.thinking_effort, None);
    }

    /// What decides whether this turn offers tools at all. The headless side
    /// used to answer it from `capabilities::resolve` directly, which does not
    /// apply overrides — so a model the user had told us takes no tools was
    /// still sent them, while every other parameter of the same request came
    /// from here and did honour the override.
    #[tokio::test]
    async fn a_capability_override_reaches_the_turns_capabilities() {
        let db = sea_test_db().await;
        seed(
            &db,
            provider_row(
                ProviderType::Openai,
                "P",
                "https://example.invalid",
                ApiFormat::ChatCompletions,
            ),
            Some(FlatModelConfig {
                model_id: "gpt-4o",
                context_window: 128_000,
                compact_threshold: 0,
                max_output_tokens: Some(16_384),
                capability_overrides: Some(r#"{"supports_tools": false}"#),
                ..Default::default()
            }),
        )
        .await;
        let assistant = assistant_with(None);

        let with_provider = resolve_turn_params(
            &db,
            TurnParamsResolveRequest {
                assistant: Some(&assistant),
                provider_id: Some("p1"),
                provider_type: "openai",
                api_format: "chat_completions",
                transport_profile: "standard",
                codex_request_shape: false,
                codex_request_kind: provider::codex_metadata::CodexRequestKind::Turn,
                codex_thread_source: provider::codex_metadata::CodexThreadSource::User,
                model: "gpt-4o",
                thinking_level: None,
                fast: false,
            },
        )
        .await
        .unwrap();
        assert!(!with_provider.caps.supports_tools);

        // Without the row override, L1 protocol safe default still allows tools.
        assert!(provider::capabilities::resolve("openai", Some("chat_completions"), "gpt-4o").supports_tools);
    }

    #[tokio::test]
    async fn capability_resolution_obeys_l1_l2_l3_and_wire_narrowing_order() {
        let db = sea_test_db().await;
        let row = provider_row(
            ProviderType::Anthropic,
            "Anthropic",
            "https://api.anthropic.com",
            ApiFormat::ChatCompletions,
        );
        seed(&db, row, None).await;
        let profile = crate::db::entity::model_profile::Model {
            id: "prof-opus55".into(),
            name: "Claude Opus 5.5".into(),
            context_window: 1_000_000,
            compact_threshold: 900_000,
            max_output_tokens: Some(128_000),
            input_price: None,
            output_price: None,
            cache_read_price: None,
            cache_write_price: None,
            cache_write_1h_price: None,
            cache_ttl: None,
            pricing_tiers: None,
            // L2 derived from models.dev: AlwaysOn, supports_fast=true, no temperature
            derived_capabilities: Some(
                r#"{"supports_thinking":true,"thinking_style":"always_on","supports_thinking_off":false,"supported_efforts":["low","medium","high","xhigh","max"],"supports_temperature":false,"supports_fast":true}"#
                    .into(),
            ),
            capability_source: Some(crate::db::entity::model_profile::CapabilitySource::ModelsDev),
            // L3 manual override: user restricts default_effort to high and disables fast
            capability_overrides: Some(r#"{"default_effort":"high","supports_fast":false}"#.into()),
            created_at: 0,
            updated_at: 0,
            canonical_id: Some("anthropic/claude-opus-5-5".into()),
            capability_domain: provider::CapabilityDomain::Chat,
            family: Some("anthropic-claude".into()),
            icon: None,
            routing_policy: provider::RoutingPolicy::StickyManual,
            is_archived: crate::db::types::SqlBool::FALSE,
            pricing_source: None,
        };
        let config = crate::db::entity::model_config::Model {
            id: "cfg-opus55".into(),
            provider_id: "p1".into(),
            model_id: "claude-opus-5-5".into(),
            profile_id: "prof-opus55".into(),
            overrides_pricing: crate::db::types::SqlBool::FALSE,
            input_price: None,
            output_price: None,
            cache_read_price: None,
            cache_write_price: None,
            cache_write_1h_price: None,
            pricing_tiers: None,
            server_tools: None,
            server_tool_price: None,
            created_at: 0,
            updated_at: 0,
            protocol_override: None,
            is_enabled: crate::db::types::SqlBool::TRUE,
            priority: 0,
            capability_overrides: None,
        };
        db.write(async |tx| {
            crate::db::sea::ops::model_profile::insert(tx, profile).await?;
            crate::db::sea::ops::model_config::upsert(tx, config).await
        })
        .await
        .unwrap();

        let assistant = assistant_with(Some(0.7));
        let turn = resolve_turn_params(
            &db,
            TurnParamsResolveRequest {
                assistant: Some(&assistant),
                provider_id: Some("p1"),
                provider_type: "anthropic",
                api_format: "chat_completions",
                transport_profile: "standard",
                codex_request_shape: false,
                codex_request_kind: provider::codex_metadata::CodexRequestKind::Turn,
                codex_thread_source: provider::codex_metadata::CodexThreadSource::User,
                model: "claude-opus-5-5",
                thinking_level: Some("off"),
                fast: true,
            },
        )
        .await
        .unwrap();
        // L2 sets AlwaysOn & supports_thinking_off=false => requesting "off" keeps thinking on without sending disabled.
        assert_eq!(turn.params.thinking_style, provider::ThinkingStyle::AlwaysOn);
        assert!(turn.params.thinking_enabled);
        assert!(!turn.params.supports_thinking_off);
        assert_eq!(turn.params.temperature, None);
        // L3 manual override wins over L2: default_effort=high and supports_fast=false.
        assert_eq!(turn.params.thinking_effort.as_deref(), Some("high"));
        assert!(!turn.params.fast);
    }

    /// The stored list outlives what it names. Moving a model from the Responses
    /// API to chat-completions leaves `["web_search"]` behind in the row; that
    /// stale first-party value must be reported rather than impersonating an
    /// intentionally empty list.
    #[test]
    fn a_server_tool_the_model_no_longer_supports_is_rejected() {
        let caps_responses = provider::capabilities::resolve("xai", Some("responses"), "grok-4.6");
        let caps_chat = provider::capabilities::resolve("xai", Some("chat_completions"), "grok-4.6");

        let mut config = configured_with(Some(r#"["web_search","x_search"]"#));
        assert_eq!(
            enabled_server_tools(Some(&config), &caps_responses).unwrap(),
            vec![ServerToolKind::WebSearch, ServerToolKind::XSearch],
        );
        let error = enabled_server_tools(Some(&config), &caps_chat).unwrap_err();
        assert!(error.contains("web_search") && error.contains("x_search"), "{error}");

        // And one the user switched on that this model never had.
        config.server_tools = Some(r#"["web_search","image_generation"]"#.into());
        let error = enabled_server_tools(Some(&config), &caps_responses).unwrap_err();
        assert!(error.contains("image_generation"), "{error}");
    }

    /// End to end, the way the desktop actually reaches it: a stored row, a
    /// Responses-format provider, and a turn that comes out asking the upstream
    /// to search.
    ///
    /// Worth its own test because the chain has two places it silently produces
    /// nothing — the row is only read when a `provider_id` is passed, and the
    /// list is then intersected with capabilities that depend on `api_format`.
    /// Either one failing looks identical from the outside: the model quietly
    /// goes on using the built-in `web_search`.
    #[tokio::test]
    async fn a_configured_server_tool_reaches_the_turn() {
        let db = sea_test_db().await;
        seed(
            &db,
            provider_row(ProviderType::Xai, "xAI", "https://api.x.ai/v1", ApiFormat::Responses),
            Some(FlatModelConfig {
                model_id: "grok-4.6",
                context_window: 500_000,
                compact_threshold: 400_000,
                max_output_tokens: Some(64_000),
                input_price: Some(decimal("2")),
                output_price: Some(decimal("6")),
                cache_read_price: Some(decimal("0.5")),
                server_tools: Some(r#"["web_search"]"#),
                ..Default::default()
            }),
        )
        .await;
        let assistant = assistant_with(None);

        let turn = resolve_turn_params(
            &db,
            TurnParamsResolveRequest {
                assistant: Some(&assistant),
                provider_id: Some("p1"),
                provider_type: "xai",
                api_format: "responses",
                transport_profile: "standard",
                codex_request_shape: false,
                codex_request_kind: provider::codex_metadata::CodexRequestKind::Turn,
                codex_thread_source: provider::codex_metadata::CodexThreadSource::User,
                model: "grok-4.6",
                thinking_level: None,
                fast: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(turn.params.server_tools, vec![ServerToolKind::WebSearch]);

        // The same row, reached over the dialect that has no such thing.
        let error = resolve_turn_params(
            &db,
            TurnParamsResolveRequest {
                assistant: Some(&assistant),
                provider_id: Some("p1"),
                provider_type: "xai",
                api_format: "chat_completions",
                transport_profile: "standard",
                codex_request_shape: false,
                codex_request_kind: provider::codex_metadata::CodexRequestKind::Turn,
                codex_thread_source: provider::codex_metadata::CodexThreadSource::User,
                model: "grok-4.6",
                thinking_level: None,
                fast: false,
            },
        )
        .await
        .unwrap_err();
        assert!(error.contains("web_search"), "{error}");
    }

    /// A Gemini-sized assistant override must not outrank the answering
    /// model's stored window. That is the LiteRT-LM garbled-output path:
    /// `engine_settings_set_max_num_tokens(1_000_000)` on a 128k GPU file.
    #[tokio::test]
    async fn a_turn_caps_the_assistant_window_to_the_model() {
        let db = sea_test_db().await;
        seed(
            &db,
            provider_row(
                ProviderType::Openai,
                "P",
                "https://example.invalid",
                ApiFormat::ChatCompletions,
            ),
            Some(FlatModelConfig {
                model_id: "gemma-4-E2B-it-gpu.litertlm",
                context_window: 128_000,
                compact_threshold: 90_000,
                max_output_tokens: Some(32_768),
                ..Default::default()
            }),
        )
        .await;
        let mut assistant = assistant_with(None);
        assistant.context_limit = 1_000_000;

        let turn = resolve_turn_params(
            &db,
            TurnParamsResolveRequest {
                assistant: Some(&assistant),
                provider_id: Some("p1"),
                provider_type: "openai",
                api_format: "chat_completions",
                transport_profile: "standard",
                codex_request_shape: false,
                codex_request_kind: provider::codex_metadata::CodexRequestKind::Turn,
                codex_thread_source: provider::codex_metadata::CodexThreadSource::User,
                model: "gemma-4-E2B-it-gpu.litertlm",
                thinking_level: None,
                fast: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(turn.context_limit, 128_000);
        assert_eq!(turn.params.context_limit, Some(128_000));
    }

    /// Only absence and an explicit empty array mean "ask for none". Broken
    /// JSON and wrong element types are damaged persisted contracts.
    #[test]
    fn only_an_absent_or_explicitly_empty_server_tool_list_asks_for_none() {
        let caps = provider::capabilities::resolve("xai", Some("responses"), "grok-4.6");
        assert!(enabled_server_tools(None, &caps).unwrap().is_empty());
        assert!(
            enabled_server_tools(Some(&configured_with(None)), &caps)
                .unwrap()
                .is_empty()
        );
        assert!(
            enabled_server_tools(Some(&configured_with(Some("[]"))), &caps)
                .unwrap()
                .is_empty()
        );

        for raw in ["not json", "{}", r#"[1,2]"#, r#"["web_search",1]"#] {
            let config = configured_with(Some(raw));
            let error =
                enabled_server_tools(Some(&config), &caps).expect_err("malformed stored server_tools must fail");
            assert!(error.contains("server_tools"), "{raw:?}: {error}");
        }
    }

    async fn seed_provider(db: &Db) {
        seed(
            db,
            provider_row(
                ProviderType::Deepseek,
                "Deepseek",
                "https://api.deepseek.com/v1/",
                ApiFormat::ChatCompletions,
            ),
            None,
        )
        .await;
    }

    fn mock_secrets(dir: &std::path::Path) -> Arc<SecretsManager> {
        Arc::new(SecretsManager::new_with_keyring_store(
            dir.to_path_buf(),
            Arc::new(crate::keyring::test_support::MockKeyringStore::new()),
        ))
    }

    #[tokio::test]
    async fn an_unknown_stored_credential_kind_is_reported_through_fallback_resolution() {
        let db = sea_test_db().await;
        seed_provider(&db).await;
        // The column carries no CHECK; the row is what an older or newer build
        // could have left behind.
        crate::db::sea::execute_for_tests(&db, "UPDATE providers SET credential_kind = 'future_login'")
            .await
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let secrets = mock_secrets(dir.path());
        let mut assistant = assistant_with(None);
        assistant.model_id = Some("deepseek-chat".into());

        let error = resolve_provider_config(&secrets, &db, Some(&assistant))
            .await
            .err()
            .expect("an unknown credential kind must not become an API-key provider");

        assert!(error.contains("future_login"), "{error}");
        assert!(error.contains("credential"), "{error}");
        assert!(!error.contains("No provider configured"), "{error}");
    }

    /// How the auto reviewer resolves its model: a bare `provider:model` pair
    /// and no assistant at all. The base resolution used to run first anyway
    /// and fail on the assistant it did not have — so every review, however
    /// the feature was configured, came back "No model configured" while the
    /// pair the user had saved sat unread in the overrides.
    #[tokio::test]
    async fn a_full_override_pair_needs_no_assistant() {
        let db = sea_test_db().await;
        seed_provider(&db).await;
        let dir = tempfile::tempdir().unwrap();
        let secrets = mock_secrets(dir.path());
        secrets
            .set(
                &SecretScope::Global,
                &SecretName::new("PROVIDER_P1_KEY").unwrap(),
                "sk-test",
            )
            .await
            .unwrap();

        let resolved = resolve_with_overrides(&secrets, &db, None, Some("deepseek-v4-flash".into()), Some("p1"))
            .await
            .expect("a complete pair of overrides is a complete destination");

        assert_eq!(resolved.provider_id, "p1");
        assert_eq!(resolved.provider_name, "Deepseek");
        assert_eq!(resolved.model, "deepseek-v4-flash");
        assert_eq!(
            resolved.base_url, "https://api.deepseek.com/v1",
            "trailing slash trimmed"
        );
        assert_eq!(resolved.credential.api_key(), "sk-test");
        assert_eq!(resolved.api_format, "chat_completions");
    }

    /// And when the pair cannot resolve, the error is about the pair — the
    /// named provider's missing key — never about the assistant nobody passed.
    #[tokio::test]
    async fn a_full_override_pair_fails_about_itself() {
        let db = sea_test_db().await;
        seed_provider(&db).await;
        let dir = tempfile::tempdir().unwrap();
        let secrets = mock_secrets(dir.path());

        let Err(err) = resolve_with_overrides(&secrets, &db, None, Some("deepseek-v4-flash".into()), Some("p1")).await
        else {
            panic!("no key was stored, so this cannot resolve");
        };

        assert!(err.contains("API Key not set"), "{err}");
        assert!(!err.contains("No model configured"), "{err}");
    }

    /// The auxiliary model (`agent::auxiliary`) resolves to the pair that was
    /// chosen, with that model's own window and output ceiling — those are
    /// what size the summariser.
    #[tokio::test]
    async fn the_auxiliary_model_resolves_to_the_chosen_pair() {
        let db = sea_test_db().await;
        seed(
            &db,
            provider_row(
                ProviderType::Deepseek,
                "Deepseek",
                "https://api.deepseek.com/v1/",
                ApiFormat::ChatCompletions,
            ),
            Some(FlatModelConfig {
                model_id: "deepseek-v4-flash",
                context_window: 64_000,
                compact_threshold: 0,
                max_output_tokens: Some(8_000),
                ..Default::default()
            }),
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let secrets = mock_secrets(dir.path());
        secrets
            .set(
                &SecretScope::Global,
                &SecretName::new("PROVIDER_P1_KEY").unwrap(),
                "sk-test",
            )
            .await
            .unwrap();
        let kind = provider::codex_metadata::CodexRequestKind::Compaction;

        assert!(
            crate::agent::auxiliary::configured(&secrets, &db, kind)
                .await
                .unwrap()
                .is_none(),
            "nothing chosen, nothing resolved"
        );

        db.write(async |tx| {
            crate::db::sea::ops::preference::set(
                tx,
                crate::agent::auxiliary::AUXILIARY_MODEL_PREFERENCE,
                "p1:deepseek-v4-flash",
                crate::db::types::EpochMs::from(1),
            )
            .await
        })
        .await
        .unwrap();
        let auxiliary = crate::agent::auxiliary::configured(&secrets, &db, kind)
            .await
            .unwrap()
            .expect("a chosen pair");
        assert_eq!(auxiliary.resolved.provider_id, "p1");
        assert_eq!(auxiliary.resolved.model, "deepseek-v4-flash");
        assert_eq!(auxiliary.turn.context_limit, 64_000);
        assert_eq!(auxiliary.turn.max_output, 8_000);
    }

    /// Chosen and unusable is an error naming the choice — never `None`, which
    /// the callers would read as "use the conversation's model".
    #[tokio::test]
    async fn an_unusable_auxiliary_model_is_an_error_not_a_fallback() {
        let db = sea_test_db().await;
        let dir = tempfile::tempdir().unwrap();
        let secrets = mock_secrets(dir.path());
        db.write(async |tx| {
            crate::db::sea::ops::preference::set(
                tx,
                crate::agent::auxiliary::AUXILIARY_MODEL_PREFERENCE,
                "gone:some-model",
                crate::db::types::EpochMs::from(1),
            )
            .await
        })
        .await
        .unwrap();

        let Err(error) =
            crate::agent::auxiliary::configured(&secrets, &db, provider::codex_metadata::CodexRequestKind::Background)
                .await
        else {
            panic!("a provider that does not exist cannot resolve");
        };
        assert!(error.contains("gone:some-model"), "{error}");
    }

    fn configured_with(server_tools: Option<&str>) -> EffectiveModelConfig {
        EffectiveModelConfig {
            config_id: "mc".into(),
            provider_id: "p".into(),
            model_id: "grok-4.6".into(),
            profile_id: "prof".into(),
            name: "Grok 4.6".into(),
            context_window: 500_000,
            compact_threshold: 400_000,
            max_output_tokens: None,
            derived_capabilities: None,
            capability_overrides: None,
            deployment_capability_overrides: None,
            input_price: Some(decimal("2")),
            output_price: Some(decimal("6")),
            cache_read_price: None,
            cache_write_price: None,
            cache_write_1h_price: None,
            cache_ttl: None,
            pricing_tiers: None,
            server_tools: server_tools.map(str::to_string),
            server_tool_price: None,
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn a_saved_gpu_selection_reaches_the_actual_provider_factory() {
        let db = sea_test_db().await;
        let mut row = provider_row(
            ProviderType::LitertLm,
            "Local",
            "C:/Models/custom.litertlm",
            ApiFormat::LitertLm,
        );
        row.credential_kind = CredentialKind::None;
        row.transport_profile = TransportProfile::LocalNative;
        row.local_backend = Some(LocalInferenceBackend::Gpu);
        seed(&db, row, None).await;
        let dir = tempfile::tempdir().unwrap();
        let resolved = resolve_with_overrides(
            &mock_secrets(dir.path()),
            &db,
            None,
            Some("file-alias".into()),
            Some("p1"),
        )
        .await
        .unwrap();
        assert_eq!(resolved.wire().local_backend, Some(LocalInferenceBackend::Gpu));
        let adapter = provider::registry::create_provider(resolved.wire()).unwrap();
        assert_eq!(adapter.local_backend_for_test(), Some(LocalInferenceBackend::Gpu));
    }

    #[tokio::test]
    async fn an_unknown_model_asks_the_user_to_configure_it() {
        let db = sea_test_db().await;
        let assistant = assistant_with(None);

        let err = resolve_turn_params(
            &db,
            TurnParamsResolveRequest {
                assistant: Some(&assistant),
                provider_id: None,
                provider_type: "openai",
                api_format: "chat_completions",
                transport_profile: "standard",
                codex_request_shape: false,
                codex_request_kind: provider::codex_metadata::CodexRequestKind::Turn,
                codex_thread_source: provider::codex_metadata::CodexThreadSource::User,
                model: "some-model-nobody-catalogued",
                thinking_level: None,
                fast: false,
            },
        )
        .await
        .unwrap_err();

        assert!(err.contains("Settings"), "{err}");
    }

    #[tokio::test]
    async fn cache_ttl_follows_model_profile_and_allows_assistant_override() {
        let db = sea_test_db().await;
        let row = provider_row(
            ProviderType::Anthropic,
            "Anthropic",
            "https://api.anthropic.com",
            ApiFormat::ChatCompletions,
        );
        seed(&db, row, None).await;
        let profile = crate::db::entity::model_profile::Model {
            id: "prof-claude".into(),
            name: "Claude Sonnet 4.6".into(),
            context_window: 200_000,
            compact_threshold: 160_000,
            max_output_tokens: Some(64_000),
            input_price: None,
            output_price: None,
            cache_read_price: None,
            cache_write_price: None,
            cache_write_1h_price: None,
            cache_ttl: Some(provider::PromptCacheTtl::OneHour),
            pricing_tiers: None,
            capability_overrides: None,
            created_at: 0,
            updated_at: 0,
            canonical_id: None,
            capability_domain: provider::CapabilityDomain::Chat,
            family: None,
            icon: None,
            routing_policy: provider::RoutingPolicy::StickyManual,
            is_archived: crate::db::types::SqlBool::FALSE,
            pricing_source: None,
            derived_capabilities: None,
            capability_source: None,
        };
        let config = crate::db::entity::model_config::Model {
            id: "cfg-claude".into(),
            provider_id: "p1".into(),
            model_id: "claude-sonnet-4-6".into(),
            profile_id: "prof-claude".into(),
            overrides_pricing: crate::db::types::SqlBool::FALSE,
            input_price: None,
            output_price: None,
            cache_read_price: None,
            cache_write_price: None,
            cache_write_1h_price: None,
            pricing_tiers: None,
            server_tools: None,
            server_tool_price: None,
            created_at: 0,
            updated_at: 0,
            protocol_override: None,
            is_enabled: crate::db::types::SqlBool::TRUE,
            priority: 0,
            capability_overrides: None,
        };
        db.write(async |tx| {
            crate::db::sea::ops::model_profile::insert(tx, profile).await?;
            crate::db::sea::ops::model_config::upsert(tx, config).await
        })
        .await
        .unwrap();

        let inherit_assistant = assistant_with(None);
        let inherited = resolve_turn_params(
            &db,
            TurnParamsResolveRequest {
                assistant: Some(&inherit_assistant),
                provider_id: Some("p1"),
                provider_type: "anthropic",
                api_format: "chat_completions",
                transport_profile: "standard",
                codex_request_shape: false,
                codex_request_kind: provider::codex_metadata::CodexRequestKind::Turn,
                codex_thread_source: provider::codex_metadata::CodexThreadSource::User,
                model: "claude-sonnet-4-6",
                thinking_level: None,
                fast: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(inherited.params.cache_ttl, Some(provider::PromptCacheTtl::OneHour));
        assert_eq!(inherited.cache_ttl_duration, Some(std::time::Duration::from_secs(3600)));

        let mut override_assistant = assistant_with(None);
        override_assistant.cache_ttl = Some(provider::PromptCacheTtl::FiveMinutes);
        let overridden = resolve_turn_params(
            &db,
            TurnParamsResolveRequest {
                assistant: Some(&override_assistant),
                provider_id: Some("p1"),
                provider_type: "anthropic",
                api_format: "chat_completions",
                transport_profile: "standard",
                codex_request_shape: false,
                codex_request_kind: provider::codex_metadata::CodexRequestKind::Turn,
                codex_thread_source: provider::codex_metadata::CodexThreadSource::User,
                model: "claude-sonnet-4-6",
                thinking_level: None,
                fast: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(overridden.params.cache_ttl, Some(provider::PromptCacheTtl::FiveMinutes));
        assert_eq!(overridden.cache_ttl_duration, Some(std::time::Duration::from_secs(300)));

        let utility = without_thinking(inherited.params);
        assert_eq!(utility.cache_ttl, None);
        assert!(!utility.cache_read_only_tail);
    }

    #[tokio::test]
    async fn deepseek_web_search_disables_native_deferred_tool_search_to_avoid_400() {
        let db = sea_test_db().await;
        seed(
            &db,
            provider_row(
                ProviderType::Deepseek,
                "DeepSeek",
                "https://api.deepseek.com",
                ApiFormat::Responses,
            ),
            Some(FlatModelConfig {
                model_id: "deepseek-v4-flash",
                context_window: 128_000,
                compact_threshold: 0,
                max_output_tokens: Some(16_000),
                capability_overrides: Some(r#"{"deferred_tool_mode":"responses_client_search"}"#),
                server_tools: Some(r#"["web_search"]"#),
                ..Default::default()
            }),
        )
        .await;
        db.write(async |tx| {
            seed_flat(
                tx,
                &FlatModelConfig {
                    id: "mc-no-search",
                    model_id: "deepseek-v4-flash-plain",
                    context_window: 128_000,
                    compact_threshold: 0,
                    max_output_tokens: Some(16_000),
                    capability_overrides: Some(r#"{"deferred_tool_mode":"responses_client_search"}"#),
                    server_tools: None,
                    ..Default::default()
                },
            )
            .await
        })
        .await
        .unwrap();
        let assistant = assistant_with(None);

        // Without server_tools: native ResponsesClientSearch is active.
        let native = resolve_turn_params(
            &db,
            TurnParamsResolveRequest {
                assistant: Some(&assistant),
                provider_id: Some("p1"),
                provider_type: "deepseek",
                api_format: "responses",
                transport_profile: "standard",
                codex_request_shape: false,
                codex_request_kind: provider::codex_metadata::CodexRequestKind::Turn,
                codex_thread_source: provider::codex_metadata::CodexThreadSource::User,
                model: "deepseek-v4-flash-plain",
                thinking_level: None,
                fast: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            native.params.deferred_tool_mode,
            provider::DeferredToolMode::ResponsesClientSearch
        );

        // With web_search server tool enabled on DeepSeek: must downgrade to None (client gateway).
        let excluded = resolve_turn_params(
            &db,
            TurnParamsResolveRequest {
                assistant: Some(&assistant),
                provider_id: Some("p1"),
                provider_type: "deepseek",
                api_format: "responses",
                transport_profile: "standard",
                codex_request_shape: false,
                codex_request_kind: provider::codex_metadata::CodexRequestKind::Turn,
                codex_thread_source: provider::codex_metadata::CodexThreadSource::User,
                model: "deepseek-v4-flash",
                thinking_level: None,
                fast: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(excluded.params.server_tools, vec![ServerToolKind::WebSearch]);
        assert_eq!(excluded.params.deferred_tool_mode, provider::DeferredToolMode::None);
    }

    #[test]
    fn server_store_defaults_off_and_obeys_vendor_rules() {
        use crate::db::types::SqlBool;
        use crate::provider::CapabilityDomain;
        use crate::provider::registry::{ApiFormat, CredentialKind, ProviderType, TransportProfile};

        let make =
            |provider_type, api_format, transport_profile, catalog_id: Option<&str>, codex: bool, cfg: Option<&str>| {
                provider_entity::Model {
                    id: "p1".into(),
                    name: "Test".into(),
                    provider_type,
                    base_url: "https://example.test".into(),
                    is_enabled: SqlBool::TRUE,
                    sort_order: 0,
                    created_at: 0,
                    updated_at: 0,
                    api_format,
                    catalog_id: catalog_id.map(str::to_string),
                    credential_kind: CredentialKind::ApiKey,
                    transport_profile,
                    icon: None,
                    codex_request_shape: SqlBool::from(codex),
                    local_backend: None,
                    capability_domain: CapabilityDomain::Chat,
                    config_json: cfg.map(str::to_string),
                }
            };

        // Default off when config_json is absent.
        assert!(
            !resolve_server_store(&make(
                ProviderType::Openai,
                ApiFormat::Responses,
                TransportProfile::Standard,
                Some("openai"),
                false,
                None,
            ))
            .unwrap()
        );

        // OpenAI and xAI Responses allow opt-in `responses.store: true`.
        assert!(
            resolve_server_store(&make(
                ProviderType::Openai,
                ApiFormat::Responses,
                TransportProfile::Standard,
                Some("openai"),
                false,
                Some(r#"{"responses.store":true}"#),
            ))
            .unwrap()
        );
        assert!(
            resolve_server_store(&make(
                ProviderType::Xai,
                ApiFormat::Responses,
                TransportProfile::Standard,
                Some("xai"),
                false,
                Some(r#"{"responses.store":true}"#),
            ))
            .unwrap()
        );

        // Google Interactions allows opt-in `interactions.store: true`.
        assert!(
            resolve_server_store(&make(
                ProviderType::Google,
                ApiFormat::GeminiInteractions,
                TransportProfile::Standard,
                Some("google"),
                false,
                Some(r#"{"interactions.store":true}"#),
            ))
            .unwrap()
        );

        // DeepSeek, OpenRouter, Codex Request Shape, and ChatGPT Codex are strictly stateless.
        assert!(
            !resolve_server_store(&make(
                ProviderType::Deepseek,
                ApiFormat::Responses,
                TransportProfile::Standard,
                Some("deepseek"),
                false,
                Some(r#"{"responses.store":true}"#),
            ))
            .unwrap()
        );
        assert!(
            !resolve_server_store(&make(
                ProviderType::Openai,
                ApiFormat::Responses,
                TransportProfile::Standard,
                Some("openrouter"),
                false,
                Some(r#"{"responses.store":true}"#),
            ))
            .unwrap()
        );
        assert!(
            !resolve_server_store(&make(
                ProviderType::Openai,
                ApiFormat::Responses,
                TransportProfile::Standard,
                Some("openai"),
                true,
                Some(r#"{"responses.store":true}"#),
            ))
            .unwrap()
        );
        assert!(
            !resolve_server_store(&make(
                ProviderType::Openai,
                ApiFormat::Responses,
                TransportProfile::ChatgptCodex,
                Some("openai"),
                false,
                Some(r#"{"responses.store":true}"#),
            ))
            .unwrap()
        );

        // Non-boolean value fails fast instead of silently defaulting.
        assert!(
            resolve_server_store(&make(
                ProviderType::Openai,
                ApiFormat::Responses,
                TransportProfile::Standard,
                Some("openai"),
                false,
                Some(r#"{"responses.store":"yes"}"#),
            ))
            .is_err()
        );
    }

    #[tokio::test]
    async fn a_deepseek_endpoint_gets_client_references_whatever_the_model_is_called() {
        for (base_url, expected) in [
            (
                "https://api.deepseek.com/anthropic",
                provider::AnthropicToolSearchStrategy::ClientToolReference,
            ),
            (
                "https://api.anthropic.com",
                provider::AnthropicToolSearchStrategy::ServerBm25,
            ),
        ] {
            let db = sea_test_db().await;
            seed(
                &db,
                provider_row(ProviderType::Anthropic, "Relay", base_url, ApiFormat::ChatCompletions),
                Some(FlatModelConfig {
                    model_id: "house-alias",
                    context_window: 200_000,
                    compact_threshold: 160_000,
                    max_output_tokens: Some(64_000),
                    ..Default::default()
                }),
            )
            .await;
            let resolved = resolve_turn_params(
                &db,
                TurnParamsResolveRequest {
                    assistant: None,
                    provider_id: Some("p1"),
                    provider_type: "anthropic",
                    api_format: "chat_completions",
                    transport_profile: "standard",
                    codex_request_shape: false,
                    codex_request_kind: provider::codex_metadata::CodexRequestKind::Turn,
                    codex_thread_source: provider::codex_metadata::CodexThreadSource::User,
                    model: "house-alias",
                    thinking_level: None,
                    fast: false,
                },
            )
            .await
            .unwrap();
            // The adapter and the tool ledger both read this one value.
            assert_eq!(resolved.params.anthropic_tool_search_strategy, expected, "{base_url}");
        }
    }
}
