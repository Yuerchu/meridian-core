//! Shared IPC contracts for server credit balances, ledger transactions,
//! operator usage summaries, and instance sale pricing rules.
//!
//! All monetary fields use [`Decimal`] (serialized as exact base-10 strings).
//! Member-facing balance and transaction responses structurally omit upstream
//! `cost_*` fields; operator-facing responses carry both sale and upstream cost.
//! Sale pricing rules forbid unknown prices: every rate component on both the
//! base rule and each tier is a required non-nullable [`Decimal`] (free is `"0"`).

use serde::{Deserialize, Serialize};

use crate::decimal::Decimal;
use crate::ipc::{RequiredNullable, deserialize_required_nullable};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CreditTransactionKind {
    Consumption,
    CostAdjustment,
    Recharge,
    Grant,
    AdminAdjustment,
    Refund,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CreditTransactionStatus {
    Pending,
    Completed,
    Failed,
    Closed,
    InDoubt,
}

/// Request for `grant_credits` (operator).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreditGrantRequest {
    pub user_id: String,
    pub amount: Decimal,
    pub idempotency_key: String,
    pub note: RequiredNullable<String>,
}

/// Request for `adjust_credits` (operator).
///
/// Positive `signed_delta` credits the account; negative claws back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreditAdjustRequest {
    pub user_id: String,
    pub signed_delta: Decimal,
    pub idempotency_key: String,
    pub reason: String,
    pub note: RequiredNullable<String>,
}

/// Member-facing balance response for `get_credit_balance`.
///
/// Structurally omits upstream `cost_*` fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreditBalanceInfoResponse {
    pub user_id: String,
    pub currency: String,
    pub sale_balance: Decimal,
    pub recharged_total: Decimal,
    pub granted_total: Decimal,
    pub consumed_total: Decimal,
    pub updated_at: i64,
}

/// Paginated request for member `list_credit_transactions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreditTransactionListRequest {
    pub limit: i64,
    pub offset: i64,
}

/// Paginated request for operator transaction inspection on a target user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdminCreditTransactionListRequest {
    pub user_id: String,
    pub limit: i64,
    pub offset: i64,
}

/// Member-facing transaction snapshot: structurally omits upstream `cost_*` fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreditTransactionInfoResponse {
    pub id: String,
    pub user_id: String,
    pub kind: CreditTransactionKind,
    pub status: CreditTransactionStatus,
    pub sale_amount: Decimal,
    pub sale_before: Decimal,
    pub sale_after: Decimal,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub parent_transaction_id: Option<String>,
    pub evidence: serde_json::Value,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Paginated response for `list_credit_transactions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreditTransactionListResponse {
    pub items: Vec<CreditTransactionInfoResponse>,
    pub has_more: bool,
}

/// Operator-facing transaction snapshot carrying full sale and upstream cost details.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdminCreditTransactionInfoResponse {
    pub id: String,
    pub user_id: String,
    pub kind: CreditTransactionKind,
    pub status: CreditTransactionStatus,
    pub sale_amount: Decimal,
    pub sale_before: Decimal,
    pub sale_after: Decimal,
    pub cost_amount: Decimal,
    pub cost_before: Decimal,
    pub cost_after: Decimal,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub parent_transaction_id: Option<String>,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub idempotency_key: Option<String>,
    pub evidence: serde_json::Value,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub pricing_snapshot: Option<serde_json::Value>,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub dispatched_at: Option<i64>,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub lease_expires_at: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Paginated operator transaction list response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdminCreditTransactionListResponse {
    pub items: Vec<AdminCreditTransactionInfoResponse>,
    pub has_more: bool,
}

/// Request for `get_instance_usage_summary` (operator cost vs sale report).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstanceUsageSummaryRequest {
    pub since_ms: RequiredNullable<i64>,
    pub until_ms: RequiredNullable<i64>,
    pub user_id: RequiredNullable<String>,
}

/// Per-model operator sale vs upstream cost breakdown inside [`InstanceUsageSummaryResponse`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstanceModelUsageInfoResponse {
    pub provider_id: String,
    pub model_id: String,
    pub transaction_count: i64,
    pub sale_amount: Decimal,
    pub cost_amount: Decimal,
    pub margin_amount: Decimal,
}

/// Response for `get_instance_usage_summary` (operator cost vs sale summary).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstanceUsageSummaryResponse {
    pub currency: String,
    pub transaction_count: i64,
    pub total_sale_amount: Decimal,
    pub total_cost_amount: Decimal,
    pub total_margin_amount: Decimal,
    pub by_model: Vec<InstanceModelUsageInfoResponse>,
}

/// Threshold-based sale pricing tier on write (`set_instance_sale_pricing`).
///
/// Every billing component MUST be explicitly provided (free is `"0"`); tiers
/// never inherit base rates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SalePriceTierRequest {
    pub min_prompt_tokens: u64,
    pub input_price: Decimal,
    pub output_price: Decimal,
    pub cache_read_price: Decimal,
    pub cache_write_price: Decimal,
    pub cache_write_1h_price: Decimal,
    pub server_tool_price: Decimal,
}

/// Stored threshold-based sale pricing tier returned in [`InstanceSalePricingInfoResponse`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SalePriceTierInfoResponse {
    pub min_prompt_tokens: u64,
    pub input_price: Decimal,
    pub output_price: Decimal,
    pub cache_read_price: Decimal,
    pub cache_write_price: Decimal,
    pub cache_write_1h_price: Decimal,
    pub server_tool_price: Decimal,
}

/// Request for `set_instance_sale_pricing` (operator).
///
/// Every base billing component MUST be explicitly provided (free is `"0"`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstanceSalePricingSetRequest {
    pub provider_id: String,
    pub model_id: String,
    pub currency: String,
    pub input_price: Decimal,
    pub output_price: Decimal,
    pub cache_read_price: Decimal,
    pub cache_write_price: Decimal,
    pub cache_write_1h_price: Decimal,
    pub server_tool_price: Decimal,
    pub pricing_tiers: Vec<SalePriceTierRequest>,
    pub effective_from: i64,
}

/// Persisted sale pricing rule snapshot returned by `set_instance_sale_pricing`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstanceSalePricingInfoResponse {
    pub id: String,
    pub provider_id: String,
    pub model_id: String,
    pub currency: String,
    pub input_price: Decimal,
    pub output_price: Decimal,
    pub cache_read_price: Decimal,
    pub cache_write_price: Decimal,
    pub cache_write_1h_price: Decimal,
    pub server_tool_price: Decimal,
    pub pricing_tiers: Vec<SalePriceTierInfoResponse>,
    pub effective_from: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::str::FromStr;

    fn dec(s: &str) -> Decimal {
        Decimal::from_str(s).unwrap()
    }

    #[test]
    fn credit_grant_and_adjust_enforce_decimal_strings_and_strict_fields() {
        let grant: CreditGrantRequest = serde_json::from_value(json!({
            "user_id": "u_1",
            "amount": "25.5",
            "idempotency_key": "grant-1",
            "note": null
        }))
        .unwrap();
        assert_eq!(grant.amount, dec("25.5"));
        assert_eq!(grant.note, RequiredNullable(None));

        // JSON number for money must be rejected.
        assert!(
            serde_json::from_value::<CreditGrantRequest>(json!({
                "user_id": "u_1",
                "amount": 25.5,
                "idempotency_key": "grant-1",
                "note": null
            }))
            .is_err()
        );

        // Omitted RequiredNullable key must be rejected.
        assert!(
            serde_json::from_value::<CreditGrantRequest>(json!({
                "user_id": "u_1",
                "amount": "25.5",
                "idempotency_key": "grant-1"
            }))
            .is_err()
        );

        // Unknown field must be rejected.
        assert!(
            serde_json::from_value::<CreditAdjustRequest>(json!({
                "user_id": "u_1",
                "signed_delta": "-5.00",
                "idempotency_key": "adj-1",
                "reason": "clawback",
                "note": "manual",
                "extra": 1
            }))
            .is_err()
        );
    }

    #[test]
    fn member_balance_and_transaction_wire_shapes_omit_cost_and_encode_decimal_strings() {
        let bal = CreditBalanceInfoResponse {
            user_id: "u_1".into(),
            currency: "USD".into(),
            sale_balance: dec("12.345678901234567890"),
            recharged_total: dec("10"),
            granted_total: dec("5"),
            consumed_total: dec("2.654321098765432110"),
            updated_at: 1_700_000_000_000,
        };
        let encoded = serde_json::to_value(&bal).unwrap();
        assert!(encoded["sale_balance"].is_string());
        assert!(encoded.get("cost_balance").is_none());
        assert!(encoded.get("cost_total").is_none());
        let decoded: CreditBalanceInfoResponse = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, bal);

        // Member transaction rejects upstream cost_amount injection.
        assert!(
            serde_json::from_value::<CreditTransactionInfoResponse>(json!({
                "id": "tx_1",
                "user_id": "u_1",
                "kind": "consumption",
                "status": "in_doubt",
                "sale_amount": "1.25",
                "sale_before": "10",
                "sale_after": "8.75",
                "cost_amount": "0.5",
                "parent_transaction_id": null,
                "evidence": {},
                "created_at": 1,
                "updated_at": 1
            }))
            .is_err()
        );

        // Omitting parent_transaction_id must fail even on response deserialize.
        assert!(
            serde_json::from_value::<CreditTransactionInfoResponse>(json!({
                "id": "tx_1",
                "user_id": "u_1",
                "kind": "grant",
                "status": "completed",
                "sale_amount": "5",
                "sale_before": "0",
                "sale_after": "5",
                "evidence": {},
                "created_at": 1,
                "updated_at": 1
            }))
            .is_err()
        );
    }

    #[test]
    fn sale_pricing_requires_explicit_rates_including_zero_and_rejects_null() {
        let valid: InstanceSalePricingSetRequest = serde_json::from_value(json!({
            "provider_id": "inst_openai",
            "model_id": "gpt-5",
            "currency": "USD",
            "input_price": "2.5",
            "output_price": "10",
            "cache_read_price": "0.25",
            "cache_write_price": "0",
            "cache_write_1h_price": "0",
            "server_tool_price": "0",
            "pricing_tiers": [{
                "min_prompt_tokens": 200000,
                "input_price": "5",
                "output_price": "20",
                "cache_read_price": "0.5",
                "cache_write_price": "0",
                "cache_write_1h_price": "0",
                "server_tool_price": "0"
            }],
            "effective_from": 1_700_000_000_000_i64
        }))
        .unwrap();
        assert_eq!(valid.pricing_tiers.len(), 1);
        assert_eq!(valid.cache_write_price, dec("0"));

        // Null sale price component MUST fail (rev.9 §二: 售价不允许未知).
        assert!(
            serde_json::from_value::<InstanceSalePricingSetRequest>(json!({
                "provider_id": "inst_openai",
                "model_id": "gpt-5",
                "currency": "USD",
                "input_price": "2.5",
                "output_price": "10",
                "cache_read_price": null,
                "cache_write_price": "0",
                "cache_write_1h_price": "0",
                "server_tool_price": "0",
                "pricing_tiers": [],
                "effective_from": 1_700_000_000_000_i64
            }))
            .is_err()
        );
    }

    #[test]
    fn usage_summary_round_trips_and_forbids_omitted_filters() {
        assert!(
            serde_json::from_value::<InstanceUsageSummaryRequest>(json!({
                "since_ms": 1,
                "until_ms": null
            }))
            .is_err()
        );

        let summary = InstanceUsageSummaryResponse {
            currency: "USD".into(),
            transaction_count: 3,
            total_sale_amount: dec("15.0"),
            total_cost_amount: dec("9.25"),
            total_margin_amount: dec("5.75"),
            by_model: vec![InstanceModelUsageInfoResponse {
                provider_id: "inst_openai".into(),
                model_id: "gpt-5".into(),
                transaction_count: 3,
                sale_amount: dec("15.0"),
                cost_amount: dec("9.25"),
                margin_amount: dec("5.75"),
            }],
        };
        let encoded = serde_json::to_value(&summary).unwrap();
        assert_eq!(encoded["total_margin_amount"], "5.75");
        let decoded: InstanceUsageSummaryResponse = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, summary);
    }
}
