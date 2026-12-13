//! What a model configuration actually says, once the profile and the
//! provider's overrides have been put together.
//!
//! The split between `model_profiles` and `model_configs` exists so one model
//! reached through three providers is described once. The cost of that is a
//! question every reader would otherwise have to answer for itself — *do these
//! prices come from the profile or from this row?* — and a reader that answers
//! it differently from the billing path is a bill nobody can reproduce.
//!
//! So nothing outside this module reads `overrides_pricing`. A row and its
//! profile go in, an [`EffectiveModelConfig`] comes out, and every consumer —
//! the turn loop, the price snapshot, the usage report, the settings panel —
//! reads the same answer.

use crate::db::entity::{model_config as config_entity, model_profile};
use crate::decimal::Decimal;
use crate::provider::PromptCacheTtl;

/// One model, as one provider serves it, with every value resolved.
///
/// Deliberately shaped like the flat `model_configs` row this replaced: the
/// consumers were already right about what they needed, and only the question
/// of where it came from moved.
#[derive(Debug, Clone, PartialEq)]
pub struct EffectiveModelConfig {
    pub config_id: String,
    pub provider_id: String,
    pub model_id: String,
    pub profile_id: String,
    /// The profile's name — what a person calls this model, which may differ
    /// from the wire id this provider answers to.
    pub name: String,
    pub context_window: i32,
    pub compact_threshold: i32,
    pub max_output_tokens: Option<i32>,
    /// L2 `models.dev` derived capability patch stored on the profile.
    pub derived_capabilities: Option<String>,
    /// L3 user-authored capability overrides stored on the profile.
    pub capability_overrides: Option<String>,
    /// L3b deployment-specific capability overrides stored on `model_configs`.
    pub deployment_capability_overrides: Option<String>,
    pub input_price: Option<Decimal>,
    pub output_price: Option<Decimal>,
    pub cache_read_price: Option<Decimal>,
    pub cache_write_price: Option<Decimal>,
    pub cache_write_1h_price: Option<Decimal>,
    pub cache_ttl: Option<PromptCacheTtl>,
    pub pricing_tiers: Option<String>,
    pub server_tools: Option<String>,
    pub server_tool_price: Option<Decimal>,
}

/// Puts a row together with the profile it points at.
///
/// The rates are all-or-nothing: an overriding row supplies the whole set, a
/// row that does not override supplies none of it. Filling in gaps from the
/// profile column by column looks more helpful and is not — a relay that
/// charges its own input rate and nothing for cache reads would inherit the
/// vendor's cache rate and bill against a cache the relay may not even keep.
///
/// `server_tools` and `server_tool_price` are never the profile's: whether this
/// upstream runs a search on its own side, and what it charges per call for it,
/// is a fact about the upstream.
pub fn effective(config: &config_entity::Model, profile: &model_profile::Model) -> EffectiveModelConfig {
    let (input_price, output_price, cache_read_price, cache_write_price, cache_write_1h_price, pricing_tiers) =
        if config.overrides_pricing.get() {
            (
                config.input_price.clone(),
                config.output_price.clone(),
                config.cache_read_price.clone(),
                config.cache_write_price.clone(),
                config.cache_write_1h_price.clone(),
                config.pricing_tiers.clone(),
            )
        } else {
            (
                profile.input_price.clone(),
                profile.output_price.clone(),
                profile.cache_read_price.clone(),
                profile.cache_write_price.clone(),
                profile.cache_write_1h_price.clone(),
                profile.pricing_tiers.clone(),
            )
        };

    EffectiveModelConfig {
        config_id: config.id.clone(),
        provider_id: config.provider_id.clone(),
        model_id: config.model_id.clone(),
        profile_id: profile.id.clone(),
        name: profile.name.clone(),
        context_window: profile.context_window,
        compact_threshold: profile.compact_threshold,
        max_output_tokens: profile.max_output_tokens,
        derived_capabilities: profile.derived_capabilities.clone(),
        capability_overrides: profile.capability_overrides.clone(),
        deployment_capability_overrides: config.capability_overrides.clone(),
        input_price,
        output_price,
        cache_read_price,
        cache_write_price,
        cache_write_1h_price,
        cache_ttl: profile.cache_ttl,
        pricing_tiers,
        server_tools: config.server_tools.clone(),
        server_tool_price: config.server_tool_price.clone(),
    }
}

/// [`load`] on SeaORM: one provider's config for one model, resolved
/// against its profile, in one snapshot.
pub async fn load_one(
    db: &crate::db::sea::cap::Db,
    provider_id: &str,
    model_id: &str,
) -> Result<Option<EffectiveModelConfig>, crate::db::sea::DbErr> {
    Ok(db
        .read(async |tx| crate::db::sea::ops::model_config::get_with_profile(tx, provider_id, model_id).await)
        .await?
        .map(|(config, profile)| effective(&config, &profile)))
}

/// [`load_all`] on SeaORM: every configuration with its profile, in one
/// snapshot so a profile edited between the two reads cannot price half the
/// models at the old rates.
pub async fn load_every(
    db: &impl crate::db::sea::cap::Snapshot,
) -> Result<Vec<EffectiveModelConfig>, crate::db::sea::DbErr> {
    Ok(crate::db::sea::ops::model_config::list_with_profiles(db)
        .await?
        .iter()
        .map(|(config, profile)| effective(config, profile))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::types::SqlBool;

    fn decimal(raw: &str) -> Decimal {
        raw.parse().unwrap()
    }

    fn profile() -> model_profile::Model {
        model_profile::Model {
            id: "prof".into(),
            name: "Claude Sonnet 5".into(),
            context_window: 200_000,
            compact_threshold: 150_000,
            max_output_tokens: Some(64_000),
            input_price: Some(decimal("3")),
            output_price: Some(decimal("15")),
            cache_read_price: Some(decimal("0.3")),
            cache_write_price: Some(decimal("3.75")),
            cache_write_1h_price: None,
            cache_ttl: None,
            pricing_tiers: Some(r#"[{"min_prompt_tokens":200000}]"#.into()),
            capability_overrides: Some(r#"{"supports_fast":true}"#.into()),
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

    fn config() -> config_entity::Model {
        config_entity::Model {
            id: "mc".into(),
            provider_id: "vertex".into(),
            model_id: "claude-sonnet-5@20260514".into(),
            profile_id: "prof".into(),
            overrides_pricing: SqlBool::FALSE,
            input_price: Some(decimal("4")),
            output_price: Some(decimal("20")),
            cache_read_price: None,
            cache_write_price: None,
            cache_write_1h_price: None,
            pricing_tiers: None,
            server_tools: Some(r#"["web_search"]"#.into()),
            server_tool_price: Some(decimal("5")),
            created_at: 0,
            updated_at: 0,
            protocol_override: None,
            is_enabled: SqlBool::TRUE,
            priority: 0,
            capability_overrides: None,
        }
    }

    /// The window and the capability patch are the model's, whichever door was
    /// used to reach it.
    #[test]
    fn a_profile_describes_the_model_through_every_provider() {
        let resolved = effective(&config(), &profile());
        assert_eq!(resolved.context_window, 200_000);
        assert_eq!(resolved.compact_threshold, 150_000);
        assert_eq!(resolved.max_output_tokens, Some(64_000));
        assert_eq!(
            resolved.capability_overrides.as_deref(),
            Some(r#"{"supports_fast":true}"#)
        );
        assert_eq!(resolved.name, "Claude Sonnet 5");
        assert_eq!(resolved.model_id, "claude-sonnet-5@20260514");
    }

    /// Prices come from the profile while the switch is off, even though the
    /// row is carrying its own — which is exactly the state an override that
    /// was turned off again leaves behind.
    #[test]
    fn a_row_that_does_not_override_is_priced_by_its_profile() {
        let resolved = effective(&config(), &profile());
        assert_eq!(resolved.input_price, Some(decimal("3")));
        assert_eq!(resolved.output_price, Some(decimal("15")));
        assert_eq!(resolved.cache_read_price, Some(decimal("0.3")));
        assert_eq!(
            resolved.pricing_tiers.as_deref(),
            Some(r#"[{"min_prompt_tokens":200000}]"#)
        );
    }

    /// Overriding takes the whole rate set, gaps included. A relay charging its
    /// own input price does not thereby inherit the vendor's cache rate.
    #[test]
    fn an_overriding_row_replaces_the_rates_whole() {
        let resolved = effective(
            &config_entity::Model {
                overrides_pricing: SqlBool::TRUE,
                ..config()
            },
            &profile(),
        );
        assert_eq!(resolved.input_price, Some(decimal("4")));
        assert_eq!(resolved.output_price, Some(decimal("20")));
        assert_eq!(resolved.cache_read_price, None);
        assert_eq!(resolved.cache_write_price, None);
        assert_eq!(resolved.pricing_tiers, None);
    }

    /// Provider-side tools belong to the provider under either setting.
    #[test]
    fn the_provider_keeps_its_own_tools_and_their_rate() {
        for overriding in [false, true] {
            let resolved = effective(
                &config_entity::Model {
                    overrides_pricing: SqlBool::from(overriding),
                    ..config()
                },
                &profile(),
            );
            assert_eq!(resolved.server_tools.as_deref(), Some(r#"["web_search"]"#));
            assert_eq!(resolved.server_tool_price, Some(decimal("5")));
        }
    }
}
