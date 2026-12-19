//! The names tools go by on the wire.
//!
//! A declaration is never rewritten (`conversation_tools`), so a tool whose
//! definition changes is declared again under a new wire name, and the model
//! calls it by that name. This module decides those names. They are kept to
//! the subset every provider accepts — `[A-Za-z0-9_-]`, starting with a letter
//! or `_` (Gemini's rule), at most 64 characters (OpenAI's) — and a name is only ever *allocated*:
//! what tool a wire name stands for is recorded with the declaration, never
//! recovered by taking a suffix back off.

use std::collections::HashSet;

use sha2::{Digest, Sha256};

use crate::provider::TOOL_SEARCH_CALL_SENTINEL;

/// The longest wire name any provider accepts.
pub const MAX_WIRE_NAME: usize = 64;

/// Names the disclosure helpers own. Another tool may not take one, even as
/// its first version: a call to `call_tool` has to mean the gateway, and
/// `__tool_search__` is what Responses native search replays as.
pub const RESERVED: &[&str] = &["search_tools", "call_tool", TOOL_SEARCH_CALL_SENTINEL];

/// Hex digits of the digest kept when a name has to be shortened.
const DIGEST_CHARS: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ToolNameError {
    #[error("tool name is empty")]
    Empty,
    #[error("tool name `{0}` is reserved for the tool disclosure helpers")]
    Reserved(String),
    #[error("wire name `{wire}` for `{tool}` is already declared in this conversation")]
    Collision { tool: String, wire: String },
}

/// Whether `name` is in the subset every provider accepts.
pub fn is_valid_wire_name(name: &str) -> bool {
    name.len() <= MAX_WIRE_NAME
        && name
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// The wire name for the `version`th declaration (1 for the first) of
/// `tool_name`, which must not be one of `taken`.
///
/// The first version keeps the tool's own name when that name is already
/// valid, so nothing changes on the wire for a conversation that never sees a
/// definition change. Later versions add `_v<N>`. A name too long for the
/// suffix is cut and given a digest of the full tool name, so two long names
/// sharing a prefix still come out different — deterministically, so the same
/// inputs give the same name on every machine. A name that would clash with
/// one already declared is an error rather than a silent rename: the caller
/// decides, and nothing already declared is touched.
pub fn allocate(tool_name: &str, version: u32, taken: &HashSet<String>) -> Result<String, ToolNameError> {
    if tool_name.is_empty() {
        return Err(ToolNameError::Empty);
    }
    if RESERVED.contains(&tool_name) {
        return Err(ToolNameError::Reserved(tool_name.to_owned()));
    }
    let base = sanitize(tool_name);
    let suffix = if version <= 1 {
        String::new()
    } else {
        format!("_v{version}")
    };
    let plain = format!("{base}{suffix}");
    // A name that had to be rewritten keeps its digest in every version: two
    // tools that sanitise to the same text (`a.b`, `a_b`) must not meet at
    // `a_b_v2`.
    let wire = if plain.len() <= MAX_WIRE_NAME && base == tool_name {
        plain
    } else {
        let digest = digest(tool_name);
        let room = MAX_WIRE_NAME - suffix.len() - DIGEST_CHARS - 1;
        let cut: String = base.chars().take(room).collect();
        format!("{cut}_{digest}{suffix}")
    };
    debug_assert!(is_valid_wire_name(&wire), "allocated an invalid wire name {wire}");
    if RESERVED.contains(&wire.as_str()) || taken.contains(&wire) {
        return Err(ToolNameError::Collision {
            tool: tool_name.to_owned(),
            wire,
        });
    }
    Ok(wire)
}

fn sanitize(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 1);
    if !name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') {
        out.push('_');
    }
    out.extend(name.chars().map(|c| {
        if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
            c
        } else {
            '_'
        }
    }));
    out
}

fn digest(name: &str) -> String {
    let hash = Sha256::digest(name.as_bytes());
    hash.iter().take(DIGEST_CHARS / 2).map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn none() -> HashSet<String> {
        HashSet::new()
    }

    #[test]
    fn a_valid_name_is_its_own_first_version() {
        assert_eq!(allocate("read_file", 1, &none()).unwrap(), "read_file");
        assert_eq!(
            allocate("mcp__github__list-issues", 1, &none()).unwrap(),
            "mcp__github__list-issues"
        );
    }

    #[test]
    fn later_versions_get_a_suffix() {
        assert_eq!(allocate("read_file", 2, &none()).unwrap(), "read_file_v2");
        assert_eq!(allocate("read_file", 13, &none()).unwrap(), "read_file_v13");
    }

    #[test]
    fn a_long_name_is_shortened_the_same_way_every_time() {
        let long = format!("mcp__{}__{}", "s".repeat(40), "tool".repeat(10));
        let first = allocate(&long, 1, &none()).unwrap();
        assert!(is_valid_wire_name(&first), "{first}");
        assert_eq!(first, allocate(&long, 1, &none()).unwrap());
        let second = allocate(&long, 2, &none()).unwrap();
        assert!(is_valid_wire_name(&second) && second.ends_with("_v2"), "{second}");
    }

    #[test]
    fn long_names_sharing_a_prefix_stay_apart() {
        let prefix = "mcp__server__".to_owned() + &"x".repeat(60);
        let a = allocate(&format!("{prefix}_alpha"), 1, &none()).unwrap();
        let b = allocate(&format!("{prefix}_beta"), 1, &none()).unwrap();
        assert_ne!(a, b);
    }

    #[test]
    fn a_name_outside_the_subset_is_mapped_into_it() {
        let wire = allocate("mcp__s__a.b", 1, &none()).unwrap();
        assert!(is_valid_wire_name(&wire), "{wire}");
        assert_ne!(
            wire, "mcp__s__a_b",
            "a changed name carries a digest, so it cannot pass for another tool"
        );
    }

    #[test]
    fn names_that_sanitise_alike_stay_apart_in_every_version() {
        let mut taken = HashSet::new();
        for version in 1..=3 {
            for tool in ["mcp__s__a.b", "mcp__s__a_b"] {
                let wire = allocate(tool, version, &taken).unwrap();
                assert!(is_valid_wire_name(&wire), "{wire}");
                assert!(taken.insert(wire), "{tool} v{version} reused a name");
            }
        }
    }

    #[test]
    fn a_name_must_start_with_a_letter_or_underscore() {
        assert!(!is_valid_wire_name("1lookup"));
        assert!(!is_valid_wire_name("-lookup"));
        assert!(is_valid_wire_name("_lookup"));
        for tool in ["1lookup", "-lookup", &format!("9{}", "x".repeat(70))] {
            let wire = allocate(tool, 1, &none()).unwrap();
            assert!(is_valid_wire_name(&wire), "{tool} -> {wire}");
            assert_ne!(wire, format!("_{tool}"), "a rewritten name carries a digest");
        }
    }

    #[test]
    fn a_clash_is_refused_not_renamed() {
        let taken = HashSet::from(["read_file_v2".to_owned()]);
        assert_eq!(
            allocate("read_file", 2, &taken),
            Err(ToolNameError::Collision {
                tool: "read_file".into(),
                wire: "read_file_v2".into(),
            })
        );
    }

    #[test]
    fn the_helpers_names_are_not_for_anyone_else() {
        assert_eq!(
            allocate("call_tool", 1, &none()),
            Err(ToolNameError::Reserved("call_tool".into()))
        );
        assert_eq!(
            allocate(TOOL_SEARCH_CALL_SENTINEL, 1, &none()),
            Err(ToolNameError::Reserved(TOOL_SEARCH_CALL_SENTINEL.into()))
        );
        assert_eq!(allocate("", 1, &none()), Err(ToolNameError::Empty));
    }
}
