//! `model_profiles`: what a model *is*, independent of who serves it — its
//! window, its capability patch and, usually, its prices. Every
//! `model_configs` row that reaches the model points at one.
//!
//! `pricing_tiers` and `capability_overrides` stay JSON text here: the turn
//! loop, the price snapshot and the usage report read them through
//! `agent::model_config::effective`, which still hands them on as text to
//! `agent::pricing::parse_tiers` and the strict capability decoder. They take a
//! type when those readers move off Diesel.

use sea_orm::ActiveValue::Set;
use sea_orm::entity::prelude::*;

use crate::db::types::{EpochMs, SqlBool, checked_text_enum};
use crate::decimal::Decimal;
use crate::provider::{CapabilityDomain, PromptCacheTtl, RoutingPolicy};

checked_text_enum!(
    /// Who last wrote the four base token prices on a `model_profiles` row.
    ///
    /// `None` means unpriced (or a pre-m0028 legacy row whose origin is
    /// conservatively inferred during batch preview).
    PricingSource {
        Manual = "manual",
        ModelsDev = "models_dev",
    }
);

checked_text_enum!(
    /// Who manages L2 `derived_capabilities` on a `model_profiles` row.
    ///
    /// - `None`: never populated from `models.dev` yet.
    /// - `ModelsDev`: populated/refreshed from `models.dev`.
    /// - `Manual`: explicitly cleared or taken over by the user (automatic
    ///   `models.dev` sync leaves `derived_capabilities` untouched).
    CapabilitySource {
        Manual = "manual",
        ModelsDev = "models_dev",
    }
);

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "model_profiles")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: String,
    pub name: String,
    pub context_window: i32,
    pub compact_threshold: i32,
    pub max_output_tokens: Option<i32>,
    /// `None` is an unconfigured rate; `Some(0)` is an explicit free one.
    pub input_price: Option<Decimal>,
    pub output_price: Option<Decimal>,
    pub cache_read_price: Option<Decimal>,
    pub cache_write_price: Option<Decimal>,
    pub cache_write_1h_price: Option<Decimal>,
    pub cache_ttl: Option<PromptCacheTtl>,
    pub pricing_tiers: Option<String>,
    pub capability_overrides: Option<String>,
    pub created_at: EpochMs,
    pub updated_at: EpochMs,
    pub canonical_id: Option<String>,
    pub capability_domain: CapabilityDomain,
    pub family: Option<String>,
    pub icon: Option<String>,
    pub routing_policy: RoutingPolicy,
    pub is_archived: SqlBool,
    pub pricing_source: Option<PricingSource>,
    pub derived_capabilities: Option<String>,
    pub capability_source: Option<CapabilitySource>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}

/// A whole profile as the editor submits it: every field is written, `None`
/// included, so an absent price means "cleared" rather than "unchanged".
///
/// Written out by hand rather than derived. `DeriveIntoActiveModel` reads a
/// plain `Option` field's `None` as "leave this column alone", which here would
/// keep a price the person just cleared.
#[derive(Debug, Clone)]
pub struct ModelProfileChangeset {
    pub name: String,
    pub capability_domain: CapabilityDomain,
    pub context_window: i32,
    pub compact_threshold: i32,
    pub max_output_tokens: Option<i32>,
    pub input_price: Option<Decimal>,
    pub output_price: Option<Decimal>,
    pub cache_read_price: Option<Decimal>,
    pub cache_write_price: Option<Decimal>,
    pub cache_write_1h_price: Option<Decimal>,
    pub cache_ttl: Option<PromptCacheTtl>,
    pub pricing_tiers: Option<String>,
    pub capability_overrides: Option<String>,
    pub derived_capabilities: Option<String>,
    pub capability_source: Option<CapabilitySource>,
    pub pricing_source: Option<PricingSource>,
    pub updated_at: EpochMs,
}

impl ModelProfileChangeset {
    /// Every column but the key and `created_at`, set.
    pub fn into_active_model(self) -> ActiveModel {
        ActiveModel {
            name: Set(self.name),
            capability_domain: Set(self.capability_domain),
            context_window: Set(self.context_window),
            compact_threshold: Set(self.compact_threshold),
            max_output_tokens: Set(self.max_output_tokens),
            input_price: Set(self.input_price),
            output_price: Set(self.output_price),
            cache_read_price: Set(self.cache_read_price),
            cache_write_price: Set(self.cache_write_price),
            cache_write_1h_price: Set(self.cache_write_1h_price),
            cache_ttl: Set(self.cache_ttl),
            pricing_tiers: Set(self.pricing_tiers),
            capability_overrides: Set(self.capability_overrides),
            derived_capabilities: Set(self.derived_capabilities),
            capability_source: Set(self.capability_source),
            pricing_source: Set(self.pricing_source),
            updated_at: Set(self.updated_at),
            ..Default::default()
        }
    }
}
