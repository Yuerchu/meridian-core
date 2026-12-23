//! Shared IPC contracts for edge device enrollment, listing, renaming,
//! root allowlists, and revocation.
//!
//! Strictly platform-neutral (zero OneBot / channel-specific flags).

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::ipc::deserialize_required_nullable;

/// Request to mint a single-use device enrollment code (`create_device_enroll`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceEnrollCreateRequest {
    pub device_name: String,
    pub allow_computer: bool,
}

/// Response from `create_device_enroll`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceEnrollCreateResponse {
    pub code: String,
    pub device_name: String,
    pub expires_at: i64,
}

impl fmt::Debug for DeviceEnrollCreateResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceEnrollCreateResponse")
            .field("code", &"[REDACTED]")
            .field("device_name", &self.device_name)
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

/// Request to redeem a single-use enrollment code for a device token (`enroll_device`).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceEnrollRequest {
    pub enroll_code: String,
}

impl fmt::Debug for DeviceEnrollRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceEnrollRequest")
            .field("enroll_code", &"[REDACTED]")
            .finish()
    }
}

/// Enrolled device snapshot exposed over IPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceInfoResponse {
    pub id: String,
    pub user_id: String,
    pub name: String,
    pub enrolled_roots: Vec<String>,
    pub allow_computer: bool,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub revoked_at: Option<i64>,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub last_seen_at: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Unpaginated response for `list_devices`.
pub type DeviceListResponse = Vec<DeviceInfoResponse>;

/// Response from `enroll_device` carrying the newly issued device bearer token.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceEnrollResponse {
    pub device: DeviceInfoResponse,
    pub device_token: String,
}

impl fmt::Debug for DeviceEnrollResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceEnrollResponse")
            .field("device", &self.device)
            .field("device_token", &"[REDACTED]")
            .finish()
    }
}

/// Request to rename an enrolled device (`rename_device`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceRenameRequest {
    pub device_id: String,
    pub name: String,
}

/// Request to replace a device's allowed workspace root paths (`set_device_roots`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceRootsSetRequest {
    pub device_id: String,
    pub roots: Vec<String>,
}

/// Request to revoke an enrolled device (`unenroll_device`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceUnenrollRequest {
    pub device_id: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn device_contracts_reject_unknown_and_channel_specific_fields() {
        let req: DeviceEnrollCreateRequest = serde_json::from_value(json!({
            "device_name": "Workstation",
            "allow_computer": false
        }))
        .unwrap();
        assert_eq!(req.device_name, "Workstation");
        assert!(!req.allow_computer);

        // Open-source device contracts MUST reject closed-source channel flags.
        assert!(
            serde_json::from_value::<DeviceEnrollCreateRequest>(json!({
                "device_name": "Workstation",
                "allow_computer": false,
                "allow_onebot": true
            }))
            .is_err()
        );

        let device = DeviceInfoResponse {
            id: "dev_1".into(),
            user_id: "u_1".into(),
            name: "Workstation".into(),
            enrolled_roots: vec!["/srv/work".into()],
            allow_computer: true,
            revoked_at: None,
            last_seen_at: Some(1_700_000_000_000),
            created_at: 1_700_000_000_000,
            updated_at: 1_700_000_000_000,
        };
        let encoded = serde_json::to_value(&device).unwrap();
        assert_eq!(encoded["revoked_at"], serde_json::Value::Null);
        let decoded: DeviceInfoResponse = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, device);

        // Omitting revoked_at must fail.
        assert!(
            serde_json::from_value::<DeviceInfoResponse>(json!({
                "id": "dev_1",
                "user_id": "u_1",
                "name": "Workstation",
                "enrolled_roots": [],
                "allow_computer": false,
                "last_seen_at": null,
                "created_at": 1,
                "updated_at": 1
            }))
            .is_err()
        );
    }

    #[test]
    fn secret_bearing_device_dtos_redact_secrets_in_debug() {
        let enroll_code_sentinel = "SENTINEL_DEVICE_ENROLL_CODE_98765";
        let redeem_code_sentinel = "SENTINEL_DEVICE_REDEEM_CODE_54321";
        let token_sentinel = "SENTINEL_DEVICE_BEARER_TOKEN_11223";

        let created = DeviceEnrollCreateResponse {
            code: enroll_code_sentinel.into(),
            device_name: "Workstation".into(),
            expires_at: 1_700_000_000_000,
        };
        let created_dbg = format!("{created:?} {created:#?}");
        assert!(!created_dbg.contains(enroll_code_sentinel));
        assert!(created_dbg.contains("[REDACTED]"));
        assert!(created_dbg.contains("Workstation"));

        let enroll_req = DeviceEnrollRequest {
            enroll_code: redeem_code_sentinel.into(),
        };
        let enroll_req_dbg = format!("{enroll_req:?} {enroll_req:#?}");
        assert!(!enroll_req_dbg.contains(redeem_code_sentinel));
        assert!(enroll_req_dbg.contains("[REDACTED]"));

        let enroll_res = DeviceEnrollResponse {
            device: DeviceInfoResponse {
                id: "dev_1".into(),
                user_id: "u_1".into(),
                name: "Workstation".into(),
                enrolled_roots: vec!["/srv/work".into()],
                allow_computer: true,
                revoked_at: None,
                last_seen_at: None,
                created_at: 1,
                updated_at: 1,
            },
            device_token: token_sentinel.into(),
        };
        let enroll_res_dbg = format!("{enroll_res:?} {enroll_res:#?}");
        assert!(!enroll_res_dbg.contains(token_sentinel));
        assert!(enroll_res_dbg.contains("[REDACTED]"));
        assert!(enroll_res_dbg.contains("dev_1"));
    }
}
