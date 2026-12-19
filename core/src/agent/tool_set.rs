//! A conversation's declared tools, frozen: what this turn sends, and the
//! notices that say what changed since the last one.
//!
//! The tools a request carries used to be rebuilt from live state every turn,
//! so a reconnecting MCP server, an edited custom tool or a plugin snapshot
//! rewrote definitions the model had already been sent — and Anthropic binds
//! a thinking block to the exact prefix it was produced under. Now the turn
//! asks for a set (`Desired`, what `turn_config::resolve` produced) and
//! [`reconcile`] answers with what the ledger (`conversation_tools`) already
//! holds, plus whatever must be appended to it:
//!
//! - a tool that is new is **declared at the end, deferred**, and announced by
//!   a frozen `role="context"` row (`tools|<epoch>|add|<name>`);
//! - a tool no longer wanted keeps its declaration and is announced as gone
//!   (`tools|<epoch>|remove|<name>`); it is no longer offered, so a call to it
//!   is refused before anything runs;
//! - a tool whose definition changed keeps the bytes it was declared with and
//!   gets a notice carrying the new definition (`tools|<epoch>|update|<name>`);
//!   dispatch always runs the current tool.
//!
//! Which tools are available is folded from those rows on the path being
//! continued, so a branch sees its own history. Three things open a new epoch
//! instead — a fresh, whole declaration with no notices: the conversation has
//! none yet; the mode changed (a switch replaces most of the set at once); or
//! the disclosure projection changed (another provider shape, or the first
//! deferred tool in a conversation that had no tool search to find it with).
//!
//! Everything — declarations and notices — is one write transaction, and the
//! caller sends nothing until it has committed: a turn that crashes either
//! left no trace or left a ledger the next turn reads back exactly.

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::agent::tool_names::{RESERVED, is_valid_wire_name};
use crate::db::entity::conversation_tool_set::ToolProjection;
use crate::db::entity::message as message_entity;
use crate::db::sea::DbErr;
use crate::db::sea::cap::Db;
use crate::db::sea::ops::conversation_tool::{self as ledger, ConversationToolInsert, InitialToolInsert};
use crate::provider::ToolDefinition;

const SOURCE_TAG: &str = "tools";

/// What this turn's configuration wants offered.
pub struct Desired<'a> {
    pub tool_defs: &'a [ToolDefinition],
    pub deferred: &'a HashSet<String>,
    /// The mode the set was resolved for (`ModeSpec::id`).
    pub mode: &'a str,
    /// The tool-search projection this provider would use if any tool is
    /// deferred. Never [`ToolProjection::None`].
    pub search: ToolProjection,
    /// The helpers that projection declares (`search_tools`, `call_tool`),
    /// in order. Declared once, at the end of an epoch's snapshot.
    pub helpers: &'a [ToolDefinition],
}

/// The declared set this turn sends, in declaration order.
#[derive(Debug, Clone, PartialEq)]
pub struct Frozen {
    pub epoch: i32,
    pub projection: ToolProjection,
    pub tool_defs: Vec<ToolDefinition>,
    /// Every deferred declaration of the epoch, available or not: what the
    /// adapters mark `defer_loading` must not change with availability.
    pub deferred: HashSet<String>,
    /// The current definitions of the deferred tools that are available —
    /// what a search returns.
    pub searchable: Vec<ToolDefinition>,
}

/// What [`reconcile`] wrote and what the turn sends.
#[derive(Debug)]
pub struct Reconciled {
    pub frozen: Frozen,
    /// The notice rows written, in order; send each as a context message.
    pub notices: Vec<String>,
    /// Where the next row hangs.
    pub cursor: Option<String>,
    /// A new epoch was opened.
    pub opened: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChangeKind {
    Add,
    Remove,
    Update,
}

impl ChangeKind {
    fn tag(self) -> &'static str {
        match self {
            Self::Add => "add",
            Self::Remove => "remove",
            Self::Update => "update",
        }
    }
}

/// `Ok(None)` for a source that is not ours; an error for one that claims to
/// be and is malformed — skipping it would misreport what is available.
fn parse_source(source: &str) -> Result<Option<(i32, ChangeKind, &str)>, String> {
    let mut parts = source.splitn(4, '|');
    if parts.next() != Some(SOURCE_TAG) {
        return Ok(None);
    }
    let malformed = || format!("unrecognised tool change source '{source}'");
    let epoch = parts.next().and_then(|e| e.parse::<i32>().ok()).ok_or_else(malformed)?;
    let kind = match parts.next() {
        Some("add") => ChangeKind::Add,
        Some("remove") => ChangeKind::Remove,
        Some("update") => ChangeKind::Update,
        _ => return Err(malformed()),
    };
    let name = parts.next().filter(|n| !n.is_empty()).ok_or_else(malformed)?;
    Ok(Some((epoch, kind, name)))
}

fn source(epoch: i32, kind: ChangeKind, name: &str) -> String {
    format!("{SOURCE_TAG}|{epoch}|{}|{name}", kind.tag())
}

/// The notice for a change, exactly as it is stored and replayed.
fn notice(kind: ChangeKind, name: &str, first_time: bool, definition: Option<&ToolDefinition>) -> String {
    let body = match kind {
        ChangeKind::Add if first_time => {
            format!("New tool: `{name}`. It is deferred: find it with tool search to load it before calling it.")
        }
        ChangeKind::Add => format!("The tool `{name}` is available again."),
        ChangeKind::Remove => format!("The tool `{name}` is no longer available. Do not call it."),
        ChangeKind::Update => format!(
            "The tool `{name}` has changed. This definition replaces the one declared earlier:\n{}",
            definition
                .map(|d| serde_json::to_string(d).expect("a tool definition serializes"))
                .unwrap_or_default()
        ),
    };
    format!("<tool_change>\n{body}\n</tool_change>")
}

/// What the path says about one epoch: which declared tools are available,
/// which have ever been announced, and the latest update notice per tool.
struct Folded<'a> {
    available: HashSet<String>,
    announced: HashSet<String>,
    latest_update: HashMap<String, &'a str>,
}

fn fold<'a>(
    path: &'a [message_entity::Model],
    epoch: i32,
    declared: &[crate::db::entity::conversation_tool::Model],
) -> Result<Folded<'a>, String> {
    let mut folded = Folded {
        available: declared
            .iter()
            .filter(|d| d.is_initial.get())
            .map(|d| d.tool_name.clone())
            .collect(),
        announced: HashSet::new(),
        latest_update: HashMap::new(),
    };
    for row in path {
        if row.role != "context" {
            continue;
        }
        let Some(source) = row.source.as_deref() else {
            continue;
        };
        let Some((row_epoch, kind, name)) = parse_source(source)? else {
            continue;
        };
        if row_epoch != epoch {
            continue;
        }
        folded.announced.insert(name.to_owned());
        match kind {
            ChangeKind::Add => {
                folded.available.insert(name.to_owned());
            }
            ChangeKind::Remove => {
                folded.available.remove(name);
            }
            ChangeKind::Update => {
                folded.latest_update.insert(name.to_owned(), row.content.as_str());
            }
        }
    }
    Ok(folded)
}

/// The tools of `desired` that can be declared at all, in order, without
/// duplicates. A name outside the subset every provider accepts was never
/// going to be callable; it is left out with a warning rather than failing
/// the turn or rewriting it into a name nothing dispatches.
fn declarable<'a>(desired: &'a [ToolDefinition], conversation_id: &str) -> Vec<&'a ToolDefinition> {
    let mut seen = HashSet::new();
    desired
        .iter()
        .filter(|d| {
            let ok = is_valid_wire_name(&d.name) && !RESERVED.contains(&d.name.as_str());
            if !ok {
                tracing::warn!(
                    conversation_id = %conversation_id,
                    tool = %d.name,
                    "tool name cannot be declared to every provider; it is not offered"
                );
            }
            ok && seen.insert(d.name.clone())
        })
        .collect()
}

/// Reconcile the ledger with what this turn wants and answer with what it
/// sends. See the module comment for the rules.
pub async fn reconcile(
    db: &Db,
    conversation_id: &str,
    turn_id: &str,
    parent: Option<String>,
    desired: Desired<'_>,
) -> Result<Reconciled, String> {
    let wanted = declarable(desired.tool_defs, conversation_id);
    let now = crate::util::now_ms();
    db.write(async |tx| {
        let rows = crate::db::sea::ops::message::list(tx, conversation_id).await?;
        let stored_head = match parent.as_deref() {
            Some(cursor) => {
                if !rows.iter().any(|row| row.id == cursor) {
                    return Ok(Err(format!(
                        "the turn's cursor {cursor} is not a message of this conversation"
                    )));
                }
                None
            }
            None => crate::db::sea::ops::conversation::get(tx, conversation_id)
                .await?
                .and_then(|c| c.head_message_id),
        };
        let context = crate::db::sea::ops::message::active_context(&rows, parent.as_deref().or(stored_head.as_deref()));
        let mut cursor = parent.clone().or_else(|| context.head_id.clone());

        let latest = ledger::get_latest_set(tx, conversation_id).await?;
        let declared = match &latest {
            Some(set) => ledger::list_tools(tx, conversation_id, set.epoch).await?,
            None => Vec::new(),
        };
        let has_deferred = wanted.iter().any(|d| desired.deferred.contains(&d.name));
        let projection_for_new = if has_deferred {
            desired.search
        } else {
            ToolProjection::None
        };
        let declared_names: HashSet<&str> = declared.iter().map(|d| d.tool_name.as_str()).collect();
        let open_new = match &latest {
            None => true,
            Some(set) if set.mode != desired.mode => true,
            Some(set) if set.projection == ToolProjection::None => {
                has_deferred || wanted.iter().any(|d| !declared_names.contains(d.name.as_str()))
            }
            Some(set) => set.projection != desired.search,
        };

        let mut notices: Vec<(String, String)> = Vec::new();
        let (set, all_declared) = if open_new {
            let mut initial: Vec<InitialToolInsert> = wanted
                .iter()
                .map(|d| InitialToolInsert {
                    tool: ConversationToolInsert {
                        wire_name: d.name.clone(),
                        definition: (*d).clone(),
                    },
                    is_deferred: desired.deferred.contains(&d.name),
                })
                .collect();
            if projection_for_new != ToolProjection::None {
                initial.extend(desired.helpers.iter().map(|h| InitialToolInsert {
                    tool: ConversationToolInsert {
                        wire_name: h.name.clone(),
                        definition: h.clone(),
                    },
                    is_deferred: false,
                }));
            }
            let (set, written) =
                ledger::insert_set(tx, conversation_id, projection_for_new, desired.mode, initial, now).await?;
            (set, written)
        } else {
            let set = latest.expect("an existing epoch");
            let folded = match fold(&context.path, set.epoch, &declared) {
                Ok(folded) => folded,
                Err(e) => return Ok(Err(e)),
            };
            let helper_names: HashSet<&str> = desired.helpers.iter().map(|h| h.name.as_str()).collect();
            let by_name: HashMap<&str, &crate::db::entity::conversation_tool::Model> =
                declared.iter().map(|d| (d.tool_name.as_str(), d)).collect();
            let wanted_names: HashSet<&str> = wanted.iter().map(|d| d.name.as_str()).collect();

            let mut removes: BTreeMap<&str, ()> = BTreeMap::new();
            for name in &folded.available {
                if !wanted_names.contains(name.as_str()) && !helper_names.contains(name.as_str()) {
                    removes.insert(name.as_str(), ());
                }
            }
            let mut appended: Vec<ConversationToolInsert> = Vec::new();
            let mut adds: Vec<(String, bool)> = Vec::new();
            let mut updates: Vec<&ToolDefinition> = Vec::new();
            for def in &wanted {
                match by_name.get(def.name.as_str()) {
                    None => {
                        appended.push(ConversationToolInsert {
                            wire_name: def.name.clone(),
                            definition: (*def).clone(),
                        });
                        adds.push((def.name.clone(), true));
                    }
                    Some(row) => {
                        if !folded.available.contains(&def.name) {
                            let first_time = !row.is_initial.get() && !folded.announced.contains(&def.name);
                            adds.push((def.name.clone(), first_time));
                        }
                        if &row.definition.0 != *def {
                            let text = notice(ChangeKind::Update, &def.name, false, Some(def));
                            if folded.latest_update.get(&def.name).copied() != Some(text.as_str()) {
                                updates.push(def);
                            }
                        }
                    }
                }
            }
            let mut written = declared.clone();
            written.extend(ledger::append_tools(tx, conversation_id, set.epoch, appended, now).await?);
            for name in removes.keys() {
                notices.push((
                    source(set.epoch, ChangeKind::Remove, name),
                    notice(ChangeKind::Remove, name, false, None),
                ));
            }
            for (name, first_time) in &adds {
                notices.push((
                    source(set.epoch, ChangeKind::Add, name),
                    notice(ChangeKind::Add, name, *first_time, None),
                ));
            }
            for def in &updates {
                notices.push((
                    source(set.epoch, ChangeKind::Update, &def.name),
                    notice(ChangeKind::Update, &def.name, false, Some(def)),
                ));
            }
            (set, written)
        };

        for (source, text) in &notices {
            let id = uuid::Uuid::new_v4().to_string();
            let row = crate::db::sea::ops::message::ContextRowInsert {
                id: &id,
                conversation_id,
                content: text,
                source,
                turn_id: Some(turn_id),
                created_at: now,
            };
            crate::db::sea::ops::message::append_context(tx, &row, cursor.as_deref()).await?;
            cursor = Some(id);
        }

        let current: HashMap<&str, &ToolDefinition> = wanted.iter().map(|d| (d.name.as_str(), *d)).collect();
        let deferred: HashSet<String> = all_declared
            .iter()
            .filter(|d| d.is_deferred.get())
            .map(|d| d.tool_name.clone())
            .collect();
        let searchable = all_declared
            .iter()
            .filter(|d| d.is_deferred.get())
            .filter_map(|d| current.get(d.tool_name.as_str()).map(|def| (*def).clone()))
            .collect();
        Ok::<_, DbErr>(Ok(Reconciled {
            frozen: Frozen {
                epoch: set.epoch,
                projection: set.projection,
                tool_defs: all_declared.into_iter().map(|d| d.definition.0).collect(),
                deferred,
                searchable,
            },
            notices: notices.into_iter().map(|(_, text)| text).collect(),
            cursor,
            opened: open_new,
        }))
    })
    .await
    .map_err(|e| format!("could not reconcile the conversation's tools: {e}"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn def(name: &str, description: &str) -> ToolDefinition {
        ToolDefinition {
            name: name.into(),
            description: description.into(),
            parameters: serde_json::json!({"type": "object", "properties": {}}),
        }
    }

    fn helpers() -> Vec<ToolDefinition> {
        crate::agent::deferred_tools::helpers(ToolProjection::ClientGateway)
    }

    async fn conversation() -> Db {
        let db = crate::db::sea::sea_test_db().await;
        db.write(async |tx| {
            crate::db::sea::ops::conversation::create(tx, "c1", Some("t"), None, None, 1).await?;
            crate::db::sea::ops::turn::begin(tx, "t1", "c1", crate::turn::TurnOrigin::Desktop, None, 1).await?;
            crate::db::sea::ops::message::append(
                tx,
                crate::db::sea::ops::message::new_row("u1", "c1", "user", "hi", 1),
                None,
            )
            .await
        })
        .await
        .unwrap();
        db
    }

    /// One turn's reconcile, continuing from `cursor`.
    async fn turn(
        db: &Db,
        cursor: &str,
        defs: &[ToolDefinition],
        deferred: &[&str],
        mode: &str,
        search: ToolProjection,
    ) -> Result<Reconciled, String> {
        let deferred: HashSet<String> = deferred.iter().map(|n| (*n).to_string()).collect();
        let helpers = crate::agent::deferred_tools::helpers(search);
        reconcile(
            db,
            "c1",
            "t1",
            Some(cursor.to_owned()),
            Desired {
                tool_defs: defs,
                deferred: &deferred,
                mode,
                search,
                helpers: &helpers,
            },
        )
        .await
    }

    fn names(frozen: &Frozen) -> Vec<&str> {
        frozen.tool_defs.iter().map(|d| d.name.as_str()).collect()
    }

    const GATEWAY: ToolProjection = ToolProjection::ClientGateway;

    #[tokio::test]
    async fn the_first_turn_declares_what_it_asks_for_and_says_nothing() {
        let db = conversation().await;
        let r = turn(&db, "u1", &[def("read_file", "r")], &[], "work", GATEWAY)
            .await
            .unwrap();
        assert!(r.opened && r.notices.is_empty());
        assert_eq!((r.frozen.epoch, r.frozen.projection), (1, ToolProjection::None));
        assert_eq!(names(&r.frozen), ["read_file"]);
        assert_eq!(r.cursor.as_deref(), Some("u1"));

        let again = turn(&db, "u1", &[def("read_file", "r")], &[], "work", GATEWAY)
            .await
            .unwrap();
        assert!(!again.opened && again.notices.is_empty());
        assert_eq!(again.frozen, r.frozen);
    }

    #[tokio::test]
    async fn a_search_epoch_declares_its_helpers_after_the_snapshot() {
        let db = conversation().await;
        let defs = [def("read_file", "r"), def("mcp__s__a", "a")];
        let r = turn(&db, "u1", &defs, &["mcp__s__a"], "work", GATEWAY).await.unwrap();
        assert_eq!(r.frozen.projection, GATEWAY);
        assert_eq!(
            names(&r.frozen),
            ["read_file", "mcp__s__a", "search_tools", "call_tool"]
        );
        assert_eq!(r.frozen.deferred, HashSet::from(["mcp__s__a".to_owned()]));
        assert_eq!(r.frozen.searchable, [def("mcp__s__a", "a")]);
    }

    /// The whole point: what was declared stays byte for byte where it was,
    /// and a new tool lands at the end, deferred, with a notice.
    #[tokio::test]
    async fn a_new_tool_is_appended_deferred_and_announced() {
        let db = conversation().await;
        let first = [def("read_file", "r"), def("mcp__s__a", "a")];
        let r1 = turn(&db, "u1", &first, &["mcp__s__a"], "work", GATEWAY).await.unwrap();
        let second = [def("mcp__s__b", "b"), def("read_file", "r"), def("mcp__s__a", "a")];
        let r2 = turn(
            &db,
            r1.cursor.as_deref().unwrap(),
            &second,
            &["mcp__s__a"],
            "work",
            GATEWAY,
        )
        .await
        .unwrap();
        assert!(!r2.opened);
        assert_eq!(
            r2.frozen.tool_defs[..r1.frozen.tool_defs.len()],
            r1.frozen.tool_defs[..]
        );
        assert_eq!(names(&r2.frozen).last(), Some(&"mcp__s__b"));
        assert!(
            r2.frozen.deferred.contains("mcp__s__b"),
            "a later declaration is deferred"
        );
        assert_eq!(r2.notices.len(), 1);
        assert!(r2.notices[0].contains("New tool: `mcp__s__b`"), "{}", r2.notices[0]);
    }

    #[tokio::test]
    async fn a_removed_tool_keeps_its_declaration_and_comes_back_by_notice() {
        let db = conversation().await;
        let both = [def("read_file", "r"), def("write_file", "w")];
        let r1 = turn(&db, "u1", &both, &[], "work", GATEWAY).await.unwrap();
        let r2 = turn(&db, r1.cursor.as_deref().unwrap(), &both[..1], &[], "work", GATEWAY)
            .await
            .unwrap();
        assert_eq!(
            r2.frozen.tool_defs, r1.frozen.tool_defs,
            "nothing declared is taken back"
        );
        assert_eq!(r2.notices.len(), 1);
        assert!(r2.notices[0].contains("`write_file` is no longer available"));
        let r3 = turn(&db, r2.cursor.as_deref().unwrap(), &both[..1], &[], "work", GATEWAY)
            .await
            .unwrap();
        assert!(r3.notices.is_empty(), "said once");
        let r4 = turn(&db, r3.cursor.as_deref().unwrap(), &both, &[], "work", GATEWAY)
            .await
            .unwrap();
        assert_eq!(r4.notices.len(), 1);
        assert!(r4.notices[0].contains("`write_file` is available again"));
    }

    #[tokio::test]
    async fn a_changed_definition_is_announced_once_and_never_rewritten() {
        let db = conversation().await;
        let r1 = turn(&db, "u1", &[def("mcp__s__a", "old")], &[], "work", GATEWAY)
            .await
            .unwrap();
        let changed = [def("mcp__s__a", "new")];
        let r2 = turn(&db, r1.cursor.as_deref().unwrap(), &changed, &[], "work", GATEWAY)
            .await
            .unwrap();
        assert_eq!(r2.frozen.tool_defs, [def("mcp__s__a", "old")]);
        assert_eq!(r2.notices.len(), 1);
        assert!(r2.notices[0].contains("\"description\":\"new\""), "{}", r2.notices[0]);
        let r3 = turn(&db, r2.cursor.as_deref().unwrap(), &changed, &[], "work", GATEWAY)
            .await
            .unwrap();
        assert!(r3.notices.is_empty(), "the latest notice already says this");
    }

    #[tokio::test]
    async fn a_mode_or_projection_change_opens_a_new_epoch() {
        let db = conversation().await;
        let defs = [def("read_file", "r"), def("mcp__s__a", "a")];
        let r1 = turn(&db, "u1", &defs, &["mcp__s__a"], "work", GATEWAY).await.unwrap();
        let r2 = turn(&db, r1.cursor.as_deref().unwrap(), &defs[..1], &[], "plan", GATEWAY)
            .await
            .unwrap();
        assert!(r2.opened && r2.notices.is_empty());
        assert_eq!((r2.frozen.epoch, names(&r2.frozen)), (2, vec!["read_file"]));
        let r3 = turn(
            &db,
            r2.cursor.as_deref().unwrap(),
            &defs,
            &["mcp__s__a"],
            "plan",
            ToolProjection::ResponsesClientSearch,
        )
        .await
        .unwrap();
        assert!(r3.opened, "the first deferred tool needs a way to be found");
        assert_eq!(r3.frozen.projection, ToolProjection::ResponsesClientSearch);
    }

    /// A notice belongs to its epoch: a removal announced before a mode switch
    /// says nothing about the declarations made after it.
    #[tokio::test]
    async fn notices_from_an_earlier_epoch_do_not_count() {
        let db = conversation().await;
        let both = [def("read_file", "r"), def("write_file", "w")];
        let r1 = turn(&db, "u1", &both, &[], "work", GATEWAY).await.unwrap();
        let r2 = turn(&db, r1.cursor.as_deref().unwrap(), &both[..1], &[], "work", GATEWAY)
            .await
            .unwrap();
        assert_eq!(r2.notices.len(), 1, "write_file removed in epoch 1");
        let r3 = turn(&db, r2.cursor.as_deref().unwrap(), &both, &[], "plan", GATEWAY)
            .await
            .unwrap();
        assert!(r3.opened);
        let r4 = turn(&db, r3.cursor.as_deref().unwrap(), &both, &[], "plan", GATEWAY)
            .await
            .unwrap();
        assert!(r4.notices.is_empty(), "{:?}", r4.notices);
    }

    /// A tool with nothing to find it by cannot arrive as a deferred
    /// declaration, so a conversation without tool search declares afresh.
    #[tokio::test]
    async fn a_new_tool_in_an_epoch_without_search_opens_a_new_epoch() {
        let db = conversation().await;
        let r1 = turn(&db, "u1", &[def("read_file", "r")], &[], "work", GATEWAY)
            .await
            .unwrap();
        let r2 = turn(
            &db,
            r1.cursor.as_deref().unwrap(),
            &[def("read_file", "r"), def("write_file", "w")],
            &[],
            "work",
            GATEWAY,
        )
        .await
        .unwrap();
        assert!(r2.opened);
        assert_eq!(names(&r2.frozen), ["read_file", "write_file"]);
    }

    /// Availability is the path's, not the conversation's: a sibling branch
    /// that never saw an addition does not have the tool.
    #[tokio::test]
    async fn availability_follows_the_branch_being_continued() {
        let db = conversation().await;
        let a = [def("read_file", "r"), def("mcp__s__a", "a")];
        let r1 = turn(&db, "u1", &a, &["mcp__s__a"], "work", GATEWAY).await.unwrap();
        let with_b = [def("read_file", "r"), def("mcp__s__a", "a"), def("mcp__s__b", "b")];
        let r2 = turn(
            &db,
            r1.cursor.as_deref().unwrap(),
            &with_b,
            &["mcp__s__a"],
            "work",
            GATEWAY,
        )
        .await
        .unwrap();
        assert_eq!(r2.notices.len(), 1);
        // Back at the user message, on a branch that never had `mcp__s__b`.
        let sibling = turn(&db, "u1", &with_b, &["mcp__s__a"], "work", GATEWAY).await.unwrap();
        assert_eq!(sibling.notices.len(), 1, "announced on this branch too");
        assert!(sibling.notices[0].contains("New tool: `mcp__s__b`"));
        assert_eq!(sibling.frozen.tool_defs, r2.frozen.tool_defs, "but declared only once");
    }

    #[tokio::test]
    async fn names_no_provider_accepts_are_left_out_not_rewritten() {
        let db = conversation().await;
        let defs = [
            def("read_file", "r"),
            def("1bad", "x"),
            def("search_tools", "mine"),
            def("mcp__s__工具", "x"),
        ];
        let r = turn(&db, "u1", &defs, &[], "work", GATEWAY).await.unwrap();
        assert_eq!(names(&r.frozen), ["read_file"]);
    }

    #[tokio::test]
    async fn a_cursor_outside_the_conversation_is_refused() {
        let db = conversation().await;
        assert!(
            turn(&db, "nope", &[def("read_file", "r")], &[], "work", GATEWAY)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn a_malformed_tool_change_source_fails_rather_than_guessing() {
        let db = conversation().await;
        let r1 = turn(&db, "u1", &[def("read_file", "r")], &[], "work", GATEWAY)
            .await
            .unwrap();
        crate::db::sea::execute_for_tests(
            &db,
            "INSERT INTO messages (id, conversation_id, role, content, source, parent_id, created_at) \
             VALUES ('x1', 'c1', 'context', 'x', 'tools|1|rename|read_file', 'u1', 2);",
        )
        .await
        .unwrap();
        let _ = r1;
        assert!(
            turn(&db, "x1", &[def("read_file", "r")], &[], "work", GATEWAY)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn the_helpers_are_never_announced_as_removed() {
        let db = conversation().await;
        let defs = [def("read_file", "r"), def("mcp__s__a", "a")];
        let r1 = turn(&db, "u1", &defs, &["mcp__s__a"], "work", GATEWAY).await.unwrap();
        let r2 = turn(
            &db,
            r1.cursor.as_deref().unwrap(),
            &defs,
            &["mcp__s__a"],
            "work",
            GATEWAY,
        )
        .await
        .unwrap();
        assert!(r2.notices.is_empty(), "{:?}", r2.notices);
        let _ = helpers();
    }
}
