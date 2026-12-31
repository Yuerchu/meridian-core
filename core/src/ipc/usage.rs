//! Shared IPC contracts for usage reports, cache-miss diagnostics, and billing gaps.

use serde::{Deserialize, Serialize};

use crate::agent::pricing::BillingMode as CoreBillingMode;
use crate::db::sea::ops::usage::{
    UsageBucket, UsageDimension as CoreUsageDimension, UsageFilter as CoreUsageFilter, UsageGap,
};
use crate::decimal::Decimal;
use crate::ipc::deserialize_required_nullable;
use crate::turn::TurnOrigin as CoreTurnOrigin;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageDimension {
    Total,
    Provider,
    Model,
    LogicalModel,
    Bot,
    Source,
    Conversation,
    Day,
    Hour,
    Kind,
}

impl From<UsageDimension> for CoreUsageDimension {
    fn from(dimension: UsageDimension) -> Self {
        match dimension {
            UsageDimension::Total => Self::Total,
            UsageDimension::Provider => Self::Provider,
            UsageDimension::Model => Self::Model,
            UsageDimension::LogicalModel => Self::LogicalModel,
            UsageDimension::Bot => Self::Bot,
            UsageDimension::Source => Self::Source,
            UsageDimension::Conversation => Self::Conversation,
            UsageDimension::Day => Self::Day,
            UsageDimension::Hour => Self::Hour,
            UsageDimension::Kind => Self::Kind,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnOrigin {
    Desktop,
    Channel,
    SubAgent,
    PlanReview,
    ImplReview,
    Acp,
    RemoteAgent,
    UserShell,
    Dream,
}

impl From<TurnOrigin> for CoreTurnOrigin {
    fn from(origin: TurnOrigin) -> Self {
        match origin {
            TurnOrigin::Desktop => Self::Desktop,
            TurnOrigin::Channel => Self::Channel,
            TurnOrigin::SubAgent => Self::SubAgent,
            TurnOrigin::PlanReview => Self::PlanReview,
            TurnOrigin::ImplReview => Self::ImplReview,
            TurnOrigin::Acp => Self::Acp,
            TurnOrigin::RemoteAgent => Self::RemoteAgent,
            TurnOrigin::UserShell => Self::UserShell,
            TurnOrigin::Dream => Self::Dream,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageReportRequest {
    pub dimension: UsageDimension,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub since_ms: Option<i64>,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub until_ms: Option<i64>,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub origin: Option<TurnOrigin>,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub conversation_id: Option<String>,
}

impl UsageReportRequest {
    pub fn into_core(self) -> (CoreUsageDimension, CoreUsageFilter) {
        (
            self.dimension.into(),
            CoreUsageFilter {
                since_ms: self.since_ms,
                until_ms: self.until_ms,
                origin: self.origin.map(Into::into),
                conversation_id: self.conversation_id,
            },
        )
    }
}

/// One explicitly mapped row in a usage report.
///
/// `UsageBucket` is the core query accumulator. Keeping this response separate
/// means adding an implementation field to that accumulator cannot change IPC.
/// Decimal's serializer emits canonical JSON strings, never floating-point
/// numbers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UsageBucketInfoResponse {
    pub key: String,
    pub label: Option<String>,
    pub messages: i64,
    pub metered_messages: i64,
    pub subscription_messages: i64,
    pub external_messages: i64,
    pub missing_token_usage_messages: i64,
    pub incomplete_token_usage_messages: i64,
    pub missing_input_messages: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub reported_input_tokens: i64,
    pub reported_input_cache_read_tokens: i64,
    pub cache_reported_input_tokens: i64,
    pub cache_reported_input_cache_read_tokens: i64,
    pub cache_reported_input_messages: i64,
    pub input_cost: Decimal,
    pub output_cost: Decimal,
    pub cache_cost: Decimal,
    pub tool_cost: Decimal,
    pub total_cost: Decimal,
    pub unpriced_token_messages: i64,
    pub unpriced_tool_messages: i64,
    pub estimated_token_messages: i64,
    pub estimated_tool_messages: i64,
    pub estimated_messages: i64,
    pub unpriced_messages: i64,
}

impl From<UsageBucket> for UsageBucketInfoResponse {
    fn from(bucket: UsageBucket) -> Self {
        Self {
            key: bucket.key,
            label: bucket.label,
            messages: bucket.messages,
            metered_messages: bucket.metered_messages,
            subscription_messages: bucket.subscription_messages,
            external_messages: bucket.external_messages,
            missing_token_usage_messages: bucket.missing_token_usage_messages,
            incomplete_token_usage_messages: bucket.incomplete_token_usage_messages,
            missing_input_messages: bucket.missing_input_messages,
            input_tokens: bucket.input_tokens,
            output_tokens: bucket.output_tokens,
            cache_read_tokens: bucket.cache_read_tokens,
            cache_write_tokens: bucket.cache_write_tokens,
            reported_input_tokens: bucket.reported_input_tokens,
            reported_input_cache_read_tokens: bucket.reported_input_cache_read_tokens,
            cache_reported_input_tokens: bucket.cache_reported_input_tokens,
            cache_reported_input_cache_read_tokens: bucket.cache_reported_input_cache_read_tokens,
            cache_reported_input_messages: bucket.cache_reported_input_messages,
            input_cost: bucket.input_cost,
            output_cost: bucket.output_cost,
            cache_cost: bucket.cache_cost,
            tool_cost: bucket.tool_cost,
            total_cost: bucket.total_cost,
            unpriced_token_messages: bucket.unpriced_token_messages,
            unpriced_tool_messages: bucket.unpriced_tool_messages,
            estimated_token_messages: bucket.estimated_token_messages,
            estimated_tool_messages: bucket.estimated_tool_messages,
            estimated_messages: bucket.estimated_messages,
            unpriced_messages: bucket.unpriced_messages,
        }
    }
}

pub type UsageBucketListResponse = Vec<UsageBucketInfoResponse>;

/// The same window and origin as a report, without a dimension: a miss is a
/// property of one request relative to the one before it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageCacheMissRequest {
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub since_ms: Option<i64>,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub until_ms: Option<i64>,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub origin: Option<TurnOrigin>,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub conversation_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UsageCacheMissInfoResponse {
    pub missed_tokens: i64,
    pub missed_cost: Decimal,
    pub miss_count: i64,
    pub measured_messages: i64,
    pub has_unpriced_misses: bool,
}

/// The same filter as a report, without the dimension: the gaps are listed one
/// reply at a time.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageGapListRequest {
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub since_ms: Option<i64>,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub until_ms: Option<i64>,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub origin: Option<TurnOrigin>,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub conversation_id: Option<String>,
}

impl UsageGapListRequest {
    pub fn into_core(self) -> CoreUsageFilter {
        CoreUsageFilter {
            since_ms: self.since_ms,
            until_ms: self.until_ms,
            origin: self.origin.map(Into::into),
            conversation_id: self.conversation_id,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageGapBillingMode {
    Metered,
    Subscription,
    External,
}

impl From<CoreBillingMode> for UsageGapBillingMode {
    fn from(mode: CoreBillingMode) -> Self {
        match mode {
            CoreBillingMode::Metered => Self::Metered,
            CoreBillingMode::Subscription => Self::Subscription,
            CoreBillingMode::External => Self::External,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UsageGapInfoResponse {
    pub id: String,
    pub created_at: i64,
    pub conversation_id: String,
    pub conversation_title: Option<String>,
    pub role: String,
    pub provider_name: Option<String>,
    pub model_id: Option<String>,
    pub source_type: Option<String>,
    pub billing_mode: UsageGapBillingMode,
    pub content_chars: i64,
    pub missing_input: bool,
    pub missing_output: bool,
    pub unpriced_tokens: bool,
    pub unpriced_tools: bool,
}

impl From<UsageGap> for UsageGapInfoResponse {
    fn from(gap: UsageGap) -> Self {
        Self {
            id: gap.id,
            created_at: gap.created_at,
            conversation_id: gap.conversation_id,
            conversation_title: gap.conversation_title,
            role: gap.role,
            provider_name: gap.provider_name,
            model_id: gap.model_id,
            source_type: gap.source_type,
            billing_mode: gap.billing_mode.into(),
            content_chars: gap.content_chars,
            missing_input: gap.missing_input,
            missing_output: gap.missing_output,
            unpriced_tokens: gap.unpriced_tokens,
            unpriced_tools: gap.unpriced_tools,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UsageGapListResponse {
    pub total: i64,
    pub items: Vec<UsageGapInfoResponse>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn usage_report_request_forbids_omitted_filters_and_unknown_fields() {
        let valid = json!({
            "dimension": "total",
            "since_ms": null,
            "until_ms": null,
            "origin": null,
            "conversation_id": null
        });
        assert!(serde_json::from_value::<UsageReportRequest>(valid.clone()).is_ok());

        let mut omitted = valid.clone();
        omitted.as_object_mut().unwrap().remove("origin");
        assert!(serde_json::from_value::<UsageReportRequest>(omitted).is_err());

        let mut extra = valid;
        extra["extra"] = json!(true);
        assert!(serde_json::from_value::<UsageReportRequest>(extra).is_err());
    }
}
