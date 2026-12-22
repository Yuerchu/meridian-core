//! Framework-free public IPC contracts shared between `meridian` (open-source
//! desktop/mobile clients) and `meridian-server`.
//!
//! Contract invariants (enforced mechanically by `contracts:check`):
//! - Every first-party `*Request` and `*Response` struct carries
//!   `#[serde(deny_unknown_fields)]` and uses Rust-first `snake_case` wire keys.
//! - Every monetary value uses [`crate::decimal::Decimal`] (canonical base-10
//!   JSON string; never floating-point).
//! - Nullable request keys use [`RequiredNullable`] so omission is a decode
//!   error rather than a silent alias for `null`.
//! - Open-source `meridian_core::ipc` contains **zero** platform-specific
//!   channel adapter fields (zero OneBot / QQ / sticker / voice-corpus DTOs).

pub mod credits;
pub mod devices;
pub mod server_auth;

pub use crate::events::deserialize_required_nullable;
pub use crate::util::double_option;

/// A nullable field that must still be present in the request object.
///
/// Plain `Option<T>` makes serde treat an omitted key and an explicit `null` as
/// the same value. First-party Meridian IPC contracts treat omission as a
/// malformed DTO rather than a second spelling of `null`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequiredNullable<T>(pub Option<T>);

impl<T> RequiredNullable<T> {
    pub fn into_option(self) -> Option<T> {
        self.0
    }

    pub fn as_ref(&self) -> Option<&T> {
        self.0.as_ref()
    }
}

impl<T> From<Option<T>> for RequiredNullable<T> {
    fn from(value: Option<T>) -> Self {
        Self(value)
    }
}

impl<T> serde::Serialize for RequiredNullable<T>
where
    T: serde::Serialize,
{
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        self.0.serialize(serializer)
    }
}

impl<'de, T> serde::Deserialize<'de> for RequiredNullable<T>
where
    T: serde::de::DeserializeOwned,
{
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = <serde_json::Value as serde::Deserialize>::deserialize(deserializer)?;
        if value.is_null() {
            Ok(Self(None))
        } else {
            serde_json::from_value(value)
                .map(Some)
                .map(Self)
                .map_err(serde::de::Error::custom)
        }
    }
}

/// Deserializer helper for three-state clearable fields on partial `update_*`
/// requests: omitted -> `None` (unchanged), `null` -> `Some(RequiredNullable(None))`
/// (clear), value -> `Some(RequiredNullable(Some(v)))` (set).
pub fn patch_nullable<'de, D, T>(deserializer: D) -> Result<Option<RequiredNullable<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    <RequiredNullable<T> as serde::Deserialize>::deserialize(deserializer).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::{Deserialize, Serialize};
    use serde_json::json;

    #[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct SampleRequest {
        note: RequiredNullable<String>,
    }

    #[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct SampleUpdateRequest {
        #[serde(default, deserialize_with = "patch_nullable")]
        label: Option<RequiredNullable<String>>,
    }

    #[test]
    fn required_nullable_distinguishes_omitted_from_explicit_null() {
        let omitted = serde_json::from_value::<SampleRequest>(json!({}));
        assert!(omitted.is_err(), "omitted RequiredNullable key must fail");

        let explicit_null: SampleRequest = serde_json::from_value(json!({"note": null})).unwrap();
        assert_eq!(explicit_null.note, RequiredNullable(None));
        assert_eq!(serde_json::to_value(&explicit_null).unwrap(), json!({"note": null}));

        let present: SampleRequest = serde_json::from_value(json!({"note": "hello"})).unwrap();
        assert_eq!(present.note.as_ref().map(String::as_str), Some("hello"));
        assert_eq!(present.note.into_option().as_deref(), Some("hello"));
    }

    #[test]
    fn patch_nullable_supports_three_states() {
        let omitted: SampleUpdateRequest = serde_json::from_value(json!({})).unwrap();
        assert_eq!(omitted.label, None);

        let cleared: SampleUpdateRequest = serde_json::from_value(json!({"label": null})).unwrap();
        assert_eq!(cleared.label, Some(RequiredNullable(None)));

        let set: SampleUpdateRequest = serde_json::from_value(json!({"label": "work"})).unwrap();
        assert_eq!(set.label, Some(RequiredNullable(Some("work".to_string()))));
    }
}
