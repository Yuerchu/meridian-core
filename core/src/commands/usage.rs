//! Shared usage analytics and gap reporting commands.

use crate::commands::CommandCtx;
use crate::db::sea::ops::usage::{UsageFilter as CoreUsageFilter, cache_misses, gaps, report};
use crate::ipc::usage::{
    UsageBucketListResponse, UsageCacheMissInfoResponse, UsageCacheMissRequest, UsageGapListRequest,
    UsageGapListResponse, UsageReportRequest,
};

/// How many gaps one answer lists.
const GAP_LIST_LIMIT: usize = 200;

/// What was spent, grouped by one dimension (`UsageDimension::Total` gives headline figures).
pub async fn get_usage_report(
    ctx: &CommandCtx,
    request: UsageReportRequest,
) -> Result<UsageBucketListResponse, String> {
    let (dimension, filter) = request.into_core();
    ctx.db
        .read(async |tx| report(tx, dimension, &filter).await)
        .await
        .map(|buckets| buckets.into_iter().map(Into::into).collect())
        .map_err(|e| e.to_string())
}

/// Prompt tokens that were in the previous request but billed again instead of read from cache.
pub async fn get_usage_cache_misses(
    ctx: &CommandCtx,
    request: UsageCacheMissRequest,
) -> Result<UsageCacheMissInfoResponse, String> {
    let filter = CoreUsageFilter {
        since_ms: request.since_ms,
        until_ms: request.until_ms,
        origin: request.origin.map(Into::into),
        conversation_id: request.conversation_id,
    };
    ctx.db
        .read(async |tx| cache_misses(tx, &filter).await)
        .await
        .map(|totals| UsageCacheMissInfoResponse {
            missed_tokens: totals.missed_tokens,
            missed_cost: totals.missed_cost,
            miss_count: totals.miss_count,
            measured_messages: totals.measured_messages,
            has_unpriced_misses: totals.has_unpriced_misses,
        })
        .map_err(|e| e.to_string())
}

/// Replies behind the usage page's unpriced/incomplete warnings.
pub async fn list_usage_gaps(ctx: &CommandCtx, request: UsageGapListRequest) -> Result<UsageGapListResponse, String> {
    let filter = request.into_core();
    ctx.db
        .read(async |tx| gaps(tx, &filter, GAP_LIST_LIMIT).await)
        .await
        .map(|found| UsageGapListResponse {
            total: found.total,
            items: found.items.into_iter().map(Into::into).collect(),
        })
        .map_err(|e| e.to_string())
}
