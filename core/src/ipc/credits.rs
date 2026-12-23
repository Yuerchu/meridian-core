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

/// Member-facing transaction snapshot: structurally omits upstream `cost_*`
/// fields and carries no free-form JSON (`evidence` is operator-only).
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

/// Frozen snapshot of both sale and upstream cost rates attached to an
/// operator-facing ledger transaction.
///
/// Mirrors `meridian-ledger`'s `PricingSnapshot`: all six sale rate components
/// are required non-nullable [`Decimal`] strings (free is `"0"`), while the two
/// upstream cost rates are required-nullable keys (`null` when upstream cost is
/// unknown, never omitted).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreditPricingSnapshotInfoResponse {
    pub currency: String,
    pub sale_input_price: Decimal,
    pub sale_output_price: Decimal,
    pub sale_cache_read_price: Decimal,
    pub sale_cache_write_price: Decimal,
    pub sale_cache_write_1h_price: Decimal,
    pub sale_server_tool_price: Decimal,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub cost_input_price: Option<Decimal>,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub cost_output_price: Option<Decimal>,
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
    /// Operator audit attachment (structured metadata / notes only; MUST NOT
    /// contain monetary amounts, which belong in typed [`Decimal`] fields).
    pub evidence: serde_json::Value,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub pricing_snapshot: Option<CreditPricingSnapshotInfoResponse>,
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
        let valid_grant = json!({
            "user_id": "u_1",
            "amount": "25.5",
            "idempotency_key": "grant-1",
            "note": null
        });
        let grant: CreditGrantRequest = serde_json::from_value(valid_grant.clone()).unwrap();
        assert_eq!(grant.amount, dec("25.5"));
        assert_eq!(grant.note, RequiredNullable(None));

        // JSON number for money must be rejected.
        let mut numeric_amount = valid_grant.clone();
        numeric_amount["amount"] = json!(25.5);
        assert!(serde_json::from_value::<CreditGrantRequest>(numeric_amount).is_err());

        // Omitted RequiredNullable key must be rejected.
        let mut omitted_note = valid_grant;
        omitted_note.as_object_mut().unwrap().remove("note");
        assert!(serde_json::from_value::<CreditGrantRequest>(omitted_note).is_err());

        // Assert valid canonical baseline first, then mutate only the target key.
        let valid_adjust = json!({
            "user_id": "u_1",
            "signed_delta": "-5",
            "idempotency_key": "adj-1",
            "reason": "clawback",
            "note": "manual"
        });
        let adjust: CreditAdjustRequest = serde_json::from_value(valid_adjust.clone()).unwrap();
        assert_eq!(adjust.signed_delta, dec("-5"));
        assert_eq!(adjust.note, RequiredNullable(Some("manual".to_string())));

        // Unknown field must be rejected.
        let mut extra_field = valid_adjust;
        extra_field["extra"] = json!(1);
        assert!(
            serde_json::from_value::<CreditAdjustRequest>(extra_field).is_err(),
            "CreditAdjustRequest must reject unknown fields"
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

        // Baseline valid member transaction (no cost_* and no free-form evidence).
        let valid_member_tx = json!({
            "id": "tx_1",
            "user_id": "u_1",
            "kind": "consumption",
            "status": "in_doubt",
            "sale_amount": "1.25",
            "sale_before": "10",
            "sale_after": "8.75",
            "parent_transaction_id": null,
            "created_at": 1,
            "updated_at": 1
        });
        let parsed_member_tx: CreditTransactionInfoResponse = serde_json::from_value(valid_member_tx.clone()).unwrap();
        let encoded_member_tx = serde_json::to_value(&parsed_member_tx).unwrap();
        assert!(encoded_member_tx.get("evidence").is_none());
        assert!(encoded_member_tx.get("cost_amount").is_none());
        assert_eq!(encoded_member_tx, valid_member_tx);

        // Member transaction rejects free-form `evidence` injection.
        let mut with_evidence = valid_member_tx.clone();
        with_evidence["evidence"] = json!({"note": "audit"});
        assert!(
            serde_json::from_value::<CreditTransactionInfoResponse>(with_evidence).is_err(),
            "member CreditTransactionInfoResponse must reject evidence"
        );

        // Member transaction rejects upstream `cost_amount` injection.
        let mut with_cost = valid_member_tx.clone();
        with_cost["cost_amount"] = json!("0.5");
        assert!(
            serde_json::from_value::<CreditTransactionInfoResponse>(with_cost).is_err(),
            "member CreditTransactionInfoResponse must reject cost_amount"
        );

        // Omitting `parent_transaction_id` must fail even on response deserialize.
        let mut omitted_parent = valid_member_tx;
        omitted_parent.as_object_mut().unwrap().remove("parent_transaction_id");
        assert!(
            serde_json::from_value::<CreditTransactionInfoResponse>(omitted_parent).is_err(),
            "member CreditTransactionInfoResponse must reject omitted parent_transaction_id"
        );
    }

    #[test]
    fn admin_transaction_pricing_snapshot_is_strict_typed_dto() {
        let valid_snapshot = json!({
            "currency": "USD",
            "sale_input_price": "2.5",
            "sale_output_price": "10",
            "sale_cache_read_price": "0.25",
            "sale_cache_write_price": "0",
            "sale_cache_write_1h_price": "0",
            "sale_server_tool_price": "0",
            "cost_input_price": "1.25",
            "cost_output_price": null
        });
        let valid_admin_tx = json!({
            "id": "tx_admin_1",
            "user_id": "u_1",
            "kind": "consumption",
            "status": "completed",
            "sale_amount": "1.25",
            "sale_before": "10",
            "sale_after": "8.75",
            "cost_amount": "0.5",
            "cost_before": "4",
            "cost_after": "3.5",
            "parent_transaction_id": null,
            "idempotency_key": "idem-1",
            "evidence": {"reason": "turn_settlement"},
            "pricing_snapshot": valid_snapshot,
            "dispatched_at": 1_700_000_000_000_i64,
            "lease_expires_at": null,
            "created_at": 1_700_000_000_000_i64,
            "updated_at": 1_700_000_000_001_i64
        });

        let parsed: AdminCreditTransactionInfoResponse = serde_json::from_value(valid_admin_tx.clone()).unwrap();
        let snapshot = parsed.pricing_snapshot.as_ref().unwrap();
        assert_eq!(snapshot.currency, "USD");
        assert_eq!(snapshot.sale_input_price, dec("2.5"));
        assert_eq!(snapshot.cost_input_price, Some(dec("1.25")));
        assert_eq!(snapshot.cost_output_price, None);
        assert_eq!(serde_json::to_value(&parsed).unwrap(), valid_admin_tx);

        // Explicit `null` pricing_snapshot is allowed (e.g. non-consumption grant/adjust).
        let mut null_snapshot = valid_admin_tx.clone();
        null_snapshot["pricing_snapshot"] = serde_json::Value::Null;
        let parsed_null: AdminCreditTransactionInfoResponse = serde_json::from_value(null_snapshot).unwrap();
        assert_eq!(parsed_null.pricing_snapshot, None);

        // Non-object JSON value like `false` must be rejected.
        let mut false_snapshot = valid_admin_tx.clone();
        false_snapshot["pricing_snapshot"] = json!(false);
        assert!(
            serde_json::from_value::<AdminCreditTransactionInfoResponse>(false_snapshot).is_err(),
            "pricing_snapshot must reject boolean false"
        );

        // JSON numeric amount inside pricing_snapshot must be rejected.
        let mut numeric_sale_price = valid_admin_tx.clone();
        numeric_sale_price["pricing_snapshot"]["sale_input_price"] = json!(2.5);
        assert!(
            serde_json::from_value::<AdminCreditTransactionInfoResponse>(numeric_sale_price).is_err(),
            "pricing_snapshot must reject numeric sale_input_price"
        );
        let mut numeric_cost_price = valid_admin_tx.clone();
        numeric_cost_price["pricing_snapshot"]["cost_input_price"] = json!(1.25);
        assert!(
            serde_json::from_value::<AdminCreditTransactionInfoResponse>(numeric_cost_price).is_err(),
            "pricing_snapshot must reject numeric cost_input_price"
        );

        // Unknown field inside pricing_snapshot must be rejected.
        let mut unknown_snapshot_field = valid_admin_tx.clone();
        unknown_snapshot_field["pricing_snapshot"]["extra"] = json!(1);
        assert!(
            serde_json::from_value::<AdminCreditTransactionInfoResponse>(unknown_snapshot_field).is_err(),
            "pricing_snapshot must reject unknown fields"
        );

        // Omitting required-nullable cost key or any required sale key must be rejected.
        for key in ["cost_input_price", "cost_output_price", "sale_cache_write_1h_price"] {
            let mut missing_key = valid_admin_tx.clone();
            missing_key["pricing_snapshot"].as_object_mut().unwrap().remove(key);
            assert!(
                serde_json::from_value::<AdminCreditTransactionInfoResponse>(missing_key).is_err(),
                "pricing_snapshot must reject omitted key {key}"
            );
        }

        // Omitting outer `pricing_snapshot` key must also be rejected.
        let mut omitted_snapshot = valid_admin_tx;
        omitted_snapshot.as_object_mut().unwrap().remove("pricing_snapshot");
        assert!(
            serde_json::from_value::<AdminCreditTransactionInfoResponse>(omitted_snapshot).is_err(),
            "AdminCreditTransactionInfoResponse must reject omitted pricing_snapshot"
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
