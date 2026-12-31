//! Shared IPC contracts for global secret reads, writes, and deletions.

use std::fmt;

use serde::Deserialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum SecretKey {
    #[serde(rename = "REMOTE_TOKEN")]
    RemoteToken,
}

impl SecretKey {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RemoteToken => "REMOTE_TOKEN",
        }
    }
}

#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretUpsertRequest {
    pub key: SecretKey,
    pub value: String,
}

impl fmt::Debug for SecretUpsertRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretUpsertRequest")
            .field("key", &self.key)
            .field("value", &"[REDACTED]")
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretReadRequest {
    pub key: SecretKey,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretDeleteRequest {
    pub key: SecretKey,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn secret_requests_enforce_declared_keys_and_strict_fields() {
        let valid_read = json!({ "key": "REMOTE_TOKEN" });
        assert!(serde_json::from_value::<SecretReadRequest>(valid_read.clone()).is_ok());

        let mut extra_read = valid_read;
        extra_read["legacy"] = json!(true);
        assert!(serde_json::from_value::<SecretReadRequest>(extra_read).is_err());
        assert!(serde_json::from_value::<SecretReadRequest>(json!({ "key": "MY_KEY" })).is_err());

        let valid_upsert = json!({
            "key": "REMOTE_TOKEN",
            "value": "token-value"
        });
        assert!(serde_json::from_value::<SecretUpsertRequest>(valid_upsert.clone()).is_ok());

        let mut missing_val = valid_upsert;
        missing_val.as_object_mut().unwrap().remove("value");
        assert!(serde_json::from_value::<SecretUpsertRequest>(missing_val).is_err());
    }

    #[test]
    fn secret_upsert_request_redacts_value_in_debug() {
        let sentinel = "SENTINEL_SECRET_VALUE_90123";
        let req = SecretUpsertRequest {
            key: SecretKey::RemoteToken,
            value: sentinel.into(),
        };
        let rendered = format!("{req:?} {req:#?}");
        assert!(!rendered.contains(sentinel));
        assert!(rendered.contains("[REDACTED]"));
        assert!(rendered.contains("RemoteToken"));
    }
}
