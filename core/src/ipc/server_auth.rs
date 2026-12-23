//! Shared IPC contracts for server login sessions, invite management,
//! account snapshots, and collection disclosure/consent.

use std::fmt;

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
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerLoginRequest {
    pub login_name: String,
    pub password: String,
    pub label: RequiredNullable<String>,
}

impl fmt::Debug for ServerLoginRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServerLoginRequest")
            .field("login_name", &self.login_name)
            .field("password", &"[REDACTED]")
            .field("label", &self.label)
            .finish()
    }
}

/// Response from `login_server` and `redeem_invite`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerLoginResponse {
    pub token: String,
    pub expires_at: i64,
    pub user: ServerUserInfoResponse,
}

impl fmt::Debug for ServerLoginResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServerLoginResponse")
            .field("token", &"[REDACTED]")
            .field("expires_at", &self.expires_at)
            .field("user", &self.user)
            .finish()
    }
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
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InviteCreateResponse {
    pub code: String,
    pub role: ServerRole,
    pub max_uses: i32,
    pub expires_at: i64,
}

impl fmt::Debug for InviteCreateResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InviteCreateResponse")
            .field("code", &"[REDACTED]")
            .field("role", &self.role)
            .field("max_uses", &self.max_uses)
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

/// Request for `redeem_invite`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InviteRedeemRequest {
    pub code: String,
    pub login_name: String,
    pub password: String,
    pub collection_disclosed: bool,
    pub collection_enabled: bool,
    pub label: RequiredNullable<String>,
}

impl fmt::Debug for InviteRedeemRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InviteRedeemRequest")
            .field("code", &"[REDACTED]")
            .field("login_name", &self.login_name)
            .field("password", &"[REDACTED]")
            .field("collection_disclosed", &self.collection_disclosed)
            .field("collection_enabled", &self.collection_enabled)
            .field("label", &self.label)
            .finish()
    }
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

    #[test]
    fn secret_bearing_server_auth_dtos_redact_secrets_in_debug() {
        let login_pw_sentinel = "SENTINEL_LOGIN_PASSWORD_77889";
        let session_token_sentinel = "SENTINEL_SESSION_TOKEN_66554";
        let invite_code_sentinel = "SENTINEL_INVITE_CODE_44332";
        let redeem_code_sentinel = "SENTINEL_REDEEM_CODE_22110";
        let redeem_pw_sentinel = "SENTINEL_REDEEM_PASSWORD_99001";

        let login_req = ServerLoginRequest {
            login_name: "alice".into(),
            password: login_pw_sentinel.into(),
            label: RequiredNullable(Some("Desktop".into())),
        };
        let login_req_dbg = format!("{login_req:?} {login_req:#?}");
        assert!(!login_req_dbg.contains(login_pw_sentinel));
        assert!(login_req_dbg.contains("[REDACTED]"));
        assert!(login_req_dbg.contains("alice"));

        let login_res = ServerLoginResponse {
            token: session_token_sentinel.into(),
            expires_at: 1_700_000_000_000,
            user: ServerUserInfoResponse {
                id: "u_1".into(),
                login_name: "alice".into(),
                role: ServerRole::Member,
                disabled_at: None,
                shard_id: "local".into(),
                collection_enabled: false,
                collection_disclosed_at: Some(1),
                created_at: 1,
                updated_at: 1,
            },
        };
        let login_res_dbg = format!("{login_res:?} {login_res:#?}");
        assert!(!login_res_dbg.contains(session_token_sentinel));
        assert!(login_res_dbg.contains("[REDACTED]"));
        assert!(login_res_dbg.contains("alice"));

        let invite_res = InviteCreateResponse {
            code: invite_code_sentinel.into(),
            role: ServerRole::Member,
            max_uses: 3,
            expires_at: 1_700_000_000_000,
        };
        let invite_res_dbg = format!("{invite_res:?} {invite_res:#?}");
        assert!(!invite_res_dbg.contains(invite_code_sentinel));
        assert!(invite_res_dbg.contains("[REDACTED]"));
        assert!(invite_res_dbg.contains("Member"));

        let redeem_req = InviteRedeemRequest {
            code: redeem_code_sentinel.into(),
            login_name: "bob".into(),
            password: redeem_pw_sentinel.into(),
            collection_disclosed: true,
            collection_enabled: false,
            label: RequiredNullable(None),
        };
        let redeem_req_dbg = format!("{redeem_req:?} {redeem_req:#?}");
        assert!(!redeem_req_dbg.contains(redeem_code_sentinel));
        assert!(!redeem_req_dbg.contains(redeem_pw_sentinel));
        assert!(redeem_req_dbg.contains("[REDACTED]"));
        assert!(redeem_req_dbg.contains("bob"));
    }
}
