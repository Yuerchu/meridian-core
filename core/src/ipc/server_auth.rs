//! Shared IPC contracts for server login sessions, invite management,
//! account snapshots, and collection disclosure/consent.

use serde::{Deserialize, Serialize};

use crate::ipc::credits::CreditBalanceInfoResponse;
use crate::ipc::{RequiredNullable, deserialize_required_nullable};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServerRole {
    Operator,
    Member,
}

/// Authenticated user snapshot returned by login, invite redemption, and account reads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerUserInfoResponse {
    pub id: String,
    pub login_name: String,
    pub role: ServerRole,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub disabled_at: Option<i64>,
    pub shard_id: String,
    pub collection_enabled: bool,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub collection_disclosed_at: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Request for `login_server`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerLoginRequest {
    pub login_name: String,
    pub password: String,
    pub label: RequiredNullable<String>,
}

/// Response from `login_server` and `redeem_invite`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerLoginResponse {
    pub token: String,
    pub expires_at: i64,
    pub user: ServerUserInfoResponse,
}

/// Request for `create_invite` (operator).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InviteCreateRequest {
    pub role: ServerRole,
    pub max_uses: i32,
    pub ttl_secs: i64,
}

/// Response from `create_invite`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InviteCreateResponse {
    pub code: String,
    pub role: ServerRole,
    pub max_uses: i32,
    pub expires_at: i64,
}

/// Request for `redeem_invite`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InviteRedeemRequest {
    pub code: String,
    pub login_name: String,
    pub password: String,
    pub collection_disclosed: bool,
    pub collection_enabled: bool,
    pub label: RequiredNullable<String>,
}

/// Response for `get_server_account`: authenticated user + member-safe credit balance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerAccountInfoResponse {
    pub user: ServerUserInfoResponse,
    pub balance: CreditBalanceInfoResponse,
}

/// Response for `get_collection_consent` and `set_collection_consent`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CollectionConsentInfoResponse {
    pub collection_enabled: bool,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub collection_disclosed_at: Option<i64>,
}

/// Request for `set_collection_consent`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CollectionConsentSetRequest {
    pub collection_enabled: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn auth_and_invite_contracts_reject_unknown_fields_and_omitted_nullables() {
        let login: ServerLoginRequest = serde_json::from_value(json!({
            "login_name": "alice",
            "password": "secret-password",
            "label": null
        }))
        .unwrap();
        assert_eq!(login.label, RequiredNullable(None));

        // Omitting `label` must fail.
        assert!(
            serde_json::from_value::<ServerLoginRequest>(json!({
                "login_name": "alice",
                "password": "secret-password"
            }))
            .is_err()
        );

        // Unknown role variant must fail.
        assert!(
            serde_json::from_value::<InviteCreateRequest>(json!({
                "role": "superadmin",
                "max_uses": 1,
                "ttl_secs": 3600
            }))
            .is_err()
        );

        let redeem: InviteRedeemRequest = serde_json::from_value(json!({
            "code": "INV-1234",
            "login_name": "bob",
            "password": "secret-password",
            "collection_disclosed": true,
            "collection_enabled": false,
            "label": "Laptop"
        }))
        .unwrap();
        assert!(redeem.collection_disclosed);
        assert!(!redeem.collection_enabled);
        assert_eq!(redeem.label.as_ref().map(String::as_str), Some("Laptop"));

        // Unknown `email` field must be rejected (no email column/field by design).
        assert!(
            serde_json::from_value::<ServerUserInfoResponse>(json!({
                "id": "u_1",
                "login_name": "bob",
                "email": "bob@example.com",
                "role": "member",
                "disabled_at": null,
                "shard_id": "local",
                "collection_enabled": false,
                "collection_disclosed_at": 1,
                "created_at": 1,
                "updated_at": 1
            }))
            .is_err()
        );
    }
}
