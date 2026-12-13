//! Prices, token limits, and derived capabilities from
//! [models.dev](https://models.dev), applied to model profiles.
//!
//! Automatic background sync is **opt-in** (`models_dev.price_sync`, default
//! `false`, following #170's consent-first rule): when disabled, this module
//! makes zero outbound requests and performs zero silent writes. Users may
//! still explicitly fetch metadata on demand for a single model or run a batch
//! diff preview.
//!
//! Capabilities follow the 3-layer priority model (#207):
//! - **L1** Protocol-level safe defaults (zero hardcoded model IDs; offline-safe
//!   and never emits HTTP-400-inducing parameters for unknown models).
//! - **L2** `models.dev` derived capabilities stored in
//!   `model_profiles.derived_capabilities` (visible, refreshable, offline once
//!   saved).
//! - **L3** User manual overrides in `model_profiles.capability_overrides`
//!   (highest priority; never overwritten by automatic or batch sync).
//!
//! Two pricing invariants remain unchanged:
//! - Automatic sync never silently rewrites a profile somebody has priced
//!   unless its four base columns already equal what models.dev says today.
//! - Automatic sync does not price a relay (`model_configs.overrides_pricing`
//!   or unidentifiable vendor); single-model lookup still offers cross-provider
//!   candidates for explicit preview and form prefill.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::str::FromStr;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use tracing::{debug, info, warn};

use crate::agent::pricing::PriceTier;
use crate::client::{HttpTransport, Request, ReqwestTransport};
use crate::db::entity::{model_profile, provider};
use crate::db::sea::cap::Db;
use crate::db::sea::ops;
use crate::db::types::EpochMs;
use crate::decimal::Decimal;
use crate::files::ReadableMime;
use crate::provider::capabilities::{
    CapabilityEffort, OverrideField, ProviderCapabilityOverrides, is_safe_fast_mode_header,
};
use crate::provider::catalog;
use crate::provider::{InterleavedReasoningField, ThinkingStyle};
use crate::util::now_ms;

pub const API_URL: &str = "https://models.dev/api.json";
/// Whether automatic 24h price sync is enabled. Defaults to `false` (opt-in,
/// consent-first).
pub const SYNC_ENABLED_KEY: &str = "models_dev.price_sync";
pub const SYNC_ENABLED_DEFAULT: bool = false;
/// When the last successful sync pass finished, as epoch milliseconds.
pub const SYNC_AT_KEY: &str = "models_dev.price_sync_at";

/// Structured network egress declaration for #170 stage 2's outbound inventory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NetworkEgressEntry {
    pub id: &'static str,
    pub url: &'static str,
    pub purpose: &'static str,
    pub trigger: &'static str,
    pub sends_user_data: bool,
}

pub const EGRESS_ENTRY: NetworkEgressEntry = NetworkEgressEntry {
    id: "models_dev",
    url: API_URL,
    purpose: "Fetch public model pricing, token-limit, and capability metadata",
    trigger: "Opt-in 24h background sync (default off) or explicit user fetch",
    sends_user_data: false,
};

const SYNC_PERIOD: Duration = Duration::from_secs(24 * 60 * 60);
/// Long enough for startup to finish touching the database first.
const FIRST_SYNC_DELAY: Duration = Duration::from_secs(30);
const FETCH_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_SEARCH_CANDIDATES: usize = 20;

/// Primary vendor IDs ranked ahead of resellers/aggregators when surfacing
/// cross-provider candidates for single-model prefill.
const PREFERRED_PROVIDER_ORDER: &[&str] = &[
    "anthropic",
    "openai",
    "google",
    "deepseek",
    "xai",
    "moonshotai",
    "moonshotai-cn",
    "openrouter",
    "siliconflow",
];

/// What models.dev says about one model, in the units the database stores.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ModelFacts {
    pub provider_id: String,
    pub model_id: String,
    pub canonical_model_id: Option<String>,
    pub name: Option<String>,
    pub context_window: Option<i32>,
    pub max_output_tokens: Option<i32>,
    pub input_price: Option<Decimal>,
    pub output_price: Option<Decimal>,
    pub cache_read_price: Option<Decimal>,
    pub cache_write_price: Option<Decimal>,
    pub pricing_tiers: Vec<PriceTier>,
    pub derived_capabilities: Option<ProviderCapabilityOverrides>,
}

impl ModelFacts {
    /// Whether any of the four base token prices was published.
    pub fn has_prices(&self) -> bool {
        self.input_price.is_some()
            || self.output_price.is_some()
            || self.cache_read_price.is_some()
            || self.cache_write_price.is_some()
    }

    /// Whether context or output token limits were published.
    pub fn has_limits(&self) -> bool {
        self.context_window.is_some() || self.max_output_tokens.is_some()
    }

    /// Whether any model capability was derived from `models.dev`.
    pub fn has_capabilities(&self) -> bool {
        self.derived_capabilities.as_ref().is_some_and(|caps| !caps.is_empty())
    }

    /// Serializes derived capabilities to validated storage JSON, if present.
    pub fn derived_capabilities_json(&self) -> Result<Option<String>, String> {
        match &self.derived_capabilities {
            Some(caps) if !caps.is_empty() => caps.to_storage_json().map(Some),
            _ => Ok(None),
        }
    }

    /// Whether anything useful was said at all.
    fn is_empty(&self) -> bool {
        !self.has_prices() && !self.has_limits() && !self.has_capabilities()
    }

    /// Whether two entries agree on the four base token prices.
    pub fn same_base_prices(&self, other: &Self) -> bool {
        self.input_price == other.input_price
            && self.output_price == other.output_price
            && self.cache_read_price == other.cache_read_price
            && self.cache_write_price == other.cache_write_price
    }

    /// Whether two entries agree on base prices and long-context pricing tiers.
    pub fn same_pricing(&self, other: &Self) -> bool {
        self.same_base_prices(other) && self.pricing_tiers == other.pricing_tiers
    }

    /// Whether two entries agree on token limits.
    pub fn same_limits(&self, other: &Self) -> bool {
        self.context_window == other.context_window && self.max_output_tokens == other.max_output_tokens
    }

    /// Whether two entries agree on derived capabilities.
    pub fn same_capabilities(&self, other: &Self) -> bool {
        self.derived_capabilities == other.derived_capabilities
    }
}

/// How a single-model lookup candidate matched the requested provider/model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelsDevMatchKind {
    /// Matched under the provider's mapped models.dev vendor entry.
    ProviderExact,
    /// Matched across other models.dev vendors (e.g. relay / custom provider).
    CrossProvider,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ModelsDevCandidate {
    pub match_kind: ModelsDevMatchKind,
    pub facts: ModelFacts,
}

/// models.dev as of one fetch, indexed by the id we normalise to.
#[derive(Debug)]
pub struct ModelsDevSnapshot {
    version: String,
    fetched_at: EpochMs,
    /// provider id → normalised model id → facts.
    providers: HashMap<String, HashMap<String, ModelFacts>>,
}

impl ModelsDevSnapshot {
    pub fn version(&self) -> &str {
        &self.version
    }

    pub fn fetched_at(&self) -> EpochMs {
        self.fetched_at
    }

    /// Priced facts for a model reached through one known vendor provider.
    #[cfg(test)]
    pub(crate) fn facts(&self, catalog_id: &str, base_url: &str, model_id: &str) -> Option<&ModelFacts> {
        self.facts_any(catalog_id, base_url, model_id)
            .filter(|facts| facts.has_prices())
    }

    /// Any facts (prices and/or token limits) for a model reached through one
    /// known vendor provider.
    pub(crate) fn facts_any(&self, catalog_id: &str, base_url: &str, model_id: &str) -> Option<&ModelFacts> {
        let normalized = normalize_model_id(model_id);
        for id in models_dev_provider_ids(catalog_id, base_url) {
            if let Some(facts) = self.providers.get(id).and_then(|models| models.get(&normalized)) {
                return Some(facts);
            }
        }
        None
    }

    /// Look up candidate entries for single-model prefill.
    ///
    /// Exact matches under the provider's mapped models.dev vendor come first,
    /// followed by exact normalised-id matches across other vendors (useful for
    /// relays/custom providers). If no exact match exists, falls back to a
    /// bounded substring search over normalised ids and display names.
    pub fn lookup_candidates(
        &self,
        catalog_id: Option<&str>,
        base_url: Option<&str>,
        query: &str,
    ) -> Vec<ModelsDevCandidate> {
        let normalized = normalize_model_id(query);
        if normalized.is_empty() {
            return Vec::new();
        }

        let mut results = Vec::new();
        let mut seen: HashSet<(String, String)> = HashSet::new();

        if let Some(cid) = catalog_id {
            for provider_id in models_dev_provider_ids(cid, base_url.unwrap_or("")) {
                if let Some(facts) = self.providers.get(provider_id).and_then(|m| m.get(&normalized))
                    && seen.insert((facts.provider_id.clone(), facts.model_id.clone()))
                {
                    results.push(ModelsDevCandidate {
                        match_kind: ModelsDevMatchKind::ProviderExact,
                        facts: facts.clone(),
                    });
                }
            }
        }

        let mut cross: Vec<ModelFacts> = Vec::new();
        for models in self.providers.values() {
            if let Some(facts) = models.get(&normalized)
                && seen.insert((facts.provider_id.clone(), facts.model_id.clone()))
            {
                cross.push(facts.clone());
            }
        }
        sort_model_facts(&mut cross);
        results.extend(cross.into_iter().map(|facts| ModelsDevCandidate {
            match_kind: ModelsDevMatchKind::CrossProvider,
            facts,
        }));

        if !results.is_empty() {
            results.truncate(MAX_SEARCH_CANDIDATES);
            return results;
        }

        // Substring fallback when the user typed a partial name or custom alias.
        let needle = normalized.as_str();
        let mut fuzzy: Vec<ModelFacts> = Vec::new();
        for models in self.providers.values() {
            for (norm_id, facts) in models {
                let name_matches = facts
                    .name
                    .as_deref()
                    .is_some_and(|name| name.to_ascii_lowercase().contains(needle));
                if (norm_id.contains(needle) || name_matches)
                    && seen.insert((facts.provider_id.clone(), facts.model_id.clone()))
                {
                    fuzzy.push(facts.clone());
                }
            }
        }
        sort_model_facts(&mut fuzzy);
        fuzzy.truncate(MAX_SEARCH_CANDIDATES);
        fuzzy
            .into_iter()
            .map(|facts| ModelsDevCandidate {
                match_kind: ModelsDevMatchKind::CrossProvider,
                facts,
            })
            .collect()
    }
}

fn provider_rank(provider_id: &str) -> usize {
    PREFERRED_PROVIDER_ORDER
        .iter()
        .position(|&candidate| candidate == provider_id)
        .unwrap_or(PREFERRED_PROVIDER_ORDER.len())
}

fn sort_model_facts(items: &mut [ModelFacts]) {
    items.sort_by(|a, b| {
        provider_rank(&a.provider_id)
            .cmp(&provider_rank(&b.provider_id))
            .then_with(|| a.provider_id.cmp(&b.provider_id))
            .then_with(|| a.model_id.cmp(&b.model_id))
    });
}

/// The one snapshot this process holds.
///
/// A whole models.dev document is a few megabytes and is read on demand, so
/// it is kept behind an `Arc` rather than cloned per lookup.
#[derive(Default)]
pub struct ModelsDevCatalog {
    snapshot: RwLock<Option<Arc<ModelsDevSnapshot>>>,
}

impl ModelsDevCatalog {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn current(&self) -> Option<Arc<ModelsDevSnapshot>> {
        self.snapshot
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn current_meta(&self) -> Option<(String, EpochMs)> {
        self.current().map(|s| (s.version.clone(), s.fetched_at))
    }

    fn store(&self, snapshot: ModelsDevSnapshot) -> Arc<ModelsDevSnapshot> {
        let arc = Arc::new(snapshot);
        *self.snapshot.write().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Arc::clone(&arc));
        arc
    }

    /// Test helper for injecting a deterministic snapshot without hitting the network.
    #[cfg(test)]
    pub(crate) fn store_for_tests(&self, snapshot: ModelsDevSnapshot) -> Arc<ModelsDevSnapshot> {
        self.store(snapshot)
    }

    /// Returns the in-memory snapshot if present (and `force_refresh` is false),
    /// otherwise fetches a fresh document from `models.dev` and caches it.
    pub async fn ensure_snapshot(&self, force_refresh: bool) -> Result<Arc<ModelsDevSnapshot>, String> {
        self.ensure_snapshot_with_transport(&ReqwestTransport::shared(), force_refresh)
            .await
    }

    pub async fn ensure_snapshot_with_transport(
        &self,
        transport: &impl HttpTransport,
        force_refresh: bool,
    ) -> Result<Arc<ModelsDevSnapshot>, String> {
        if !force_refresh && let Some(existing) = self.current() {
            return Ok(existing);
        }
        let fetched = fetch(transport).await?;
        Ok(self.store(fetched))
    }
}

/// What one pass changed, for the log line and UI summary.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SyncReport {
    /// Profiles whose four rates were written.
    pub filled: usize,
    /// Profiles kept because somebody had already priced them.
    pub kept: usize,
    /// Profiles skipped because two providers disagreed about the price.
    pub ambiguous: usize,
    /// Profiles no model of which models.dev knows.
    pub unmatched: usize,
}

/// Result of an explicit user-triggered sync pass.
#[derive(Debug, PartialEq, Eq)]
pub struct ManualSyncReport {
    pub report: SyncReport,
    pub synced_at: EpochMs,
    pub snapshot_version: String,
}

/// Fetches and parses the document.
///
/// `async fn fetch` on the trait rather than a body-first helper: this is the
/// one request in the app with no credential, no dialect and no retry of its
/// own, so it uses the transport directly.
pub async fn fetch(transport: &impl HttpTransport) -> Result<ModelsDevSnapshot, String> {
    let mut request = Request::new(http::Method::GET, API_URL.to_owned());
    request.timeout = Some(FETCH_TIMEOUT);
    let response = transport
        .execute(request)
        .await
        .map_err(|error| format!("models.dev: {error}"))?;
    let raw: HashMap<String, ApiProvider> = serde_json::from_slice(&response.body)
        .map_err(|error| format!("models.dev returned an unexpected document: {error}"))?;
    Ok(ModelsDevSnapshot::from_api(raw, now_ms()))
}

impl ModelsDevSnapshot {
    /// A snapshot built without going through the document's spelling rules,
    /// for tests that are about what happens to a row rather than what the
    /// document says.
    #[cfg(test)]
    pub(crate) fn from_facts(providers: HashMap<String, HashMap<String, ModelFacts>>) -> Self {
        Self::from_facts_with_version("test-snapshot-v1", 0, providers)
    }

    #[cfg(test)]
    pub(crate) fn from_facts_with_version(
        version: &str,
        fetched_at: EpochMs,
        providers: HashMap<String, HashMap<String, ModelFacts>>,
    ) -> Self {
        Self {
            version: version.to_owned(),
            fetched_at,
            providers,
        }
    }

    fn from_api(raw: HashMap<String, ApiProvider>, fetched_at: EpochMs) -> Self {
        let mut providers = HashMap::with_capacity(raw.len());
        for (provider_id, provider) in raw {
            // A newer release wins a collision: two spellings of one model at
            // different prices is a model that got cheaper, and the price a
            // person is billed today is the newer one. `release_date` is ISO
            // 8601, so comparing the strings orders the dates.
            let mut models: HashMap<String, (String, ModelFacts)> = HashMap::new();
            for (model_id, model) in provider.models.unwrap_or_default() {
                if !is_a_chat_model(&model) {
                    continue;
                }
                let raw_model_id = model.id.as_deref().unwrap_or(&model_id);
                let facts = facts_of(&provider_id, raw_model_id, &model);
                if facts.is_empty() {
                    continue;
                }
                let normalized = normalize_model_id(raw_model_id);
                if normalized.is_empty() {
                    continue;
                }
                let release = model.release_date.clone().unwrap_or_default();
                match models.get(&normalized) {
                    Some((existing, _)) if *existing >= release => {}
                    _ => {
                        models.insert(normalized, (release, facts));
                    }
                }
            }
            providers.insert(
                provider_id,
                models.into_iter().map(|(id, (_, facts))| (id, facts)).collect(),
            );
        }
        Self {
            version: uuid::Uuid::new_v4().to_string(),
            fetched_at,
            providers,
        }
    }
}

/// models.dev's shape, kept forgiving on purpose.
///
/// This is a third party's document that gains fields without asking. An
/// unknown field, a null, or a rate that stopped being a number must not take
/// the whole sync down; the fields below are the ones that matter and the rest
/// is ignored.
#[derive(Debug, serde::Deserialize)]
struct ApiProvider {
    #[serde(default)]
    models: Option<HashMap<String, ApiModel>>,
}

#[derive(Debug, serde::Deserialize)]
struct ApiModel {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    canonical_model_id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    release_date: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    tool_call: Option<bool>,
    #[serde(default)]
    reasoning: Option<bool>,
    #[serde(default)]
    reasoning_options: Option<Vec<ApiReasoningOption>>,
    #[serde(default)]
    temperature: Option<bool>,
    #[serde(default)]
    limit: Option<ApiLimit>,
    #[serde(default)]
    cost: Option<ApiCost>,
    #[serde(default)]
    modalities: Option<ApiModalities>,
    #[serde(default)]
    experimental: Option<ApiExperimental>,
    #[serde(default)]
    interleaved: Option<ApiInterleaved>,
}

#[derive(Debug, serde::Deserialize)]
struct ApiReasoningOption {
    #[serde(default, rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    values: Option<Vec<String>>,
    #[serde(default)]
    min: Option<i64>,
    #[serde(default)]
    #[allow(dead_code)]
    max: Option<i64>,
}

#[derive(Debug, serde::Deserialize)]
struct ApiExperimental {
    #[serde(default)]
    modes: Option<ApiExperimentalModes>,
}

#[derive(Debug, serde::Deserialize)]
struct ApiExperimentalModes {
    #[serde(default)]
    fast: Option<ApiExperimentalMode>,
}

#[derive(Debug, serde::Deserialize)]
struct ApiExperimentalMode {
    #[serde(default)]
    provider: Option<ApiExperimentalModeProvider>,
}

#[derive(Debug, serde::Deserialize)]
struct ApiExperimentalModeProvider {
    #[serde(default)]
    body: Option<serde_json::Map<String, serde_json::Value>>,
    #[serde(default)]
    headers: Option<HashMap<String, String>>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(untagged)]
enum ApiInterleaved {
    Bool(#[allow(dead_code)] bool),
    Object {
        #[serde(default)]
        field: Option<String>,
    },
}

#[derive(Debug, serde::Deserialize)]
struct ApiLimit {
    #[serde(default)]
    context: Option<i64>,
    #[serde(default)]
    output: Option<i64>,
}

#[derive(Debug, serde::Deserialize)]
struct ApiCost {
    #[serde(default)]
    input: Option<serde_json::Number>,
    #[serde(default)]
    output: Option<serde_json::Number>,
    #[serde(default)]
    cache_read: Option<serde_json::Number>,
    #[serde(default)]
    cache_write: Option<serde_json::Number>,
    #[serde(default)]
    tiers: Option<Vec<ApiCostTier>>,
    #[serde(default)]
    context_over_200k: Option<ApiCostRates>,
}

#[derive(Debug, serde::Deserialize)]
struct ApiCostRates {
    #[serde(default)]
    input: Option<serde_json::Number>,
    #[serde(default)]
    output: Option<serde_json::Number>,
    #[serde(default)]
    cache_read: Option<serde_json::Number>,
    #[serde(default)]
    cache_write: Option<serde_json::Number>,
}

#[derive(Debug, serde::Deserialize)]
struct ApiCostTier {
    #[serde(default)]
    input: Option<serde_json::Number>,
    #[serde(default)]
    output: Option<serde_json::Number>,
    #[serde(default)]
    cache_read: Option<serde_json::Number>,
    #[serde(default)]
    cache_write: Option<serde_json::Number>,
    #[serde(default)]
    tier: Option<ApiTierSpec>,
}

#[derive(Debug, serde::Deserialize)]
struct ApiTierSpec {
    #[serde(default, rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    size: Option<i64>,
}

#[derive(Debug, serde::Deserialize)]
struct ApiModalities {
    #[serde(default)]
    input: Option<Vec<String>>,
    #[serde(default)]
    output: Option<Vec<String>>,
}

const NON_TEXT_OUTPUT_MODALITIES: [&str; 3] = ["audio", "image", "video"];

/// Whether a model is chat/coding rather than an embedding, a speech model or a
/// retired one. Pricing an embedding model would put its per-token rate on a
/// profile nobody can talk to.
fn is_a_chat_model(model: &ApiModel) -> bool {
    if model
        .status
        .as_deref()
        .is_some_and(|status| status.eq_ignore_ascii_case("deprecated"))
    {
        return false;
    }
    let Some(output) = model
        .modalities
        .as_ref()
        .and_then(|modalities| modalities.output.as_ref())
    else {
        return true;
    };
    output.is_empty()
        || (output.iter().any(|modality| modality.eq_ignore_ascii_case("text"))
            && !output.iter().any(|modality| {
                NON_TEXT_OUTPUT_MODALITIES
                    .iter()
                    .any(|known| modality.eq_ignore_ascii_case(known))
            }))
}

fn positive_i32(raw: Option<i64>) -> Option<i32> {
    raw.filter(|&n| n > 0).and_then(|n| i32::try_from(n).ok())
}

fn parse_pricing_tiers(cost: Option<&ApiCost>) -> Vec<PriceTier> {
    let Some(cost) = cost else {
        return Vec::new();
    };
    let mut parsed: Vec<PriceTier> = Vec::new();
    if let Some(tiers) = &cost.tiers {
        for entry in tiers {
            let Some(spec) = &entry.tier else {
                continue;
            };
            if spec.kind.as_deref() != Some("context") {
                continue;
            }
            let Some(size) = spec.size.filter(|&size| size > 0) else {
                continue;
            };
            let (Some(input_price), Some(output_price)) = (price(entry.input.as_ref()), price(entry.output.as_ref()))
            else {
                continue;
            };
            parsed.push(PriceTier {
                min_prompt_tokens: size,
                input_price,
                output_price,
                cache_read_price: price(entry.cache_read.as_ref()),
                cache_write_price: price(entry.cache_write.as_ref()),
                cache_write_1h_price: None,
            });
        }
    }
    if parsed.is_empty()
        && let Some(over) = &cost.context_over_200k
        && let (Some(input_price), Some(output_price)) = (price(over.input.as_ref()), price(over.output.as_ref()))
    {
        parsed.push(PriceTier {
            min_prompt_tokens: 200_000,
            input_price,
            output_price,
            cache_read_price: price(over.cache_read.as_ref()),
            cache_write_price: price(over.cache_write.as_ref()),
            cache_write_1h_price: None,
        });
    }
    parsed.sort_by_key(|tier| tier.min_prompt_tokens);
    parsed.dedup_by_key(|tier| tier.min_prompt_tokens);
    parsed
}

fn origin_vendor_for(provider_id: &str, model: &ApiModel) -> String {
    if let Some(canonical) = model.canonical_model_id.as_deref().map(str::trim)
        && let Some((vendor, _)) = canonical.split_once('/')
        && !vendor.trim().is_empty()
    {
        return vendor.trim().to_ascii_lowercase();
    }
    provider_id.trim().to_ascii_lowercase()
}

fn map_input_modalities(inputs: &[String]) -> Vec<ReadableMime> {
    let mut allowed: BTreeSet<ReadableMime> = BTreeSet::new();
    for modality in inputs {
        match modality.trim().to_ascii_lowercase().as_str() {
            "image" => {
                allowed.extend(ReadableMime::IMAGES.iter().copied());
            }
            "pdf" => {
                allowed.insert(ReadableMime::ApplicationPdf);
            }
            "audio" => {
                allowed.insert(ReadableMime::AudioMpeg);
                allowed.insert(ReadableMime::AudioWav);
                allowed.insert(ReadableMime::AudioOgg);
            }
            "video" => {
                allowed.insert(ReadableMime::VideoMp4);
                allowed.insert(ReadableMime::VideoWebm);
            }
            _ => {}
        }
    }
    ReadableMime::ALL
        .iter()
        .copied()
        .filter(|mime| allowed.contains(mime))
        .collect()
}

/// Derives Layer 2 (`ProviderCapabilityOverrides`) from one `models.dev` model
/// entry. Pure and deterministic — never guesses model-ID-specific overrides.
fn derive_capabilities(provider_id: &str, model: &ApiModel) -> Option<ProviderCapabilityOverrides> {
    let mut patch = ProviderCapabilityOverrides::default();
    let origin_vendor = origin_vendor_for(provider_id, model);

    if let Some(tool_call) = model.tool_call {
        patch.supports_tools = OverrideField::Set(tool_call);
    }

    if let Some(temperature) = model.temperature {
        patch.supports_temperature = OverrideField::Set(temperature);
        patch.supports_top_p = OverrideField::Set(temperature);
    }

    if let Some(inputs) = model.modalities.as_ref().and_then(|m| m.input.as_ref())
        && !inputs.is_empty()
    {
        patch.readable_mime_types = OverrideField::Set(map_input_modalities(inputs));
    }

    match model.reasoning {
        Some(false) => {
            patch.supports_thinking = OverrideField::Set(false);
            patch.supports_thinking_off = OverrideField::Set(true);
            patch.thinking_style = OverrideField::Set(ThinkingStyle::None);
            patch.supported_efforts = OverrideField::Set(Vec::new());
        }
        Some(true) => {
            patch.supports_thinking = OverrideField::Set(true);
            let options = model.reasoning_options.as_deref().unwrap_or(&[]);
            let has_toggle = options
                .iter()
                .any(|opt| opt.kind.as_deref().is_some_and(|k| k.eq_ignore_ascii_case("toggle")));
            let budget_opt = options.iter().find(|opt| {
                opt.kind
                    .as_deref()
                    .is_some_and(|k| k.eq_ignore_ascii_case("budget_tokens"))
            });
            let effort_opt = options
                .iter()
                .find(|opt| opt.kind.as_deref().is_some_and(|k| k.eq_ignore_ascii_case("effort")));

            let mut effort_has_none = false;
            let mut parsed_efforts: Vec<CapabilityEffort> = Vec::new();
            if let Some(opt) = effort_opt
                && let Some(values) = opt.values.as_deref()
            {
                let mut seen: BTreeSet<CapabilityEffort> = BTreeSet::new();
                for value in values {
                    let lower = value.trim().to_ascii_lowercase();
                    if lower == "none" {
                        effort_has_none = true;
                    } else if let Some(effort) = CapabilityEffort::parse(&lower) {
                        seen.insert(effort);
                    }
                }
                parsed_efforts = seen.into_iter().collect();
            }

            let (style, supports_off, efforts) = if let Some(budget) = budget_opt {
                // When `budget_tokens` is declared (including Anthropic 4.5/4.6
                // models that list both `budget_tokens` and `effort`, plus
                // Gemini 2.5 Flash/Pro), `Budget` is universally valid without
                // risking HTTP 400 on models that reject `adaptive`.
                let can_off = has_toggle || budget.min == Some(0);
                (ThinkingStyle::Budget, can_off, parsed_efforts)
            } else if effort_opt.is_some() {
                let (style, can_off) = match origin_vendor.as_str() {
                    "anthropic" => {
                        if has_toggle {
                            (ThinkingStyle::Adaptive, true)
                        } else {
                            (ThinkingStyle::AlwaysOn, false)
                        }
                    }
                    "deepseek" => {
                        if has_toggle {
                            (ThinkingStyle::ToggleOff, true)
                        } else {
                            (ThinkingStyle::EffortOnly, false)
                        }
                    }
                    _ => (ThinkingStyle::EffortOnly, has_toggle || effort_has_none),
                };
                (style, can_off, parsed_efforts)
            } else if has_toggle {
                let style = match origin_vendor.as_str() {
                    "anthropic" => ThinkingStyle::Adaptive,
                    "deepseek" => ThinkingStyle::ToggleOff,
                    _ => ThinkingStyle::EffortOnly,
                };
                (style, true, Vec::new())
            } else {
                let style = match origin_vendor.as_str() {
                    "anthropic" => ThinkingStyle::AlwaysOn,
                    _ => ThinkingStyle::EffortOnly,
                };
                (style, false, Vec::new())
            };

            patch.thinking_style = OverrideField::Set(style);
            patch.supports_thinking_off = OverrideField::Set(supports_off);
            patch.supported_efforts = OverrideField::Set(efforts);
        }
        None => {}
    }

    if let Some(fast) = model
        .experimental
        .as_ref()
        .and_then(|exp| exp.modes.as_ref())
        .and_then(|modes| modes.fast.as_ref())
        && let Some(prov) = fast.provider.as_ref()
        && (prov.body.as_ref().is_some_and(|body| !body.is_empty())
            || prov.headers.as_ref().is_some_and(|headers| !headers.is_empty()))
    {
        patch.supports_fast = OverrideField::Set(true);
        let mut safe_headers: BTreeMap<String, String> = BTreeMap::new();
        if let Some(headers) = prov.headers.as_ref() {
            for (name, value) in headers {
                if is_safe_fast_mode_header(name, value) {
                    safe_headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
                }
            }
        }
        patch.fast_mode_headers = OverrideField::Set(safe_headers);
    } else if model.reasoning.is_some() || model.tool_call.is_some() || model.temperature.is_some() {
        patch.supports_fast = OverrideField::Set(false);
        patch.fast_mode_headers = OverrideField::Set(BTreeMap::new());
    }

    if let Some(ApiInterleaved::Object { field: Some(raw_field) }) = &model.interleaved
        && let Ok(parsed) = InterleavedReasoningField::parse(&raw_field.trim().to_ascii_lowercase())
    {
        patch.interleaved_reasoning_field = OverrideField::Set(Some(parsed));
    }

    if patch.is_empty() || patch.validate().is_err() {
        None
    } else {
        Some(patch)
    }
}

fn facts_of(provider_id: &str, model_id: &str, model: &ApiModel) -> ModelFacts {
    let cost = model.cost.as_ref();
    let limit = model.limit.as_ref();
    ModelFacts {
        provider_id: provider_id.to_owned(),
        model_id: model_id.to_owned(),
        canonical_model_id: model
            .canonical_model_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        name: model
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        context_window: positive_i32(limit.and_then(|l| l.context)),
        max_output_tokens: positive_i32(limit.and_then(|l| l.output)),
        input_price: cost.and_then(|cost| price(cost.input.as_ref())),
        output_price: cost.and_then(|cost| price(cost.output.as_ref())),
        cache_read_price: cost.and_then(|cost| price(cost.cache_read.as_ref())),
        cache_write_price: cost.and_then(|cost| price(cost.cache_write.as_ref())),
        pricing_tiers: parse_pricing_tiers(cost),
        derived_capabilities: derive_capabilities(provider_id, model),
    }
}

/// A JSON number to an exact decimal string.
///
/// `Number`'s `Display` is the shortest representation that round-trips, so
/// `0.1` stays `0.1` and `1` stays `1`. The value never becomes an `f64` of
/// ours and never takes part in arithmetic — the database stores it and
/// `agent::pricing` does the only multiplication that matters.
fn price(number: Option<&serde_json::Number>) -> Option<Decimal> {
    let parsed = Decimal::from_str(&number?.to_string()).ok()?;
    (!parsed.is_negative()).then_some(parsed)
}

/// The spellings a model id appears in, reduced to one.
///
/// `openai/gpt-5`, `gpt-5:fast` and `gpt-5[1m]` are the same model reached
/// through different doors; a profile prices the model, not the door.
pub fn normalize_model_id(raw: &str) -> String {
    let after_slash = raw.rsplit('/').next().unwrap_or(raw);
    let before_variant = after_slash.split(':').next().unwrap_or(after_slash);
    let mut normalized = before_variant.trim().replace('@', "-").to_lowercase();
    if let Some(stripped) = normalized.strip_suffix("[1m]") {
        normalized = stripped.trim().to_owned();
    }
    normalized
}

/// Which models.dev providers describe a row in ours.
///
/// A vendor with a `.cn` endpoint prices in a separate entry for the same
/// models, so the address picks between the two; the other is a fallback for a
/// row whose address was typed without the region.
fn models_dev_provider_ids(catalog_id: &str, base_url: &str) -> Vec<&'static str> {
    meridian_providers::vendors::models_dev_provider_ids(catalog_id, base_url)
        .iter()
        .map(String::as_str)
        .collect()
}

pub fn resolve_provider_catalog_id(row: &provider::Model) -> Option<String> {
    catalog_of(row)
}

pub(crate) fn catalog_of(row: &provider::Model) -> Option<String> {
    if let Some(id) = &row.catalog_id {
        return Some(id.clone());
    }
    catalog::identify(row.provider_type.as_str(), &row.base_url)
        .or_else(|| {
            // A row written before `catalog_id` existed may carry a version
            // segment its vendor's preset does not (`…:443/v1`). The vendor is
            // still the same one; `identify` still has to answer uniquely.
            strip_version_segment(&row.base_url).and_then(|base| catalog::identify(row.provider_type.as_str(), base))
        })
        .map(str::to_owned)
}

/// `https://api.anthropic.com/v1` → `https://api.anthropic.com`, and nothing
/// else. Only a trailing `v<digits>[beta…]` is removed, because that is the one
/// spelling difference between a preset and the same address typed by hand.
fn strip_version_segment(url: &str) -> Option<&str> {
    let trimmed = url.trim().trim_end_matches('/');
    let (head, last) = trimmed.rsplit_once('/')?;
    let digits = last
        .strip_prefix('v')?
        .chars()
        .take_while(|character| character.is_ascii_digit())
        .count();
    if digits == 0 {
        return None;
    }
    let tail = &last[1 + digits..];
    (tail.is_empty() || tail.to_ascii_lowercase().starts_with("beta")).then_some(head)
}

/// Whether automatic sync may write/refresh L2 `derived_capabilities` on this
/// profile. Never touches L3 `capability_overrides`.
pub(crate) fn may_write_capabilities(profile: &model_profile::Model, facts: &ModelFacts) -> bool {
    if !facts.has_capabilities() {
        return false;
    }
    match profile.capability_source {
        Some(model_profile::CapabilitySource::Manual) => false,
        Some(model_profile::CapabilitySource::ModelsDev) => true,
        None => profile.derived_capabilities.is_none(),
    }
}

/// Whether this profile's four rates may be written silently by automatic sync.
///
/// Two states qualify: nobody has priced it (all NULL), or it already holds
/// exactly what models.dev says (which is what we wrote last time, and writing
/// it again changes nothing). Anything else is a decision automatic sync must
/// leave alone.
pub(crate) fn may_write(profile: &model_profile::Model, facts: &ModelFacts) -> bool {
    let already_says_the_same = profile.input_price == facts.input_price
        && profile.output_price == facts.output_price
        && profile.cache_read_price == facts.cache_read_price
        && profile.cache_write_price == facts.cache_write_price;
    already_says_the_same
        || (profile.input_price.is_none()
            && profile.output_price.is_none()
            && profile.cache_read_price.is_none()
            && profile.cache_write_price.is_none())
}

/// Reads the opt-in automatic sync preference (`false` when unset).
pub async fn is_auto_sync_enabled(db: &Db) -> Result<bool, String> {
    ops::preference::parse_bool(
        SYNC_ENABLED_KEY,
        ops::preference::get(db, SYNC_ENABLED_KEY)
            .await
            .map_err(|error| error.to_string())?
            .as_deref(),
        SYNC_ENABLED_DEFAULT,
    )
}

/// Updates the opt-in automatic sync preference.
pub async fn set_auto_sync_enabled(db: &Db, enabled: bool) -> Result<(), String> {
    let value = if enabled { "true" } else { "false" };
    let now = now_ms();
    db.write(async |tx| ops::preference::set(tx, SYNC_ENABLED_KEY, value, now).await)
        .await
        .map_err(|error| error.to_string())
}

/// Reads the timestamp (epoch ms) of the last completed sync pass, if any.
pub async fn last_sync_at(db: &Db) -> Result<Option<EpochMs>, String> {
    let raw = ops::preference::get(db, SYNC_AT_KEY)
        .await
        .map_err(|error| error.to_string())?;
    raw.map(|value| {
        value
            .parse::<EpochMs>()
            .map_err(|error| format!("preference `{SYNC_AT_KEY}` has invalid timestamp {value:?}: {error}"))
    })
    .transpose()
}

/// One automatic pass over every profile.
///
/// Strictly checks `models_dev.price_sync` (default `false`) before touching
/// the network: when disabled, zero HTTP requests are made.
pub async fn sync_once(db: &Db, catalog: &ModelsDevCatalog, force: bool) -> Result<SyncReport, String> {
    sync_auto_with_transport(db, catalog, &ReqwestTransport::shared(), force).await
}

pub async fn sync_auto_with_transport(
    db: &Db,
    catalog: &ModelsDevCatalog,
    transport: &impl HttpTransport,
    force: bool,
) -> Result<SyncReport, String> {
    // pool-read-before-write: the switch is read before a network fetch, and
    // the fetch must not run inside `BEGIN IMMEDIATE`. A switch flipped while
    // the document is in flight is picked up by the next pass, not this one.
    if !is_auto_sync_enabled(db).await? {
        debug!("models.dev price sync is off");
        return Ok(SyncReport::default());
    }

    let snapshot = match catalog.current() {
        Some(existing) if !force && now_ms() - existing.fetched_at < SYNC_PERIOD.as_millis() as i64 => existing,
        _ => {
            let fetched = fetch(transport).await?;
            catalog.store(fetched)
        }
    };

    let report = apply(db, &snapshot).await?;
    let now = now_ms();
    db.write(async |tx| ops::preference::set(tx, SYNC_AT_KEY, &now.to_string(), now).await)
        .await
        .map_err(|error| error.to_string())?;
    Ok(report)
}

/// Explicit user-triggered sync ("Sync now"): runs independently of whether
/// the 24h automatic sync toggle is enabled.
pub async fn sync_manual(db: &Db, catalog: &ModelsDevCatalog, force: bool) -> Result<ManualSyncReport, String> {
    sync_manual_with_transport(db, catalog, &ReqwestTransport::shared(), force).await
}

pub async fn sync_manual_with_transport(
    db: &Db,
    catalog: &ModelsDevCatalog,
    transport: &impl HttpTransport,
    force: bool,
) -> Result<ManualSyncReport, String> {
    let snapshot = catalog.ensure_snapshot_with_transport(transport, force).await?;
    let report = apply(db, &snapshot).await?;
    let synced_at = now_ms();
    db.write(async |tx| ops::preference::set(tx, SYNC_AT_KEY, &synced_at.to_string(), synced_at).await)
        .await
        .map_err(|error| error.to_string())?;
    Ok(ManualSyncReport {
        report,
        synced_at,
        snapshot_version: snapshot.version.clone(),
    })
}

/// Fills every profile the snapshot knows a price for.
///
/// The reads and the write share one transaction: the decision depends on the
/// row being written, and a save landing between them would otherwise be
/// overwritten. The document is fetched outside it — a network wait inside
/// `BEGIN IMMEDIATE` would hold the database for as long as models.dev took.
async fn apply(db: &Db, snapshot: &ModelsDevSnapshot) -> Result<SyncReport, String> {
    db.write(async |tx| ops::model_price::apply(tx, snapshot).await)
        .await
        .map_err(|error| error.to_string())
}

/// Fills one model's profile right after a save, ONLY when automatic sync is
/// enabled and a snapshot is already in memory.
///
/// When automatic sync is off, even a snapshot fetched earlier via on-demand
/// lookup must never trigger silent price writes on save.
pub async fn fill_for_config(db: &Db, catalog: &ModelsDevCatalog, provider_id: &str, model_id: &str) {
    match is_auto_sync_enabled(db).await {
        Ok(true) => {}
        Ok(false) => return,
        Err(error) => {
            warn!(error = %error, "could not read models.dev auto-sync preference; skipping post-save fill");
            return;
        }
    }
    let Some(snapshot) = catalog.current() else {
        return;
    };
    if let Err(error) = fill_one(db, &snapshot, provider_id, model_id).await {
        warn!(error = %error, "models.dev could not fill the prices of a saved model");
    }
}

async fn fill_one(db: &Db, snapshot: &ModelsDevSnapshot, provider_id: &str, model_id: &str) -> Result<(), String> {
    db.write(async |tx| ops::model_price::fill_one(tx, snapshot, provider_id, model_id).await)
        .await
        .map(|_| ())
        .map_err(|error| error.to_string())
}

/// Result of a read-only batch diff preview.
#[derive(Debug)]
pub struct BatchPreviewResult {
    pub snapshot_version: String,
    pub snapshot_fetched_at: EpochMs,
    pub items: Vec<ops::model_price::BatchPricePreviewItem>,
}

/// Preview models.dev pricing diffs across configured chat models without
/// writing to the database.
pub async fn preview_batch(
    db: &Db,
    catalog: &ModelsDevCatalog,
    provider_id: Option<&str>,
    force_refresh: bool,
) -> Result<BatchPreviewResult, String> {
    let snapshot = catalog.ensure_snapshot(force_refresh).await?;
    let items = db
        .read(async |tx| ops::model_price::preview_batch(tx, &snapshot, provider_id).await)
        .await
        .map_err(|error| error.to_string())?;
    Ok(BatchPreviewResult {
        snapshot_version: snapshot.version().to_owned(),
        snapshot_fetched_at: snapshot.fetched_at(),
        items,
    })
}

/// Apply explicitly selected rows from a previous batch preview.
///
/// Refuses the entire batch if the in-memory snapshot version changed or any
/// selected row was modified since preview.
pub async fn apply_batch(
    db: &Db,
    catalog: &ModelsDevCatalog,
    snapshot_version: &str,
    items: &[ops::model_price::BatchPriceApplyItem],
) -> Result<ops::model_price::BatchPriceApplyReport, String> {
    let Some(snapshot) = catalog.current() else {
        return Err("stale preview: models.dev snapshot is no longer in memory; preview again".into());
    };
    if snapshot.version() != snapshot_version {
        return Err("stale preview: models.dev snapshot has changed since preview; preview again".into());
    }
    db.write(async |tx| ops::model_price::apply_batch(tx, &snapshot, items).await)
        .await
        .map_err(|error| error.to_string())
}

/// Starts the timer. One pass thirty seconds after startup, then once a day.
///
/// Because `models_dev.price_sync` defaults to `false`, the loop performs zero
/// network requests until the user opts in.
pub fn spawn_sync_loop(db: Db, catalog: Arc<ModelsDevCatalog>) {
    tokio::spawn(async move {
        tokio::time::sleep(FIRST_SYNC_DELAY).await;
        loop {
            match sync_once(&db, &catalog, true).await {
                Ok(report) if report.filled > 0 || report.kept > 0 || report.ambiguous > 0 || report.unmatched > 0 => {
                    info!(
                        filled = report.filled,
                        kept = report.kept,
                        ambiguous = report.ambiguous,
                        unmatched = report.unmatched,
                        "models.dev price sync finished"
                    );
                }
                Ok(_) => {}
                Err(error) => warn!(error = %error, "models.dev price sync failed; prices are unchanged"),
            }
            tokio::time::sleep(SYNC_PERIOD).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::client::{Response, StreamResponse, TransportError};
    use crate::db::entity::model_config;
    use crate::db::sea::sea_test_db;
    use crate::db::types::SqlBool;
    use crate::provider::registry::{ApiFormat, CredentialKind, ProviderType, TransportProfile};

    struct CountingTransport {
        calls: AtomicUsize,
        body: Vec<u8>,
    }

    impl CountingTransport {
        fn new(body: &str) -> Self {
            Self {
                calls: AtomicUsize::new(0),
                body: body.as_bytes().to_vec(),
            }
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl HttpTransport for CountingTransport {
        async fn execute(&self, _request: Request) -> Result<Response, TransportError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(Response {
                status: http::StatusCode::OK,
                headers: http::HeaderMap::new(),
                body: self.body.clone().into(),
            })
        }

        async fn stream(&self, _request: Request) -> Result<StreamResponse, TransportError> {
            unreachable!("models_dev never streams")
        }
    }

    fn snapshot(json: &str) -> ModelsDevSnapshot {
        let raw: HashMap<String, ApiProvider> = serde_json::from_str(json).expect("the fixture must parse");
        ModelsDevSnapshot::from_api(raw, 0)
    }

    fn price_of(raw: &str) -> Option<Decimal> {
        Decimal::from_str(raw).ok()
    }

    const DOCUMENT: &str = r#"{
        "anthropic": {
            "models": {
                "claude-sonnet-4": {
                    "id": "claude-sonnet-4",
                    "name": "Claude Sonnet 4",
                    "release_date": "2025-05-22",
                    "limit": {"context": 200000, "output": 64000},
                    "cost": {
                        "input": 3,
                        "output": 15,
                        "cache_read": 0.3,
                        "cache_write": 3.75,
                        "context_over_200k": {"input": 6, "output": 22.5, "cache_read": 0.6, "cache_write": 7.5}
                    }
                },
                "anthropic/claude-sonnet-4": {
                    "id": "anthropic/claude-sonnet-4",
                    "release_date": "2025-01-01",
                    "cost": {"input": 99, "output": 99}
                },
                "claude-retired": {
                    "status": "deprecated",
                    "cost": {"input": 1, "output": 2}
                },
                "text-embedding-4": {
                    "modalities": {"output": ["embedding"]},
                    "cost": {"input": 0.1}
                },
                "claude-no-price": {"name": "No price"},
                "claude-limits-only": {
                    "id": "claude-limits-only",
                    "name": "Claude Limits Only",
                    "limit": {"context": 128000, "output": 16384}
                }
            }
        },
        "openai": {
            "models": {
                "gpt-5.6": {
                    "id": "gpt-5.6",
                    "name": "GPT-5.6",
                    "limit": {"context": 1050000, "output": 128000},
                    "cost": {
                        "input": 5,
                        "output": 30,
                        "cache_read": 0.5,
                        "tiers": [
                            {
                                "input": 10,
                                "output": 45,
                                "cache_read": 1,
                                "tier": {"type": "context", "size": 272000}
                            }
                        ],
                        "context_over_200k": {"input": 99, "output": 99}
                    }
                }
            }
        },
        "deepseek": {
            "models": {
                "deepseek-flash": {
                    "id": "deepseek-flash",
                    "name": "DeepSeek Flash",
                    "limit": {"context": 1048576, "output": 393216},
                    "cost": {"input": 0.15, "output": 0.6, "cache_read": 0.003}
                }
            }
        },
        "moonshotai-cn": {
            "models": {
                "kimi-k3": {
                    "id": "kimi-k3",
                    "cost": {"input": 0.6, "output": 2.5}
                }
            }
        }
    }"#;

    #[test]
    fn a_model_is_found_under_every_spelling_of_its_id() {
        let snapshot = snapshot(DOCUMENT);
        let facts = snapshot
            .facts("anthropic", "https://api.anthropic.com/v1", "claude-sonnet-4")
            .expect("the model is in the document");
        assert_eq!(facts.context_window, Some(200_000));
        assert_eq!(facts.max_output_tokens, Some(64_000));
        assert_eq!(facts.input_price, price_of("3"));
        assert_eq!(facts.output_price, price_of("15"));
        assert_eq!(facts.cache_read_price, price_of("0.3"));
        assert_eq!(facts.cache_write_price, price_of("3.75"));
        assert_eq!(facts.pricing_tiers.len(), 1);
        assert_eq!(facts.pricing_tiers[0].min_prompt_tokens, 200_000);
        assert_eq!(facts.pricing_tiers[0].input_price, price_of("6").unwrap());

        for spelling in [
            "anthropic/claude-sonnet-4",
            "claude-sonnet-4:beta",
            "claude-sonnet-4[1m]",
        ] {
            let facts = snapshot
                .facts("anthropic", "https://api.anthropic.com/v1", spelling)
                .expect(spelling);
            assert_eq!(facts.input_price, price_of("3"), "{spelling}");
        }
    }

    #[test]
    fn explicit_cost_tiers_win_over_context_over_200k_fallback() {
        let snapshot = snapshot(DOCUMENT);
        let facts = snapshot
            .facts("openai", "https://api.openai.com/v1", "gpt-5.6")
            .expect("gpt-5.6");
        assert_eq!(facts.context_window, Some(1_050_000));
        assert_eq!(facts.max_output_tokens, Some(128_000));
        assert_eq!(facts.pricing_tiers.len(), 1);
        assert_eq!(facts.pricing_tiers[0].min_prompt_tokens, 272_000);
        assert_eq!(facts.pricing_tiers[0].input_price, price_of("10").unwrap());
        assert_eq!(facts.pricing_tiers[0].output_price, price_of("45").unwrap());
    }

    #[test]
    fn a_retired_or_non_chat_model_is_not_a_price() {
        let snapshot = snapshot(DOCUMENT);
        assert!(
            snapshot
                .facts("anthropic", "https://api.anthropic.com", "claude-retired")
                .is_none()
        );
        assert!(
            snapshot
                .facts("anthropic", "https://api.anthropic.com", "text-embedding-4")
                .is_none()
        );
        assert!(
            snapshot
                .facts("anthropic", "https://api.anthropic.com", "claude-no-price")
                .is_none()
        );
        // Limits-only models are excluded from pricing sync (`facts`) but remain
        // available for explicit single-model prefill (`facts_any`).
        assert!(
            snapshot
                .facts("anthropic", "https://api.anthropic.com", "claude-limits-only")
                .is_none()
        );
        let limits_only = snapshot
            .facts_any("anthropic", "https://api.anthropic.com", "claude-limits-only")
            .expect("limits-only model is available for prefill");
        assert_eq!(limits_only.context_window, Some(128_000));
        assert_eq!(limits_only.max_output_tokens, Some(16_384));
    }

    #[test]
    fn lookup_candidates_returns_provider_exact_first_and_supports_relays() {
        let snapshot = snapshot(DOCUMENT);
        let exact = snapshot.lookup_candidates(Some("deepseek"), Some("https://api.deepseek.com"), "deepseek-flash");
        assert_eq!(exact.len(), 1);
        assert_eq!(exact[0].match_kind, ModelsDevMatchKind::ProviderExact);
        assert_eq!(exact[0].facts.context_window, Some(1_048_576));

        // Relay / custom provider with no catalog_id still finds the official
        // entry as a cross-provider candidate.
        let relay = snapshot.lookup_candidates(None, None, "deepseek-flash");
        assert_eq!(relay.len(), 1);
        assert_eq!(relay[0].match_kind, ModelsDevMatchKind::CrossProvider);
        assert_eq!(relay[0].facts.provider_id, "deepseek");
    }

    #[test]
    fn the_region_of_the_address_picks_the_provider_entry() {
        let snapshot = snapshot(DOCUMENT);
        assert_eq!(
            models_dev_provider_ids("moonshot", "https://api.moonshot.cn/v1")[0],
            "moonshotai-cn"
        );
        assert_eq!(
            models_dev_provider_ids("moonshot", "https://api.moonshot.ai/v1")[0],
            "moonshotai"
        );
        assert!(models_dev_provider_ids("litert_lm", "http://localhost").is_empty());
        assert!(
            snapshot
                .facts("moonshot", "https://api.moonshot.cn/v1", "kimi-k3")
                .is_some()
        );
    }

    #[test]
    fn a_model_id_normalises_to_one_identity_across_doors() {
        assert_eq!(normalize_model_id("openai/gpt-5"), "gpt-5");
        assert_eq!(normalize_model_id("gpt-5:fast"), "gpt-5");
        assert_eq!(normalize_model_id("gpt-5[1m]"), "gpt-5");
        assert_eq!(
            normalize_model_id("Claude-Sonnet-4@20250514"),
            "claude-sonnet-4-20250514"
        );
        assert_eq!(normalize_model_id("  gpt-5  "), "gpt-5");
    }

    fn profile(
        input: Option<&str>,
        output: Option<&str>,
        cache_read: Option<&str>,
        cache_write: Option<&str>,
    ) -> model_profile::Model {
        model_profile::Model {
            id: "profile".into(),
            name: "A model".into(),
            context_window: 200_000,
            compact_threshold: 150_000,
            max_output_tokens: Some(64_000),
            input_price: input.and_then(price_of),
            output_price: output.and_then(price_of),
            cache_read_price: cache_read.and_then(price_of),
            cache_write_price: cache_write.and_then(price_of),
            cache_write_1h_price: None,
            cache_ttl: None,
            pricing_tiers: None,
            capability_overrides: None,
            created_at: 0,
            updated_at: 0,
            canonical_id: None,
            capability_domain: crate::provider::CapabilityDomain::Chat,
            family: None,
            icon: None,
            routing_policy: crate::provider::RoutingPolicy::StickyManual,
            is_archived: SqlBool::FALSE,
            pricing_source: None,
            derived_capabilities: None,
            capability_source: None,
        }
    }

    fn facts() -> ModelFacts {
        ModelFacts {
            provider_id: "anthropic".into(),
            model_id: "claude-sonnet-4".into(),
            canonical_model_id: None,
            name: Some("Claude Sonnet 4".into()),
            context_window: Some(200_000),
            max_output_tokens: Some(64_000),
            input_price: price_of("3"),
            output_price: price_of("15"),
            cache_read_price: price_of("0.3"),
            cache_write_price: price_of("3.75"),
            pricing_tiers: Vec::new(),
            derived_capabilities: None,
        }
    }

    #[test]
    fn an_unpriced_profile_is_written() {
        assert!(may_write(&profile(None, None, None, None), &facts()));
    }

    #[test]
    fn a_profile_somebody_priced_is_left_alone() {
        assert!(!may_write(&profile(Some("1"), Some("2"), None, None), &facts()));
        assert!(!may_write(&profile(Some("3"), None, None, None), &facts()));
        assert!(!may_write(
            &profile(Some("0"), Some("0"), Some("0"), Some("0")),
            &facts()
        ));
    }

    #[test]
    fn a_profile_that_already_says_what_models_dev_says_stays_writable() {
        assert!(may_write(
            &profile(Some("3"), Some("15"), Some("0.3"), Some("3.75")),
            &facts()
        ));
    }

    #[test]
    fn the_rule_reads_prices_and_nothing_else() {
        let mut row = profile(None, None, None, None);
        row.context_window = 1;
        row.capability_overrides = Some(r#"{"supports_fast":true}"#.into());
        assert!(may_write(&row, &facts()));
    }

    #[test]
    fn a_provider_row_without_a_catalog_id_is_identified_from_its_address() {
        let row = provider::Model {
            id: "p".into(),
            name: "Anthropic".into(),
            provider_type: ProviderType::Anthropic,
            base_url: "https://api.anthropic.com/v1".into(),
            is_enabled: SqlBool::TRUE,
            sort_order: 0,
            created_at: 0,
            updated_at: 0,
            api_format: ApiFormat::ChatCompletions,
            catalog_id: None,
            credential_kind: CredentialKind::ApiKey,
            transport_profile: TransportProfile::Standard,
            icon: None,
            codex_request_shape: SqlBool::FALSE,
            local_backend: None,
            capability_domain: crate::provider::CapabilityDomain::Chat,
            config_json: None,
        };
        assert_eq!(catalog_of(&row).as_deref(), Some("anthropic"));
    }

    async fn seed_unpriced_claude(db: &Db) {
        let prov = provider::Model {
            id: "p".into(),
            name: "Anthropic".into(),
            provider_type: ProviderType::Anthropic,
            base_url: "https://api.anthropic.com/v1".into(),
            is_enabled: SqlBool::TRUE,
            sort_order: 0,
            created_at: 0,
            updated_at: 0,
            api_format: ApiFormat::ChatCompletions,
            catalog_id: Some("anthropic".into()),
            credential_kind: CredentialKind::ApiKey,
            transport_profile: TransportProfile::Standard,
            icon: None,
            codex_request_shape: SqlBool::FALSE,
            local_backend: None,
            capability_domain: crate::provider::CapabilityDomain::Chat,
            config_json: None,
        };
        let prof = profile(None, None, None, None);
        let cfg = model_config::Model {
            id: "c".into(),
            provider_id: "p".into(),
            model_id: "claude-sonnet-4".into(),
            profile_id: "profile".into(),
            overrides_pricing: SqlBool::FALSE,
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
            is_enabled: SqlBool::TRUE,
            priority: 0,
            capability_overrides: None,
        };
        db.write(async |tx| {
            ops::provider::create(tx, prov).await?;
            ops::model_profile::insert(tx, prof).await?;
            ops::model_config::upsert(tx, cfg).await?;
            Ok::<(), sea_orm::DbErr>(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn auto_sync_makes_zero_requests_by_default_and_when_disabled() {
        let db = sea_test_db().await;
        seed_unpriced_claude(&db).await;
        let catalog = ModelsDevCatalog::new();
        let transport = CountingTransport::new(DOCUMENT);

        // Default (preference unset): consent-first => zero network requests.
        assert!(!is_auto_sync_enabled(&db).await.unwrap());
        let report = sync_auto_with_transport(&db, &catalog, &transport, true).await.unwrap();
        assert_eq!(report, SyncReport::default());
        assert_eq!(transport.calls(), 0);
        assert!(catalog.current().is_none());
        assert_eq!(last_sync_at(&db).await.unwrap(), None);

        // Explicitly disabled: still zero network requests.
        set_auto_sync_enabled(&db, false).await.unwrap();
        let report = sync_auto_with_transport(&db, &catalog, &transport, true).await.unwrap();
        assert_eq!(report, SyncReport::default());
        assert_eq!(transport.calls(), 0);

        // Enabling opts in: makes 1 request and fills the unpriced profile.
        set_auto_sync_enabled(&db, true).await.unwrap();
        let report = sync_auto_with_transport(&db, &catalog, &transport, true).await.unwrap();
        assert_eq!(transport.calls(), 1);
        assert_eq!(report.filled, 1);
        assert!(last_sync_at(&db).await.unwrap().is_some());
        let saved = ops::model_profile::get(&db, "profile").await.unwrap().unwrap();
        assert_eq!(saved.input_price, price_of("3"));
        assert_eq!(saved.pricing_source, Some(model_profile::PricingSource::ModelsDev));
    }

    #[tokio::test]
    async fn manual_sync_works_even_when_auto_sync_is_disabled() {
        let db = sea_test_db().await;
        seed_unpriced_claude(&db).await;
        let catalog = ModelsDevCatalog::new();
        let transport = CountingTransport::new(DOCUMENT);

        assert!(!is_auto_sync_enabled(&db).await.unwrap());
        let result = sync_manual_with_transport(&db, &catalog, &transport, true)
            .await
            .unwrap();
        assert_eq!(transport.calls(), 1);
        assert_eq!(result.report.filled, 1);
        assert!(last_sync_at(&db).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn fill_for_config_is_silent_noop_when_auto_sync_is_off() {
        let db = sea_test_db().await;
        seed_unpriced_claude(&db).await;
        let catalog = ModelsDevCatalog::new();
        catalog.store_for_tests(snapshot(DOCUMENT));

        // Even with a snapshot already in memory (e.g. from an earlier on-demand
        // fetch), saving another model does not silently fill prices while auto-sync is off.
        fill_for_config(&db, &catalog, "p", "claude-sonnet-4").await;
        let saved = ops::model_profile::get(&db, "profile").await.unwrap().unwrap();
        assert_eq!(saved.input_price, None);

        // Once auto-sync is opted in, post-save fill runs as expected.
        set_auto_sync_enabled(&db, true).await.unwrap();
        fill_for_config(&db, &catalog, "p", "claude-sonnet-4").await;
        let saved = ops::model_profile::get(&db, "profile").await.unwrap().unwrap();
        assert_eq!(saved.input_price, price_of("3"));
        assert_eq!(saved.pricing_source, Some(model_profile::PricingSource::ModelsDev));
    }

    #[test]
    fn derives_capabilities_across_all_major_model_families() {
        let doc = r#"{
            "anthropic": {
                "models": {
                    "claude-opus-5-5": {
                        "id": "claude-opus-5-5",
                        "canonical_model_id": "anthropic/claude-opus-5-5",
                        "reasoning": true,
                        "reasoning_options": [{"type": "effort", "values": ["low", "medium", "high", "xhigh", "max"]}],
                        "tool_call": true,
                        "temperature": false,
                        "modalities": {"input": ["text", "image", "pdf"], "output": ["text"]},
                        "limit": {"context": 1000000, "output": 128000},
                        "experimental": {"modes": {"fast": {"provider": {"body": {"speed": "fast"}}}}}
                    },
                    "claude-opus-5": {
                        "id": "claude-opus-5",
                        "canonical_model_id": "anthropic/claude-opus-5",
                        "reasoning": true,
                        "reasoning_options": [{"type": "toggle"}, {"type": "effort", "values": ["low", "medium", "high", "xhigh", "max"]}],
                        "tool_call": true,
                        "temperature": false,
                        "modalities": {"input": ["text", "image", "pdf"], "output": ["text"]},
                        "experimental": {"modes": {"fast": {"provider": {"body": {"speed": "fast"}, "headers": {"anthropic-beta": "fast-mode-2026-02-01", "Authorization": "Bearer must-strip"}}}}}
                    },
                    "claude-opus-4-5": {
                        "id": "claude-opus-4-5",
                        "canonical_model_id": "anthropic/claude-opus-4-5",
                        "reasoning": true,
                        "reasoning_options": [{"type": "toggle"}, {"type": "effort", "values": ["low", "medium", "high"]}, {"type": "budget_tokens", "min": 1024}],
                        "tool_call": true,
                        "temperature": true,
                        "modalities": {"input": ["text", "image", "pdf"], "output": ["text"]}
                    },
                    "claude-haiku-4-5": {
                        "id": "claude-haiku-4-5",
                        "reasoning": true,
                        "reasoning_options": [{"type": "toggle"}, {"type": "budget_tokens", "min": 1024}],
                        "tool_call": true,
                        "temperature": true,
                        "modalities": {"input": ["text", "image"], "output": ["text"]}
                    }
                }
            },
            "openai": {
                "models": {
                    "gpt-5.4": {
                        "id": "gpt-5.4",
                        "reasoning": true,
                        "reasoning_options": [{"type": "effort", "values": ["none", "low", "medium", "high", "xhigh"]}],
                        "tool_call": true,
                        "temperature": true,
                        "modalities": {"input": ["text", "image", "pdf"], "output": ["text"]},
                        "experimental": {"modes": {"fast": {"provider": {"body": {"service_tier": "priority"}}}}}
                    },
                    "gpt-4o": {
                        "id": "gpt-4o",
                        "reasoning": false,
                        "tool_call": true,
                        "temperature": true,
                        "modalities": {"input": ["text", "image"], "output": ["text"]}
                    }
                }
            },
            "google": {
                "models": {
                    "gemini-2.5-flash": {
                        "id": "gemini-2.5-flash",
                        "reasoning": true,
                        "reasoning_options": [{"type": "toggle"}, {"type": "budget_tokens", "min": 0, "max": 24576}],
                        "tool_call": true,
                        "temperature": true,
                        "modalities": {"input": ["text", "image", "audio", "video", "pdf"], "output": ["text"]}
                    },
                    "gemini-2.5-pro": {
                        "id": "gemini-2.5-pro",
                        "reasoning": true,
                        "reasoning_options": [{"type": "budget_tokens", "min": 128, "max": 32768}],
                        "tool_call": true,
                        "temperature": true,
                        "modalities": {"input": ["text", "image", "audio", "video", "pdf"], "output": ["text"]}
                    },
                    "gemini-3-flash-preview": {
                        "id": "gemini-3-flash-preview",
                        "reasoning": true,
                        "reasoning_options": [{"type": "effort", "values": ["minimal", "low", "medium", "high"]}],
                        "tool_call": true,
                        "temperature": true,
                        "modalities": {"input": ["text", "image", "video", "audio", "pdf"], "output": ["text"]}
                    }
                }
            },
            "deepseek": {
                "models": {
                    "deepseek-v4-flash": {
                        "id": "deepseek-v4-flash",
                        "canonical_model_id": "deepseek/deepseek-v4.1-flash-1017",
                        "reasoning": true,
                        "reasoning_options": [{"type": "toggle"}, {"type": "effort", "values": ["low", "high", "max"]}],
                        "tool_call": true,
                        "temperature": true,
                        "modalities": {"input": ["text", "image"], "output": ["text"]},
                        "interleaved": {"field": "reasoning_content"}
                    }
                }
            },
            "xai": {
                "models": {
                    "grok-4.20-0309-non-reasoning": {
                        "id": "grok-4.20-0309-non-reasoning",
                        "reasoning": false,
                        "tool_call": true,
                        "temperature": true,
                        "modalities": {"input": ["text", "image"], "output": ["text"]}
                    },
                    "grok-4.20-0309-reasoning": {
                        "id": "grok-4.20-0309-reasoning",
                        "reasoning": true,
                        "reasoning_options": [],
                        "tool_call": true,
                        "temperature": true,
                        "modalities": {"input": ["text", "image"], "output": ["text"]}
                    },
                    "grok-4.6": {
                        "id": "grok-4.6",
                        "reasoning": true,
                        "reasoning_options": [{"type": "effort", "values": ["low", "medium", "high", "xhigh"]}],
                        "tool_call": true,
                        "temperature": true,
                        "modalities": {"input": ["text", "image", "pdf"], "output": ["text"]}
                    }
                }
            }
        }"#;
        let snap = snapshot(doc);

        // Claude Opus 5.5: AlwaysOn, no thinking off, no temperature, fast WITHOUT beta header.
        let opus55 = snap
            .facts_any("anthropic", "https://api.anthropic.com", "claude-opus-5-5")
            .unwrap()
            .derived_capabilities
            .as_ref()
            .unwrap();
        assert_eq!(opus55.supports_thinking, OverrideField::Set(true));
        assert_eq!(opus55.thinking_style, OverrideField::Set(ThinkingStyle::AlwaysOn));
        assert_eq!(opus55.supports_thinking_off, OverrideField::Set(false));
        assert_eq!(opus55.supports_temperature, OverrideField::Set(false));
        assert_eq!(opus55.supports_top_p, OverrideField::Set(false));
        assert_eq!(opus55.supports_fast, OverrideField::Set(true));
        assert_eq!(opus55.fast_mode_headers, OverrideField::Set(BTreeMap::new()));
        assert_eq!(
            opus55.supported_efforts,
            OverrideField::Set(vec![
                CapabilityEffort::Low,
                CapabilityEffort::Medium,
                CapabilityEffort::High,
                CapabilityEffort::Xhigh,
                CapabilityEffort::Max,
            ])
        );

        // Claude Opus 5: Adaptive, thinking off allowed, fast WITH safe beta header (auth stripped).
        let opus5 = snap
            .facts_any("anthropic", "https://api.anthropic.com", "claude-opus-5")
            .unwrap()
            .derived_capabilities
            .as_ref()
            .unwrap();
        assert_eq!(opus5.thinking_style, OverrideField::Set(ThinkingStyle::Adaptive));
        assert_eq!(opus5.supports_thinking_off, OverrideField::Set(true));
        assert_eq!(
            opus5.fast_mode_headers,
            OverrideField::Set(BTreeMap::from([(
                "anthropic-beta".to_owned(),
                "fast-mode-2026-02-01".to_owned()
            )]))
        );

        // Claude Opus 4.5 (both budget_tokens & effort): Budget + efforts preserved.
        let opus45 = snap
            .facts_any("anthropic", "https://api.anthropic.com", "claude-opus-4-5")
            .unwrap()
            .derived_capabilities
            .as_ref()
            .unwrap();
        assert_eq!(opus45.thinking_style, OverrideField::Set(ThinkingStyle::Budget));
        assert_eq!(opus45.supports_thinking_off, OverrideField::Set(true));
        assert_eq!(
            opus45.supported_efforts,
            OverrideField::Set(vec![
                CapabilityEffort::Low,
                CapabilityEffort::Medium,
                CapabilityEffort::High,
            ])
        );

        // Claude Haiku 4.5 (budget only): Budget, empty efforts, image-only (no PDF).
        let haiku45 = snap
            .facts_any("anthropic", "https://api.anthropic.com", "claude-haiku-4-5")
            .unwrap()
            .derived_capabilities
            .as_ref()
            .unwrap();
        assert_eq!(haiku45.thinking_style, OverrideField::Set(ThinkingStyle::Budget));
        assert_eq!(haiku45.supported_efforts, OverrideField::Set(vec![]));
        assert!(
            !haiku45
                .readable_mime_types
                .as_option()
                .unwrap()
                .contains(&ReadableMime::ApplicationPdf)
        );

        // OpenAI GPT-5.4: "none" in effort values => supports_thinking_off=true, filtered out of efforts.
        let gpt54 = snap
            .facts_any("openai", "https://api.openai.com", "gpt-5.4")
            .unwrap()
            .derived_capabilities
            .as_ref()
            .unwrap();
        assert_eq!(gpt54.thinking_style, OverrideField::Set(ThinkingStyle::EffortOnly));
        assert_eq!(gpt54.supports_thinking_off, OverrideField::Set(true));
        assert_eq!(
            gpt54.supported_efforts,
            OverrideField::Set(vec![
                CapabilityEffort::Low,
                CapabilityEffort::Medium,
                CapabilityEffort::High,
                CapabilityEffort::Xhigh,
            ])
        );
        assert_eq!(gpt54.supports_fast, OverrideField::Set(true));

        // OpenAI GPT-4o: non-reasoning.
        let gpt4o = snap
            .facts_any("openai", "https://api.openai.com", "gpt-4o")
            .unwrap()
            .derived_capabilities
            .as_ref()
            .unwrap();
        assert_eq!(gpt4o.supports_thinking, OverrideField::Set(false));
        assert_eq!(gpt4o.thinking_style, OverrideField::Set(ThinkingStyle::None));

        // Google Gemini 2.5 Flash vs Pro vs Gemini 3.
        let g25f = snap
            .facts_any(
                "google",
                "https://generativelanguage.googleapis.com",
                "gemini-2.5-flash",
            )
            .unwrap()
            .derived_capabilities
            .as_ref()
            .unwrap();
        assert_eq!(g25f.thinking_style, OverrideField::Set(ThinkingStyle::Budget));
        assert_eq!(g25f.supports_thinking_off, OverrideField::Set(true));
        assert_eq!(g25f.readable_mime_types, OverrideField::Set(ReadableMime::ALL.to_vec()));

        let g25p = snap
            .facts_any("google", "https://generativelanguage.googleapis.com", "gemini-2.5-pro")
            .unwrap()
            .derived_capabilities
            .as_ref()
            .unwrap();
        assert_eq!(g25p.thinking_style, OverrideField::Set(ThinkingStyle::Budget));
        assert_eq!(g25p.supports_thinking_off, OverrideField::Set(false));

        let g3f = snap
            .facts_any(
                "google",
                "https://generativelanguage.googleapis.com",
                "gemini-3-flash-preview",
            )
            .unwrap()
            .derived_capabilities
            .as_ref()
            .unwrap();
        assert_eq!(g3f.thinking_style, OverrideField::Set(ThinkingStyle::EffortOnly));
        assert_eq!(g3f.supports_thinking_off, OverrideField::Set(false));
        assert_eq!(
            g3f.supported_efforts,
            OverrideField::Set(vec![
                CapabilityEffort::Minimal,
                CapabilityEffort::Low,
                CapabilityEffort::Medium,
                CapabilityEffort::High,
            ])
        );

        // DeepSeek V4 Flash: ToggleOff + interleaved reasoning_content.
        let ds = snap
            .facts_any("deepseek", "https://api.deepseek.com", "deepseek-v4-flash")
            .unwrap()
            .derived_capabilities
            .as_ref()
            .unwrap();
        assert_eq!(ds.thinking_style, OverrideField::Set(ThinkingStyle::ToggleOff));
        assert_eq!(ds.supports_thinking_off, OverrideField::Set(true));
        assert_eq!(
            ds.interleaved_reasoning_field,
            OverrideField::Set(Some(InterleavedReasoningField::ReasoningContent))
        );

        // xAI Grok variants.
        let grok_nr = snap
            .facts_any("xai", "https://api.x.ai", "grok-4.20-0309-non-reasoning")
            .unwrap()
            .derived_capabilities
            .as_ref()
            .unwrap();
        assert_eq!(grok_nr.supports_thinking, OverrideField::Set(false));
        assert_eq!(grok_nr.thinking_style, OverrideField::Set(ThinkingStyle::None));

        let grok_r = snap
            .facts_any("xai", "https://api.x.ai", "grok-4.20-0309-reasoning")
            .unwrap()
            .derived_capabilities
            .as_ref()
            .unwrap();
        assert_eq!(grok_r.supports_thinking, OverrideField::Set(true));
        assert_eq!(grok_r.thinking_style, OverrideField::Set(ThinkingStyle::EffortOnly));
        assert_eq!(grok_r.supports_thinking_off, OverrideField::Set(false));

        let grok46 = snap
            .facts_any("xai", "https://api.x.ai", "grok-4.6")
            .unwrap()
            .derived_capabilities
            .as_ref()
            .unwrap();
        assert_eq!(grok46.thinking_style, OverrideField::Set(ThinkingStyle::EffortOnly));
        assert_eq!(grok46.supports_thinking_off, OverrideField::Set(false));
    }
}
