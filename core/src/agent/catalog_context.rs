//! The skill and sub-agent catalogs, frozen into the history the way the
//! checklist is.
//!
//! Both used to ride inside tool definitions: `load_skill`'s description
//! listed every bound skill and its `skill_name` carried an `enum` of them;
//! `run_agent`'s description carried the model roster, prices included, and
//! its `model` an `enum` — or no `model` property at all when the roster was
//! empty. Installing a skill or changing a price therefore rewrote a
//! definition the model had already been sent, and a declared definition is
//! never rewritten (`conversation_tools`). The definitions are static now and
//! the catalogs are `role="context"` rows: written when, and only when, a
//! catalog differs from the most recent frozen one of its kind on the live
//! path, and replayed from there byte for byte.
//!
//! The rules are the checklist's (`todo_context`): no frozen row on the live
//! path means write the full block, which covers compaction and trimming; a
//! catalog that has emptied since its last frozen row writes a cleared marker
//! once. The engine writes these at the start of a turn, after whatever the
//! caller has already persisted, so every runner — desktop, sub-agent,
//! reviewer — gets them the same way.

use crate::db::entity::message as message_entity;

const SOURCE_TAG: &str = "catalog";

/// Which catalog a row carries. The order here is the order rows are written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogKind {
    Skills,
    SubAgents,
    DeferredTools,
}

impl CatalogKind {
    const ALL: [Self; 3] = [Self::Skills, Self::SubAgents, Self::DeferredTools];

    fn tag(self) -> &'static str {
        match self {
            Self::Skills => "skills",
            Self::SubAgents => "sub_agents",
            Self::DeferredTools => "deferred_tools",
        }
    }

    /// Sent once when a frozen catalog has since emptied. Never empty (Kimi
    /// refuses empty text) and never changing (it is replayed).
    fn cleared(self) -> &'static str {
        match self {
            Self::Skills => "<available_skills>\nNo skills are available any more.\n</available_skills>",
            Self::SubAgents => {
                "<sub_agent_models>\nNo models are available to sub-agents any more; omit `model` to use the default.\n</sub_agent_models>"
            }
            Self::DeferredTools => "<deferred_tools>\nNo tools are deferred any more.\n</deferred_tools>",
        }
    }
}

/// One catalog as this turn's configuration renders it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Catalog {
    /// Could not be read this turn. Not "empty": an empty answer would write
    /// the cleared marker and tell the model the catalog is gone when only the
    /// read failed. Nothing is written for it.
    Unread,
    /// Nothing in it, or a catalog this runner does not offer.
    #[default]
    Empty,
    Block(String),
}

/// The catalogs as this turn's configuration renders them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Catalogs {
    pub skills: Catalog,
    pub sub_agents: Catalog,
    /// Which groups of deferred tools exist and how many each holds. A search
    /// with an empty query lists only the first page, so without this a whole
    /// MCP server added later can be invisible. It used to be appended to the
    /// search tool's own description, which rewrote a sent definition.
    pub deferred_tools: Catalog,
}

impl Catalogs {
    fn get(&self, kind: CatalogKind) -> &Catalog {
        match kind {
            CatalogKind::Skills => &self.skills,
            CatalogKind::SubAgents => &self.sub_agents,
            CatalogKind::DeferredTools => &self.deferred_tools,
        }
    }
}

/// The `<deferred_tools>` block for these deferred tool names: groups (an MCP
/// server, or `other`) and counts, sorted, so the same set renders the same
/// bytes. `Empty` when nothing is deferred.
pub fn deferred_tools_catalog<'a>(names: impl IntoIterator<Item = &'a String>) -> Catalog {
    let mut groups: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
    for name in names {
        let group = name
            .strip_prefix("mcp__")
            .and_then(|rest| rest.split("__").next())
            .unwrap_or("other");
        *groups.entry(group).or_insert(0) += 1;
    }
    if groups.is_empty() {
        return Catalog::Empty;
    }
    let summary: Vec<String> = groups
        .iter()
        .map(|(group, count)| format!("{group} ({count})"))
        .collect();
    Catalog::Block(format!(
        "<deferred_tools>\nMore tools are available through tool search, by group: {}.\n</deferred_tools>",
        summary.join(", ")
    ))
}

/// A catalog block to send this turn and freeze into the history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogInjection {
    pub kind: CatalogKind,
    pub text: String,
    /// The cleared marker rather than a catalog.
    pub cleared: bool,
}

impl CatalogInjection {
    /// `catalog|skills`, `catalog|sub_agents`, or either with `|none`.
    pub fn source(&self) -> String {
        let tag = self.kind.tag();
        if self.cleared {
            format!("{SOURCE_TAG}|{tag}|none")
        } else {
            format!("{SOURCE_TAG}|{tag}")
        }
    }
}

/// `Ok(None)` for a source that is not ours, an error for one that claims to
/// be and is malformed: skipping a row this module cannot read would re-send a
/// block the model already has.
fn parse_source(source: &str) -> Result<Option<(CatalogKind, bool)>, String> {
    let mut parts = source.split('|');
    if parts.next() != Some(SOURCE_TAG) {
        return Ok(None);
    }
    let kind = match parts.next() {
        Some("skills") => CatalogKind::Skills,
        Some("sub_agents") => CatalogKind::SubAgents,
        Some("deferred_tools") => CatalogKind::DeferredTools,
        _ => return Err(format!("unrecognised catalog context source '{source}'")),
    };
    match (parts.next(), parts.next()) {
        (None, None) => Ok(Some((kind, false))),
        (Some("none"), None) => Ok(Some((kind, true))),
        _ => Err(format!("unrecognised catalog context source '{source}'")),
    }
}

/// The most recent frozen row of `kind` on the live path, as (cleared, text).
fn prior(live: &[message_entity::Model], kind: CatalogKind) -> Result<Option<(bool, &str)>, String> {
    for row in live.iter().rev() {
        if row.role != "context" {
            continue;
        }
        let Some(source) = row.source.as_deref() else {
            continue;
        };
        if let Some((found, cleared)) = parse_source(source)?
            && found == kind
        {
            return Ok(Some((cleared, row.content.as_str())));
        }
    }
    Ok(None)
}

/// What to freeze this turn, in write order. Compares as bytes, trimmed the
/// way they are sent, so "unchanged" is exactly "the model already has this".
pub fn plan(live: &[message_entity::Model], catalogs: &Catalogs) -> Result<Vec<CatalogInjection>, String> {
    let mut out = Vec::new();
    for kind in CatalogKind::ALL {
        let now = match catalogs.get(kind) {
            Catalog::Unread => continue,
            Catalog::Empty => None,
            Catalog::Block(text) => Some(text.trim()).filter(|text| !text.is_empty()),
        };
        let injection = match (prior(live, kind)?, now) {
            (None, None) | (Some((true, _)), None) => None,
            (None, Some(text)) => Some((text.to_owned(), false)),
            (Some((_, before)), Some(text)) => (before != text).then(|| (text.to_owned(), false)),
            (Some((false, _)), None) => Some((kind.cleared().to_owned(), true)),
        };
        if let Some((text, cleared)) = injection {
            out.push(CatalogInjection { kind, text, cleared });
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(source: &str, content: &str) -> message_entity::Model {
        message_entity::Model {
            role: "context".into(),
            source: Some(source.into()),
            ..crate::db::sea::ops::message::new_row("m", "c1", "context", content, 1)
        }
    }

    fn catalogs(skills: Option<&str>, sub_agents: Option<&str>) -> Catalogs {
        let one = |text: Option<&str>| text.map_or(Catalog::Empty, |t| Catalog::Block(t.to_owned()));
        Catalogs {
            skills: one(skills),
            sub_agents: one(sub_agents),
            deferred_tools: Catalog::Empty,
        }
    }

    #[test]
    fn a_first_catalog_is_written_in_full_and_in_order() {
        let planned = plan(
            &[],
            &catalogs(Some("<available_skills>a</available_skills>"), Some("<m>x</m>")),
        )
        .unwrap();
        let shape: Vec<_> = planned.iter().map(|i| (i.kind, i.source())).collect();
        assert_eq!(
            shape,
            [
                (CatalogKind::Skills, "catalog|skills".to_owned()),
                (CatalogKind::SubAgents, "catalog|sub_agents".to_owned()),
            ]
        );
    }

    #[test]
    fn an_unchanged_catalog_is_not_sent_again() {
        let live = [row("catalog|skills", "<s>a</s>")];
        assert!(plan(&live, &catalogs(Some("  <s>a</s>\n"), None)).unwrap().is_empty());
    }

    #[test]
    fn a_changed_catalog_is_sent_whole() {
        let live = [row("catalog|skills", "<s>a</s>")];
        let planned = plan(&live, &catalogs(Some("<s>a, b</s>"), None)).unwrap();
        assert_eq!(planned.len(), 1);
        assert_eq!(planned[0].text, "<s>a, b</s>");
    }

    #[test]
    fn an_emptied_catalog_is_cleared_once() {
        let live = [row("catalog|sub_agents", "<m>x</m>")];
        let planned = plan(&live, &catalogs(None, None)).unwrap();
        assert_eq!(planned.len(), 1);
        assert!(planned[0].cleared);
        assert_eq!(planned[0].source(), "catalog|sub_agents|none");
        let after = [
            row("catalog|sub_agents", "<m>x</m>"),
            row(&planned[0].source(), &planned[0].text),
        ];
        assert!(plan(&after, &catalogs(None, None)).unwrap().is_empty());
    }

    #[test]
    fn an_unread_catalog_writes_nothing_not_the_cleared_marker() {
        let live = [row("catalog|skills", "<s>a</s>")];
        let unread = Catalogs {
            skills: Catalog::Unread,
            sub_agents: Catalog::Empty,
            deferred_tools: Catalog::Empty,
        };
        assert!(plan(&live, &unread).unwrap().is_empty());
    }

    #[test]
    fn the_latest_row_of_each_kind_is_the_one_compared() {
        let live = [
            row("catalog|skills", "<s>old</s>"),
            row("todo|list", "<todo_list/>"),
            row("catalog|skills", "<s>new</s>"),
        ];
        assert!(plan(&live, &catalogs(Some("<s>new</s>"), None)).unwrap().is_empty());
    }

    #[test]
    fn every_deferred_group_is_named_however_many_tools_there_are() {
        let names: Vec<String> = (0..30)
            .map(|i| format!("mcp__alpha__t{i}"))
            .chain(["mcp__zeta__late".to_owned(), "custom_thing".to_owned()])
            .collect();
        let Catalog::Block(block) = deferred_tools_catalog(&names) else {
            panic!("thirty-two deferred tools render a block");
        };
        assert!(block.contains("alpha (30), other (1), zeta (1)"), "{block}");
        let reversed: Vec<String> = names.iter().rev().cloned().collect();
        assert_eq!(deferred_tools_catalog(&reversed), Catalog::Block(block));
        assert_eq!(deferred_tools_catalog(&Vec::<String>::new()), Catalog::Empty);
    }

    #[test]
    fn a_malformed_catalog_source_is_an_error_not_a_skip() {
        let live = [row("catalog|skills|maybe", "<s>a</s>")];
        assert!(plan(&live, &catalogs(Some("<s>a</s>"), None)).is_err());
        let live = [row("catalog|plugins", "<p/>")];
        assert!(plan(&live, &catalogs(None, None)).is_err());
    }
}
