//! Writing models.dev prices onto `model_profiles`, plus batch diff preview and
//! version-guarded selective apply.
//!
//! The decision and the write have to see the same row, so they share the
//! caller's transaction: a save landing between "this profile has no prices"
//! and the update would otherwise be overwritten. The rules about *which* row
//! may be written silently live in [`crate::provider::models_dev`], beside the
//! document they were read from.

use std::collections::{HashMap, HashSet};

use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder};
use tracing::warn;

use crate::agent::pricing::{PriceTier, parse_tiers};
use crate::db::entity::model_profile::PricingSource;
use crate::db::entity::{model_config, model_profile, provider};
use crate::db::sea::cap::sealed::Access;
use crate::db::sea::cap::{Snapshot, WriteTx};
use crate::db::sea::ops;
use crate::decimal::Decimal;
use crate::provider::CapabilityDomain;
use crate::provider::models_dev::{ModelFacts, ModelsDevSnapshot, SyncReport, catalog_of, may_write};
use crate::util::now_ms;

/// Where a row's current pricing came from, shown per row in batch preview.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PricingSourceStatus {
    /// All four base rates on the profile are NULL.
    Unpriced,
    /// Priced manually by the user (or legacy pre-m0028 row that differs from models.dev).
    Manual,
    /// Previously written by models.dev (or legacy pre-m0028 row matching models.dev).
    ModelsDev,
    /// `model_configs.overrides_pricing` is enabled (relay / per-provider custom rates).
    RelayOverride,
}

/// Whether models.dev had a pricing match for this config's provider and model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BatchMatchStatus {
    Matched,
    UnmatchedProvider,
    UnmatchedModel,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BatchPricingValues {
    pub input_price: Option<Decimal>,
    pub output_price: Option<Decimal>,
    pub cache_read_price: Option<Decimal>,
    pub cache_write_price: Option<Decimal>,
    pub pricing_tiers: Vec<PriceTier>,
}

impl BatchPricingValues {
    fn from_facts(facts: &ModelFacts) -> Self {
        Self {
            input_price: facts.input_price.clone(),
            output_price: facts.output_price.clone(),
            cache_read_price: facts.cache_read_price.clone(),
            cache_write_price: facts.cache_write_price.clone(),
            pricing_tiers: facts.pricing_tiers.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct BatchPricePreviewItem {
    pub config_id: String,
    pub provider_id: String,
    pub provider_name: String,
    pub model_id: String,
    pub profile_id: String,
    pub profile_name: String,
    pub profile_model_count: i64,
    pub profile_updated_at: i64,
    pub config_updated_at: i64,
    pub source_status: PricingSourceStatus,
    pub match_status: BatchMatchStatus,
    pub models_dev_provider_id: Option<String>,
    pub models_dev_model_id: Option<String>,
    pub current_pricing: BatchPricingValues,
    pub proposed_pricing: Option<BatchPricingValues>,
    pub has_diff: bool,
    pub can_apply: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchPriceApplyItem {
    pub config_id: String,
    pub profile_id: String,
    pub expected_profile_updated_at: i64,
    pub expected_config_updated_at: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BatchPriceApplyReport {
    pub applied_profiles: usize,
    pub applied_configs: usize,
}

#[derive(Debug, thiserror::Error)]
pub enum BatchPreviewError {
    #[error("invalid pricing tiers: {0}")]
    InvalidTiers(String),
    #[error(transparent)]
    Database(#[from] sea_orm::DbErr),
}

#[derive(Debug, thiserror::Error)]
pub enum BatchApplyError {
    #[error("no models were selected")]
    EmptySelection,
    #[error("duplicate model config `{0}` in selection")]
    DuplicateConfig(String),
    #[error("stale preview: {0}")]
    Stale(String),
    #[error("relay pricing override cannot be batch-overwritten for `{0}`")]
    RelayOverride(String),
    #[error("conflicting models.dev prices selected for shared profile `{0}`")]
    ProfileConflict(String),
    #[error("no models.dev pricing match for `{0}`")]
    Unmatched(String),
    #[error("invalid pricing tiers: {0}")]
    InvalidTiers(String),
    #[error(transparent)]
    Database(#[from] sea_orm::DbErr),
}

fn classify_source(
    config: &model_config::Model,
    profile: &model_profile::Model,
    candidate: Option<&ModelFacts>,
) -> PricingSourceStatus {
    if config.overrides_pricing.get() {
        return PricingSourceStatus::RelayOverride;
    }
    let all_null = profile.input_price.is_none()
        && profile.output_price.is_none()
        && profile.cache_read_price.is_none()
        && profile.cache_write_price.is_none();
    if all_null {
        return PricingSourceStatus::Unpriced;
    }
    match profile.pricing_source {
        Some(PricingSource::ModelsDev) => PricingSourceStatus::ModelsDev,
        Some(PricingSource::Manual) => PricingSourceStatus::Manual,
        None => {
            // Legacy pre-m0026 priced row: only attribute to models.dev if its
            // four base rates still exactly match today's candidate.
            let matches_candidate = candidate.is_some_and(|facts| {
                profile.input_price == facts.input_price
                    && profile.output_price == facts.output_price
                    && profile.cache_read_price == facts.cache_read_price
                    && profile.cache_write_price == facts.cache_write_price
            });
            if matches_candidate {
                PricingSourceStatus::ModelsDev
            } else {
                PricingSourceStatus::Manual
            }
        }
    }
}

/// Read-only batch diff preview across configured chat models (optionally
/// filtered to one provider). Writes nothing to the database.
pub async fn preview_batch(
    db: &impl Snapshot,
    snapshot: &ModelsDevSnapshot,
    provider_filter: Option<&str>,
) -> Result<Vec<BatchPricePreviewItem>, BatchPreviewError> {
    let conn = db.conn()?;
    let providers = provider::Entity::find()
        .order_by_asc(provider::Column::SortOrder)
        .order_by_asc(provider::Column::Name)
        .all(conn)
        .await?;
    let provider_by_id: HashMap<&str, &provider::Model> = providers.iter().map(|row| (row.id.as_str(), row)).collect();

    let profiles = model_profile::Entity::find().all(conn).await?;
    let profile_by_id: HashMap<&str, &model_profile::Model> =
        profiles.iter().map(|row| (row.id.as_str(), row)).collect();

    let configs = model_config::Entity::find()
        .order_by_asc(model_config::Column::ProviderId)
        .order_by_asc(model_config::Column::ModelId)
        .all(conn)
        .await?;

    let mut profile_counts: HashMap<&str, i64> = HashMap::new();
    for config in &configs {
        *profile_counts.entry(config.profile_id.as_str()).or_default() += 1;
    }

    let mut items = Vec::new();
    for config in &configs {
        if let Some(filter) = provider_filter
            && config.provider_id != filter
        {
            continue;
        }
        let Some(provider_row) = provider_by_id.get(config.provider_id.as_str()).copied() else {
            continue;
        };
        let Some(profile) = profile_by_id.get(config.profile_id.as_str()).copied() else {
            continue;
        };
        if profile.capability_domain != CapabilityDomain::Chat {
            continue;
        }

        let current_tiers = parse_tiers(if config.overrides_pricing.get() {
            config.pricing_tiers.as_deref()
        } else {
            profile.pricing_tiers.as_deref()
        })
        .map_err(|error| BatchPreviewError::InvalidTiers(error.to_string()))?;

        let current_pricing = if config.overrides_pricing.get() {
            BatchPricingValues {
                input_price: config.input_price.clone(),
                output_price: config.output_price.clone(),
                cache_read_price: config.cache_read_price.clone(),
                cache_write_price: config.cache_write_price.clone(),
                pricing_tiers: current_tiers,
            }
        } else {
            BatchPricingValues {
                input_price: profile.input_price.clone(),
                output_price: profile.output_price.clone(),
                cache_read_price: profile.cache_read_price.clone(),
                cache_write_price: profile.cache_write_price.clone(),
                pricing_tiers: current_tiers,
            }
        };

        let (match_status, candidate) = match catalog_of(provider_row) {
            None => (BatchMatchStatus::UnmatchedProvider, None),
            Some(catalog_id) => match snapshot.facts(&catalog_id, &provider_row.base_url, &config.model_id) {
                Some(facts) => (BatchMatchStatus::Matched, Some(facts)),
                None => (BatchMatchStatus::UnmatchedModel, None),
            },
        };

        let source_status = classify_source(config, profile, candidate);
        let proposed_pricing = candidate.map(BatchPricingValues::from_facts);
        let has_diff = proposed_pricing
            .as_ref()
            .is_some_and(|proposed| *proposed != current_pricing);
        let can_apply = match_status == BatchMatchStatus::Matched
            && source_status != PricingSourceStatus::RelayOverride
            && has_diff;

        items.push(BatchPricePreviewItem {
            config_id: config.id.clone(),
            provider_id: provider_row.id.clone(),
            provider_name: provider_row.name.clone(),
            model_id: config.model_id.clone(),
            profile_id: profile.id.clone(),
            profile_name: profile.name.clone(),
            profile_model_count: profile_counts.get(profile.id.as_str()).copied().unwrap_or(1),
            profile_updated_at: profile.updated_at,
            config_updated_at: config.updated_at,
            source_status,
            match_status,
            models_dev_provider_id: candidate.map(|f| f.provider_id.clone()),
            models_dev_model_id: candidate.map(|f| f.model_id.clone()),
            current_pricing,
            proposed_pricing,
            has_diff,
            can_apply,
        });
    }

    Ok(items)
}

/// Applies explicitly selected rows from a verified preview snapshot in one
/// atomic transaction. Unselected rows are never touched.
pub async fn apply_batch(
    tx: &WriteTx,
    snapshot: &ModelsDevSnapshot,
    items: &[BatchPriceApplyItem],
) -> Result<BatchPriceApplyReport, BatchApplyError> {
    if items.is_empty() {
        return Err(BatchApplyError::EmptySelection);
    }

    let mut seen_configs: HashSet<&str> = HashSet::with_capacity(items.len());
    // Deduplicate writes per profile while asserting that multiple configs
    // pointing at the same profile agree on the candidate pricing.
    let mut writes_by_profile: HashMap<String, (model_profile::Model, ModelFacts)> = HashMap::new();

    for item in items {
        if !seen_configs.insert(item.config_id.as_str()) {
            return Err(BatchApplyError::DuplicateConfig(item.config_id.clone()));
        }

        let config = model_config::Entity::find_by_id(&item.config_id)
            .one(tx.conn()?)
            .await?
            .ok_or_else(|| BatchApplyError::Stale(format!("model config `{}` no longer exists", item.config_id)))?;
        if config.profile_id != item.profile_id || config.updated_at != item.expected_config_updated_at {
            return Err(BatchApplyError::Stale(format!(
                "model config `{}` changed since preview",
                config.model_id
            )));
        }
        if config.overrides_pricing.get() {
            return Err(BatchApplyError::RelayOverride(config.model_id));
        }

        let profile = model_profile::Entity::find_by_id(&config.profile_id)
            .one(tx.conn()?)
            .await?
            .ok_or_else(|| BatchApplyError::Stale(format!("profile `{}` no longer exists", config.profile_id)))?;
        if profile.updated_at != item.expected_profile_updated_at {
            return Err(BatchApplyError::Stale(format!(
                "profile `{}` changed since preview",
                profile.name
            )));
        }

        let provider_row = provider::Entity::find_by_id(&config.provider_id)
            .one(tx.conn()?)
            .await?
            .ok_or_else(|| BatchApplyError::Stale(format!("provider `{}` no longer exists", config.provider_id)))?;
        let Some(catalog_id) = catalog_of(&provider_row) else {
            return Err(BatchApplyError::Unmatched(config.model_id));
        };
        let Some(facts) = snapshot.facts(&catalog_id, &provider_row.base_url, &config.model_id) else {
            return Err(BatchApplyError::Unmatched(config.model_id));
        };

        if let Some((_, existing_facts)) = writes_by_profile.get(&profile.id) {
            if !existing_facts.same_pricing(facts) {
                return Err(BatchApplyError::ProfileConflict(profile.name));
            }
        } else {
            writes_by_profile.insert(profile.id.clone(), (profile, facts.clone()));
        }
    }

    let applied_profiles = writes_by_profile.len();
    for (_, (profile, facts)) in writes_by_profile {
        write_prices_with_tiers(tx, &profile, &facts).await?;
    }

    Ok(BatchPriceApplyReport {
        applied_profiles,
        applied_configs: items.len(),
    })
}

/// Every profile the snapshot can price automatically.
///
/// A profile reached through two providers that disagree is skipped rather
/// than resolved: the same model on a vendor's API and on a reseller can carry
/// different rates, and choosing one would bill against a number nobody set.
pub async fn apply(tx: &WriteTx, snapshot: &ModelsDevSnapshot) -> Result<SyncReport, sea_orm::DbErr> {
    let providers = provider::Entity::find().all(tx.conn()?).await?;
    let by_id: HashMap<&str, &provider::Model> = providers.iter().map(|row| (row.id.as_str(), row)).collect();
    let configs = model_config::Entity::find().all(tx.conn()?).await?;
    let profiles = model_profile::Entity::find().all(tx.conn()?).await?;

    let mut per_profile: HashMap<&str, Vec<&model_config::Model>> = HashMap::new();
    for config in &configs {
        per_profile.entry(config.profile_id.as_str()).or_default().push(config);
    }

    let mut report = SyncReport::default();
    for profile in &profiles {
        let Some(configs) = per_profile.get(profile.id.as_str()) else {
            continue;
        };
        let mut agreed: Option<&ModelFacts> = None;
        let mut ambiguous = false;
        for config in configs {
            if config.overrides_pricing.get() {
                continue;
            }
            let Some(row) = by_id.get(config.provider_id.as_str()) else {
                continue;
            };
            let Some(catalog_id) = catalog_of(row) else {
                continue;
            };
            let Some(facts) = snapshot.facts(&catalog_id, &row.base_url, &config.model_id) else {
                continue;
            };
            match agreed {
                None => agreed = Some(facts),
                Some(existing) if existing.same_base_prices(facts) => {}
                Some(_) => {
                    ambiguous = true;
                    break;
                }
            }
        }

        if ambiguous {
            warn!(
                profile = %profile.name,
                "models.dev prices disagree across the providers reaching this profile; left alone"
            );
            report.ambiguous += 1;
            continue;
        }
        let Some(facts) = agreed else {
            report.unmatched += 1;
            continue;
        };
        if !may_write(profile, facts) {
            report.kept += 1;
            continue;
        }
        write_prices(tx, profile, facts).await?;
        report.filled += 1;
    }
    Ok(report)
}

/// One model, right after its configuration was saved.
///
/// `Ok(false)` when nothing was written — the provider is not one models.dev
/// describes, the model is not in the snapshot, the row overrides pricing, or
/// the profile already carries prices. That is the ordinary outcome, not a
/// failure.
pub async fn fill_one(
    tx: &WriteTx,
    snapshot: &ModelsDevSnapshot,
    provider_id: &str,
    model_id: &str,
) -> Result<bool, sea_orm::DbErr> {
    let Some(provider_row) = provider::Entity::find_by_id(provider_id).one(tx.conn()?).await? else {
        return Ok(false);
    };
    let Some(config) = model_config::Entity::find()
        .filter(model_config::Column::ProviderId.eq(provider_id))
        .filter(model_config::Column::ModelId.eq(model_id))
        .one(tx.conn()?)
        .await?
    else {
        return Ok(false);
    };
    if config.overrides_pricing.get() {
        return Ok(false);
    }
    let Some(catalog_id) = catalog_of(&provider_row) else {
        return Ok(false);
    };
    let Some(facts) = snapshot.facts(&catalog_id, &provider_row.base_url, model_id) else {
        return Ok(false);
    };
    let Some(profile) = model_profile::Entity::find_by_id(&config.profile_id)
        .one(tx.conn()?)
        .await?
    else {
        return Ok(false);
    };
    if !may_write(&profile, facts) {
        return Ok(false);
    }
    write_prices(tx, &profile, facts).await?;
    Ok(true)
}

/// Every column but the four rates + `pricing_source`, written back verbatim.
async fn write_prices(tx: &WriteTx, profile: &model_profile::Model, facts: &ModelFacts) -> Result<(), sea_orm::DbErr> {
    let changeset = model_profile::ModelProfileChangeset {
        name: profile.name.clone(),
        capability_domain: profile.capability_domain,
        context_window: profile.context_window,
        compact_threshold: profile.compact_threshold,
        max_output_tokens: profile.max_output_tokens,
        input_price: facts.input_price.clone(),
        output_price: facts.output_price.clone(),
        cache_read_price: facts.cache_read_price.clone(),
        cache_write_price: facts.cache_write_price.clone(),
        cache_write_1h_price: profile.cache_write_1h_price.clone(),
        cache_ttl: profile.cache_ttl,
        pricing_tiers: profile.pricing_tiers.clone(),
        capability_overrides: profile.capability_overrides.clone(),
        pricing_source: Some(PricingSource::ModelsDev),
        updated_at: now_ms(),
    };
    ops::model_profile::update(tx, &profile.id, changeset).await?;
    Ok(())
}

/// Writes base rates and long-context tiers from an explicitly approved batch
/// preview row, tagging `pricing_source = ModelsDev`.
async fn write_prices_with_tiers(
    tx: &WriteTx,
    profile: &model_profile::Model,
    facts: &ModelFacts,
) -> Result<(), BatchApplyError> {
    let pricing_tiers = if facts.pricing_tiers.is_empty() {
        None
    } else {
        Some(
            serde_json::to_string(&facts.pricing_tiers)
                .map_err(|error| BatchApplyError::InvalidTiers(error.to_string()))?,
        )
    };
    let changeset = model_profile::ModelProfileChangeset {
        name: profile.name.clone(),
        capability_domain: profile.capability_domain,
        context_window: profile.context_window,
        compact_threshold: profile.compact_threshold,
        max_output_tokens: profile.max_output_tokens,
        input_price: facts.input_price.clone(),
        output_price: facts.output_price.clone(),
        cache_read_price: facts.cache_read_price.clone(),
        cache_write_price: facts.cache_write_price.clone(),
        cache_write_1h_price: profile.cache_write_1h_price.clone(),
        cache_ttl: profile.cache_ttl,
        pricing_tiers,
        capability_overrides: profile.capability_overrides.clone(),
        pricing_source: Some(PricingSource::ModelsDev),
        updated_at: now_ms(),
    };
    ops::model_profile::update(tx, &profile.id, changeset).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use sea_orm::{EntityTrait, IntoActiveModel};

    use crate::db::sea::cap::Db;
    use crate::db::sea::sea_test_db;
    use crate::db::types::SqlBool;
    use crate::provider::models_dev::{ModelFacts, ModelsDevSnapshot};
    use crate::provider::registry::{ApiFormat, CredentialKind, ProviderType, TransportProfile};

    use super::*;

    fn facts(input: &str, output: &str) -> ModelFacts {
        ModelFacts {
            provider_id: "anthropic".into(),
            model_id: "claude-sonnet-4".into(),
            name: Some("Claude Sonnet 4".into()),
            context_window: Some(200_000),
            max_output_tokens: Some(64_000),
            input_price: Some(input.parse().unwrap()),
            output_price: Some(output.parse().unwrap()),
            cache_read_price: None,
            cache_write_price: None,
            pricing_tiers: Vec::new(),
        }
    }

    fn snapshot(input: &str, output: &str) -> ModelsDevSnapshot {
        let mut models = HashMap::new();
        models.insert("claude-sonnet-4".to_owned(), facts(input, output));
        let mut providers = HashMap::new();
        providers.insert("anthropic".to_owned(), models);
        ModelsDevSnapshot::from_facts(providers)
    }

    fn provider_row(id: &str) -> provider::Model {
        provider::Model {
            id: id.to_owned(),
            name: "Anthropic".into(),
            provider_type: ProviderType::Anthropic,
            base_url: "https://api.anthropic.com/v1".to_owned(),
            is_enabled: SqlBool::TRUE,
            sort_order: 0,
            created_at: 0,
            updated_at: 0,
            api_format: ApiFormat::ChatCompletions,
            catalog_id: Some("anthropic".to_owned()),
            credential_kind: CredentialKind::ApiKey,
            transport_profile: TransportProfile::Standard,
            icon: None,
            codex_request_shape: SqlBool::FALSE,
            local_backend: None,
            capability_domain: crate::provider::CapabilityDomain::Chat,
            config_json: None,
        }
    }

    fn profile_row(id: &str, input: Option<&str>, output: Option<&str>) -> model_profile::Model {
        model_profile::Model {
            id: id.to_owned(),
            name: format!("profile {id}"),
            context_window: 200_000,
            compact_threshold: 150_000,
            max_output_tokens: None,
            input_price: input.map(|value| value.parse().unwrap()),
            output_price: output.map(|value| value.parse().unwrap()),
            cache_read_price: None,
            cache_write_price: None,
            cache_write_1h_price: None,
            cache_ttl: None,
            pricing_tiers: None,
            capability_overrides: None,
            created_at: 0,
            updated_at: 100,
            canonical_id: None,
            capability_domain: crate::provider::CapabilityDomain::Chat,
            family: None,
            icon: None,
            routing_policy: crate::provider::RoutingPolicy::StickyManual,
            is_archived: SqlBool::FALSE,
            pricing_source: None,
        }
    }

    fn config_row(id: &str, provider_id: &str, profile_id: &str) -> model_config::Model {
        model_config::Model {
            id: id.to_owned(),
            provider_id: provider_id.to_owned(),
            model_id: "claude-sonnet-4".to_owned(),
            profile_id: profile_id.to_owned(),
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
            updated_at: 200,
            protocol_override: None,
            is_enabled: SqlBool::TRUE,
            priority: 0,
            capability_overrides: None,
        }
    }

    async fn seed(
        db: &Db,
        providers: Vec<provider::Model>,
        profiles: Vec<model_profile::Model>,
        configs: Vec<model_config::Model>,
    ) {
        db.write(async |tx| {
            for row in providers {
                provider::Entity::insert(row.into_active_model())
                    .exec(tx.conn()?)
                    .await?;
            }
            for row in profiles {
                model_profile::Entity::insert(row.into_active_model())
                    .exec(tx.conn()?)
                    .await?;
            }
            for row in configs {
                model_config::Entity::insert(row.into_active_model())
                    .exec(tx.conn()?)
                    .await?;
            }
            Ok::<(), sea_orm::DbErr>(())
        })
        .await
        .unwrap();
    }

    async fn read_profile(db: &Db, id: &str) -> model_profile::Model {
        ops::model_profile::get(db, id).await.unwrap().unwrap()
    }

    #[tokio::test]
    async fn a_profile_nobody_priced_takes_the_published_rates() {
        let db = sea_test_db().await;
        seed(
            &db,
            vec![provider_row("p")],
            vec![profile_row("prof", None, None)],
            vec![config_row("c", "p", "prof")],
        )
        .await;

        let report = db
            .write(async |tx| apply(tx, &snapshot("3", "15")).await)
            .await
            .unwrap();
        assert_eq!(
            report,
            SyncReport {
                filled: 1,
                ..Default::default()
            }
        );

        let profile = read_profile(&db, "prof").await;
        assert_eq!(profile.input_price, Some("3".parse().unwrap()));
        assert_eq!(profile.output_price, Some("15".parse().unwrap()));
        assert_eq!(profile.pricing_source, Some(PricingSource::ModelsDev));
    }

    #[tokio::test]
    async fn a_profile_somebody_priced_keeps_what_it_says() {
        let db = sea_test_db().await;
        seed(
            &db,
            vec![provider_row("p")],
            vec![profile_row("prof", Some("1"), Some("2"))],
            vec![config_row("c", "p", "prof")],
        )
        .await;

        let report = db
            .write(async |tx| apply(tx, &snapshot("3", "15")).await)
            .await
            .unwrap();
        assert_eq!(
            report,
            SyncReport {
                kept: 1,
                ..Default::default()
            }
        );

        let profile = read_profile(&db, "prof").await;
        assert_eq!(profile.input_price, Some("1".parse().unwrap()));
        assert_eq!(profile.output_price, Some("2".parse().unwrap()));
    }

    #[tokio::test]
    async fn two_providers_that_disagree_leave_the_profile_alone() {
        let db = sea_test_db().await;
        let mut second = provider_row("p2");
        second.catalog_id = Some("google".to_owned());
        seed(
            &db,
            vec![provider_row("p"), second],
            vec![profile_row("prof", None, None)],
            vec![config_row("c1", "p", "prof"), config_row("c2", "p2", "prof")],
        )
        .await;

        let mut providers = HashMap::new();
        let mut anthropic = HashMap::new();
        anthropic.insert("claude-sonnet-4".to_owned(), facts("3", "15"));
        providers.insert("anthropic".to_owned(), anthropic);
        let mut google = HashMap::new();
        let mut g_facts = facts("4", "20");
        g_facts.provider_id = "google".into();
        google.insert("claude-sonnet-4".to_owned(), g_facts);
        providers.insert("google".to_owned(), google);
        let snapshot = ModelsDevSnapshot::from_facts(providers);

        let report = db.write(async |tx| apply(tx, &snapshot).await).await.unwrap();
        assert_eq!(
            report,
            SyncReport {
                ambiguous: 1,
                ..Default::default()
            }
        );
        assert_eq!(read_profile(&db, "prof").await.input_price, None);
    }

    #[tokio::test]
    async fn a_saved_model_is_filled_immediately() {
        let db = sea_test_db().await;
        seed(
            &db,
            vec![provider_row("p")],
            vec![profile_row("prof", None, None)],
            vec![config_row("c", "p", "prof")],
        )
        .await;

        let filled = db
            .write(async |tx| fill_one(tx, &snapshot("3", "15"), "p", "claude-sonnet-4").await)
            .await
            .unwrap();
        assert!(filled);
        assert_eq!(read_profile(&db, "prof").await.input_price, Some("3".parse().unwrap()));

        // A profile the person then priced is not touched again.
        db.write(async |tx| {
            ops::model_profile::update(
                tx,
                "prof",
                model_profile::ModelProfileChangeset {
                    name: "profile prof".into(),
                    capability_domain: crate::provider::CapabilityDomain::Chat,
                    context_window: 200_000,
                    compact_threshold: 150_000,
                    max_output_tokens: None,
                    input_price: Some("9".parse().unwrap()),
                    output_price: Some("9".parse().unwrap()),
                    cache_read_price: None,
                    cache_write_price: None,
                    cache_write_1h_price: None,
                    cache_ttl: None,
                    pricing_tiers: None,
                    capability_overrides: None,
                    pricing_source: Some(PricingSource::Manual),
                    updated_at: 1,
                },
            )
            .await
        })
        .await
        .unwrap();
        let filled = db
            .write(async |tx| fill_one(tx, &snapshot("3", "15"), "p", "claude-sonnet-4").await)
            .await
            .unwrap();
        assert!(!filled);
        assert_eq!(read_profile(&db, "prof").await.input_price, Some("9".parse().unwrap()));
    }

    #[tokio::test]
    async fn a_relay_the_catalog_cannot_identify_is_not_priced() {
        let db = sea_test_db().await;
        let mut relay = provider_row("relay");
        relay.catalog_id = None;
        relay.base_url = "https://relay.example.com/v1".to_owned();
        seed(
            &db,
            vec![relay],
            vec![profile_row("prof", None, None)],
            vec![config_row("c", "relay", "prof")],
        )
        .await;

        let report = db
            .write(async |tx| apply(tx, &snapshot("3", "15")).await)
            .await
            .unwrap();
        assert_eq!(
            report,
            SyncReport {
                unmatched: 1,
                ..Default::default()
            }
        );
        assert_eq!(read_profile(&db, "prof").await.input_price, None);
    }

    #[tokio::test]
    async fn batch_preview_classifies_all_four_source_statuses_without_writing() {
        let db = sea_test_db().await;
        let p_unpriced = profile_row("prof-unpriced", None, None);
        let mut p_manual = profile_row("prof-manual", Some("1"), Some("2"));
        p_manual.pricing_source = Some(PricingSource::Manual);
        let mut p_models_dev = profile_row("prof-mdev", Some("4"), Some("20"));
        p_models_dev.pricing_source = Some(PricingSource::ModelsDev);
        let p_relay_target = profile_row("prof-relay", Some("3"), Some("15"));

        let mut c_unpriced = config_row("c-unpriced", "p", "prof-unpriced");
        c_unpriced.model_id = "claude-sonnet-4".into();
        let mut c_manual = config_row("c-manual", "p", "prof-manual");
        c_manual.model_id = "claude-sonnet-4:manual".into();
        let mut c_mdev = config_row("c-mdev", "p", "prof-mdev");
        c_mdev.model_id = "claude-sonnet-4:mdev".into();
        let mut c_relay = config_row("c-relay", "p", "prof-relay");
        c_relay.model_id = "claude-sonnet-4:relay".into();
        c_relay.overrides_pricing = SqlBool::TRUE;
        c_relay.input_price = Some("9".parse().unwrap());
        c_relay.output_price = Some("9".parse().unwrap());

        seed(
            &db,
            vec![provider_row("p")],
            vec![p_unpriced, p_manual, p_models_dev, p_relay_target],
            vec![c_unpriced, c_manual, c_mdev, c_relay],
        )
        .await;

        let snap = snapshot("3", "15");
        let items = db.read(async |tx| preview_batch(tx, &snap, None).await).await.unwrap();
        assert_eq!(items.len(), 4);

        let by_id: HashMap<&str, &BatchPricePreviewItem> = items.iter().map(|i| (i.config_id.as_str(), i)).collect();
        assert_eq!(by_id["c-unpriced"].source_status, PricingSourceStatus::Unpriced);
        assert!(by_id["c-unpriced"].can_apply);
        assert!(by_id["c-unpriced"].has_diff);

        assert_eq!(by_id["c-manual"].source_status, PricingSourceStatus::Manual);
        assert!(by_id["c-manual"].can_apply);

        // Even though models.dev price changed from 4/20 to 3/15, pricing_source
        // accurately remembers this profile was previously written by models.dev!
        assert_eq!(by_id["c-mdev"].source_status, PricingSourceStatus::ModelsDev);
        assert!(by_id["c-mdev"].can_apply);
        assert!(by_id["c-mdev"].has_diff);

        assert_eq!(by_id["c-relay"].source_status, PricingSourceStatus::RelayOverride);
        assert!(!by_id["c-relay"].can_apply);

        // Preview must not have mutated any row.
        assert_eq!(read_profile(&db, "prof-unpriced").await.input_price, None);
    }

    #[tokio::test]
    async fn batch_apply_writes_only_checked_rows_and_guards_staleness_and_relays() {
        let db = sea_test_db().await;
        let p1 = profile_row("prof-1", None, None);
        let p2 = profile_row("prof-2", Some("1"), Some("2"));
        let p3 = profile_row("prof-3", None, None);

        let mut c1 = config_row("c1", "p", "prof-1");
        c1.model_id = "claude-sonnet-4".into();
        let mut c2 = config_row("c2", "p", "prof-2");
        c2.model_id = "claude-sonnet-4:two".into();
        let mut c3 = config_row("c3", "p", "prof-3");
        c3.model_id = "claude-sonnet-4:relay".into();
        c3.overrides_pricing = SqlBool::TRUE;

        seed(&db, vec![provider_row("p")], vec![p1, p2, p3], vec![c1, c2, c3]).await;
        let snap = snapshot("3", "15");
        let preview = db.read(async |tx| preview_batch(tx, &snap, None).await).await.unwrap();
        let by_id: HashMap<&str, &BatchPricePreviewItem> = preview.iter().map(|i| (i.config_id.as_str(), i)).collect();

        // Relay override is rejected even if forged in the apply payload.
        let relay_err = db
            .write(async |tx| {
                apply_batch(
                    tx,
                    &snap,
                    &[BatchPriceApplyItem {
                        config_id: "c3".into(),
                        profile_id: "prof-3".into(),
                        expected_profile_updated_at: by_id["c3"].profile_updated_at,
                        expected_config_updated_at: by_id["c3"].config_updated_at,
                    }],
                )
                .await
            })
            .await;
        assert!(matches!(relay_err, Err(BatchApplyError::RelayOverride(_))));

        // Stale timestamp is rejected before any write happens.
        let stale_err = db
            .write(async |tx| {
                apply_batch(
                    tx,
                    &snap,
                    &[BatchPriceApplyItem {
                        config_id: "c1".into(),
                        profile_id: "prof-1".into(),
                        expected_profile_updated_at: 999_999,
                        expected_config_updated_at: by_id["c1"].config_updated_at,
                    }],
                )
                .await
            })
            .await;
        assert!(matches!(stale_err, Err(BatchApplyError::Stale(_))));
        assert_eq!(read_profile(&db, "prof-1").await.input_price, None);

        // Select only c1; c2 stays untouched.
        let applied = db
            .write(async |tx| {
                apply_batch(
                    tx,
                    &snap,
                    &[BatchPriceApplyItem {
                        config_id: "c1".into(),
                        profile_id: "prof-1".into(),
                        expected_profile_updated_at: by_id["c1"].profile_updated_at,
                        expected_config_updated_at: by_id["c1"].config_updated_at,
                    }],
                )
                .await
            })
            .await
            .unwrap();
        assert_eq!(
            applied,
            BatchPriceApplyReport {
                applied_profiles: 1,
                applied_configs: 1,
            }
        );
        let prof1 = read_profile(&db, "prof-1").await;
        assert_eq!(prof1.input_price, Some("3".parse().unwrap()));
        assert_eq!(prof1.pricing_source, Some(PricingSource::ModelsDev));
        let prof2 = read_profile(&db, "prof-2").await;
        assert_eq!(prof2.input_price, Some("1".parse().unwrap()));
    }
}
