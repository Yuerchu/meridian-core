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

pub mod approval;
pub mod assistant;
pub mod chat;
pub mod composer_draft;
pub mod conversation;
pub mod credits;
pub mod devices;
pub mod dream;
pub mod mcp;
pub mod media_gen;
pub mod memory;
pub mod message;
pub mod model_config;
pub mod preference;
pub mod project;
pub mod provider;
pub mod queue;
pub mod secret;
pub mod server_auth;
pub mod skill;
pub mod sub_agent;
pub mod todo;
pub mod usage;

pub use crate::events::deserialize_required_nullable;
pub use crate::util::double_option;

/// A signed 64-bit integer carried across JSON IPC as a canonical base-10
/// string (`"0"`, `"42"`, `"-9223372036854775808"`, `"9223372036854775807"`).
///
/// JavaScript `JSON.parse` decodes JSON numbers as IEEE-754 doubles, which
/// silently lose precision outside `±(2^53 - 1)` (for example,
/// `9007199254740993` rounds to `9007199254740992`). Carrying 64-bit integer
/// values as canonical base-10 strings keeps Rust internals typed as `i64`
/// while preserving every bit across the JSON wire boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct I64String(i64);

impl I64String {
    pub const fn new(value: i64) -> Self {
        Self(value)
    }

    pub const fn get(self) -> i64 {
        self.0
    }

    /// Parse a canonical base-10 signed 64-bit integer string.
    ///
    /// Rejects leading zeros (`"01"`, `"-01"`), negative zero (`"-0"`),
    /// explicit plus signs (`"+1"`), whitespace, decimals/exponents, and values
    /// outside `i64::MIN..=i64::MAX`.
    pub fn parse_canonical(raw: &str) -> Result<Self, String> {
        let is_canonical = if raw == "0" {
            true
        } else {
            let digits = raw.strip_prefix('-').unwrap_or(raw);
            let mut bytes = digits.bytes();
            matches!(bytes.next(), Some(b'1'..=b'9')) && bytes.all(|b| b.is_ascii_digit())
        };
        if !is_canonical {
            return Err(format!("expected canonical base-10 i64 string, got `{raw}`"));
        }
        raw.parse::<i64>()
            .map(Self)
            .map_err(|_| format!("i64 string `{raw}` is out of signed 64-bit integer range"))
    }
}

impl std::fmt::Display for I64String {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl From<i64> for I64String {
    fn from(value: i64) -> Self {
        Self(value)
    }
}

impl From<I64String> for i64 {
    fn from(value: I64String) -> Self {
        value.0
    }
}

impl serde::Serialize for I64String {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.0.to_string())
    }
}

impl<'de> serde::Deserialize<'de> for I64String {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct I64StringVisitor;

        impl serde::de::Visitor<'_> for I64StringVisitor {
            type Value = I64String;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a canonical base-10 signed 64-bit integer string")
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                I64String::parse_canonical(value).map_err(E::custom)
            }
        }

        deserializer.deserialize_str(I64StringVisitor)
    }
}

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
/// requests:
/// - omitted -> `None` (unchanged)
/// - `null` -> `Some(RequiredNullable(None))` (clear)
/// - value -> `Some(RequiredNullable(Some(v)))` (set)
///
/// Fields using this helper MUST carry the full attribute triad so all three
/// states round-trip losslessly (without `skip_serializing_if`, `None` would
/// serialize as `null` and silently turn "unchanged" into "clear"):
///
/// ```rust,ignore
/// #[serde(
///     default,
///     skip_serializing_if = "Option::is_none",
///     deserialize_with = "patch_nullable"
/// )]
/// pub label: Option<RequiredNullable<String>>,
/// ```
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
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "patch_nullable"
        )]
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
        let omitted_wire = json!({});
        let omitted: SampleUpdateRequest = serde_json::from_value(omitted_wire.clone()).unwrap();
        assert_eq!(omitted.label, None);
        let omitted_encoded = serde_json::to_value(&omitted).unwrap();
        assert_eq!(omitted_encoded, omitted_wire);
        let omitted_round_trip: SampleUpdateRequest = serde_json::from_value(omitted_encoded).unwrap();
        assert_eq!(omitted_round_trip, omitted);

        let cleared_wire = json!({"label": null});
        let cleared: SampleUpdateRequest = serde_json::from_value(cleared_wire.clone()).unwrap();
        assert_eq!(cleared.label, Some(RequiredNullable(None)));
        let cleared_encoded = serde_json::to_value(&cleared).unwrap();
        assert_eq!(cleared_encoded, cleared_wire);
        let cleared_round_trip: SampleUpdateRequest = serde_json::from_value(cleared_encoded).unwrap();
        assert_eq!(cleared_round_trip, cleared);

        let set_wire = json!({"label": "work"});
        let set: SampleUpdateRequest = serde_json::from_value(set_wire.clone()).unwrap();
        assert_eq!(set.label, Some(RequiredNullable(Some("work".to_string()))));
        let set_encoded = serde_json::to_value(&set).unwrap();
        assert_eq!(set_encoded, set_wire);
        let set_round_trip: SampleUpdateRequest = serde_json::from_value(set_encoded).unwrap();
        assert_eq!(set_round_trip, set);
    }

    #[test]
    fn i64_string_round_trips_full_range_and_rejects_numbers_and_non_canonical_strings() {
        let cases = [
            (i64::MIN, "-9223372036854775808"),
            (i64::MAX, "9223372036854775807"),
            ((1_i64 << 53) + 1, "9007199254740993"),
            (0, "0"),
            (42, "42"),
            (-42, "-42"),
        ];
        for (value, expected_str) in cases {
            let wrapped = I64String::new(value);
            assert_eq!(wrapped.get(), value);
            assert_eq!(wrapped.to_string(), expected_str);
            let encoded = serde_json::to_string(&wrapped).unwrap();
            assert_eq!(encoded, format!("\"{expected_str}\""));
            let decoded: I64String = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded, wrapped);
            assert_eq!(i64::from(decoded), value);
        }

        for raw_number in [
            "0",
            "42",
            "9007199254740993",
            "9223372036854775807",
            "-9223372036854775808",
        ] {
            assert!(
                serde_json::from_str::<I64String>(raw_number).is_err(),
                "raw JSON number {raw_number} must be rejected"
            );
        }

        for bad_string in [
            "",
            "-",
            "-0",
            "+1",
            "00",
            "01",
            "-01",
            " 42",
            "42 ",
            "42.0",
            "1e5",
            "9223372036854775808",
            "-9223372036854775809",
        ] {
            let wire = serde_json::to_string(bad_string).unwrap();
            assert!(
                serde_json::from_str::<I64String>(&wire).is_err(),
                "non-canonical or out-of-range string {bad_string:?} must be rejected"
            );
        }
    }
}
