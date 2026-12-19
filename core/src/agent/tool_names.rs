//! The names tools go by on the wire.
//!
//! A declaration is never rewritten (`conversation_tools`), so a tool whose
//! definition changes is declared again under a new wire name, and the model
//! calls it by that name. This module decides those names. They are kept to
//! the subset every provider accepts — `[A-Za-z0-9_-]`, at most 64 characters,
//! OpenAI's limit being the strictest — and a name is only ever *allocated*:
//! what tool a wire name stands for is recorded with the declaration, never
//! recovered by taking a suffix back off.

use std::collections::HashSet;

use sha2::{Digest, Sha256};

/// The longest wire name any provider accepts.
pub const MAX_WIRE_NAME: usize = 64;

/// Names the disclosure helpers own. Another tool may not take one, even as
/// its first version: a call to `call_tool` has to mean the gateway.
pub const RESERVED: &[&str] = &["search_tools", "call_tool"];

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
    !name.is_empty()
        && name.len() <= MAX_WIRE_NAME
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
    let wire = if plain.len() <= MAX_WIRE_NAME && (version > 1 || base == tool_name) {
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
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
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
        assert_eq!(allocate("", 1, &none()), Err(ToolNameError::Empty));
    }
}
