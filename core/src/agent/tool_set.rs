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
//! A tool a `tool_reference` on the path still names stays declared, wanted
//! or not: Anthropic expands every reference from `tools` and refuses the whole
//! request when one is missing. A fresh epoch carries such a tool over from the
//! ledger as a declaration nobody may call, announced as gone - deferred where
//! the projection keeps deferred tools on the wire, and otherwise in the
//! epoch's initial snapshot, in full view, since the gateway takes deferred
//! tools off it. Local search does not find it; Anthropic's server search
//! still can, since it searches every deferred declaration, and a call is
//! refused like any other call to a tool that is gone.
//!
//! Everything — declarations and notices — is one write transaction, and the
//! caller sends nothing until it has committed: a turn that crashes either
//! left no trace or left a ledger the next turn reads back exactly.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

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
    /// Provider-side tools and native search strategy, canonically rendered
    /// (`conversation_tool_sets.wire_shape`).
    pub wire_shape: &'a str,
    /// The model and provider this turn sends to: which stored Anthropic
    /// blocks go back, and so which server search results still refer to
    /// tools (`ProviderState::anthropic_tool_references`).
    pub model: &'a str,
    pub provider_id: Option<&'a str>,
    /// Whether the adapter replays stored Anthropic blocks at all; without
    /// it, the blocks a row keeps refer to nothing in this request.
    pub replays_anthropic_blocks: bool,
    /// What `search` declares outside the ledger (Responses' client
    /// `tool_search`), canonically rendered; empty for the others. Part of an
    /// epoch's stored shape only when that epoch has search, so a conversation
    /// with nothing deferred does not reopen when it changes - or when the
    /// model, and with it this, changes back and forth.
    pub search_shape: &'a str,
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
    /// The names that may be dispatched: what was asked for and could be
    /// declared. A requested tool that could not be declared is not here, so
    /// it is refused like any other. The helpers are not either: the loop
    /// intercepts them before authorisation, and keeping them out means no
    /// other tool can be reached under a helper's name.
    pub available: HashSet<String>,
    /// A new epoch was opened.
    pub opened: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChangeKind {
    Add,
    Remove,
    Update,
    /// A new epoch, on a path that still carries notices about an older one.
    Reset,
}

impl ChangeKind {
    fn tag(self) -> &'static str {
        match self {
            Self::Add => "add",
            Self::Remove => "remove",
            Self::Update => "update",
            Self::Reset => "reset",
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
    let epoch = parts
        .next()
        .and_then(|e| e.parse::<i32>().ok().filter(|n| *n >= 1 && n.to_string() == e))
        .ok_or_else(malformed)?;
    let kind = match parts.next() {
        Some("add") => ChangeKind::Add,
        Some("remove") => ChangeKind::Remove,
        Some("update") => ChangeKind::Update,
        Some("reset") => ChangeKind::Reset,
        _ => return Err(malformed()),
    };
    let name = parts.next().filter(|n| is_valid_wire_name(n)).ok_or_else(malformed)?;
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
        ChangeKind::Reset => "The tools available in this conversation have been declared afresh. \
             Every earlier notice about tools being added, removed or changed no longer applies; \
             the tools declared now are the ones you have."
            .to_owned(),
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
            ChangeKind::Reset => {}
        }
    }
    Ok(folded)
}

/// Whether the live path carries a notice from an epoch before `epoch` with no
/// reset for `epoch` after it.
fn unsuperseded(live: &[message_entity::Model], epoch: i32) -> Result<bool, String> {
    let mut stale = false;
    for row in live {
        if row.role != "context" {
            continue;
        }
        if let Some(source) = row.source.as_deref()
            && let Some((row_epoch, kind, _)) = parse_source(source)?
        {
            if row_epoch < epoch {
                stale = true;
            } else if row_epoch == epoch && kind == ChangeKind::Reset {
                stale = false;
            }
        }
    }
    Ok(stale)
}

/// Whether any tool notice, of any epoch, is on the live path.
fn live_notices_exist(live: &[message_entity::Model]) -> Result<bool, String> {
    for row in live {
        if row.role == "context"
            && let Some(source) = row.source.as_deref()
            && parse_source(source)?.is_some()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether compaction has taken any of this epoch's notices out of what the
/// model is sent: on the path, before the anchor.
fn notices_hidden_by_compaction(
    context: &crate::db::sea::ops::message::ActiveContext,
    epoch: i32,
) -> Result<bool, String> {
    let Some(anchor) = context.anchor_index else {
        return Ok(false);
    };
    for row in &context.path[..anchor] {
        if row.role != "context" {
            continue;
        }
        if let Some(source) = row.source.as_deref()
            && let Some((row_epoch, _, _)) = parse_source(source)?
            && row_epoch == epoch
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Every tool a `tool_reference` this request will carry names, and the
/// definitions the client results carried, for a tool the ledger never held.
/// Only what the Anthropic adapter actually sends as a reference counts: a
/// client search's frozen result under the client-reference projection (any
/// other renders it as text), and a server search kept in an assistant row's
/// blocks when the adapter replays blocks and these go back to this model and
/// provider. The second does not depend on the projection: the Messages
/// adapter replays stored blocks for their own model and provider whatever the
/// deferred mode is now. Whether the adapter is that one is asked of it, not
/// guessed from the model name a row was written under.
fn referenced_tools(
    live: &[message_entity::Model],
    desired: &Desired<'_>,
) -> Result<(BTreeSet<String>, HashMap<String, ToolDefinition>), String> {
    let mut names = BTreeSet::new();
    let mut carried = HashMap::new();
    let client_references = desired.search == ToolProjection::AnthropicClientReference;
    for row in live {
        if row.role == "tool" && row.schema_version == crate::agent::deferred_tools::TOOL_SEARCH_RESULT_SCHEMA_VERSION {
            let frozen = crate::provider::decode_tool_search_result(&row.content)
                .map_err(|e| format!("tool message {}: {e}", row.id))?;
            // Rendered as text, a result refers to nothing; its definitions
            // still answer a server reference the ledger has none for (a
            // conversation older than the ledger).
            if client_references {
                names.extend(frozen.tool_names);
            }
            for tool in frozen.tools {
                carried.entry(tool.name.clone()).or_insert(tool);
            }
        } else if desired.replays_anthropic_blocks
            && row.role == "assistant"
            && let Some(raw) = row.provider_state.as_deref()
        {
            let state = crate::provider::state::ProviderState::from_storage_json(raw)
                .map_err(|e| format!("message {} has invalid persisted provider_state: {e}", row.id))?;
            names.extend(
                state
                    .anthropic_tool_references(desired.model, desired.provider_id)
                    .map_err(|e| format!("message {}: {e}", row.id))?,
            );
        }
    }
    Ok((names, carried))
}

/// Whether an epoch under `projection` sends its deferred declarations in
/// `tools`. The Anthropic projections do, marked `defer_loading`; the gateway
/// takes them off the wire for `call_tool` to reach, and an epoch without
/// search has none. A tool kept only for a reference has to be on the wire.
fn sends_deferred(projection: ToolProjection) -> bool {
    matches!(
        projection,
        ToolProjection::AnthropicClientReference | ToolProjection::AnthropicServerSearch
    )
}

/// Declarations for `names`, which the request still refers to but nobody
/// wants: the newest definition the ledger holds under that wire name, or else
/// the one a search result carried. A name found in neither stays missing and
/// is logged; the request will be refused for it, which no guess would fix.
async fn carried_declarations(
    tx: &crate::db::sea::cap::WriteTx,
    conversation_id: &str,
    names: &[&str],
    from_results: &HashMap<String, ToolDefinition>,
) -> Result<Vec<ConversationToolInsert>, DbErr> {
    let mut found: BTreeMap<&str, ConversationToolInsert> = BTreeMap::new();
    if names.is_empty() {
        return Ok(Vec::new());
    }
    for row in ledger::list_by_wire_names_newest_first(tx, conversation_id, names).await? {
        if let Some(name) = names.iter().find(|n| **n == row.wire_name)
            && !found.contains_key(name)
        {
            found.insert(
                name,
                ConversationToolInsert {
                    wire_name: row.wire_name.clone(),
                    definition: row.definition.0,
                },
            );
        }
    }
    for name in names {
        if found.contains_key(name) {
            continue;
        }
        match from_results.get(*name) {
            Some(def) if is_valid_wire_name(name) && !RESERVED.contains(name) => {
                found.insert(
                    name,
                    ConversationToolInsert {
                        wire_name: (*name).to_owned(),
                        definition: def.clone(),
                    },
                );
            }
            _ => tracing::warn!(
                tool = %name,
                "a tool the conversation refers to has no definition to declare; the request may be refused"
            ),
        }
    }
    Ok(found.into_values().collect())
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
        let (referenced, from_results) = match referenced_tools(context.live(), &desired) {
            Ok(found) => found,
            Err(e) => return Ok(Err(e)),
        };
        let helper_names: HashSet<&str> = desired.helpers.iter().map(|h| h.name.as_str()).collect();
        let wanted_names: HashSet<&str> = wanted.iter().map(|d| d.name.as_str()).collect();
        // Referred to and not wanted: declared anyway, never offered.
        let unwanted_references: Vec<&str> = referenced
            .iter()
            .map(String::as_str)
            .filter(|n| !wanted_names.contains(n) && !helper_names.contains(n))
            .collect();
        // Definitions for those, read once. A name with none anywhere cannot
        // be declared, so it decides nothing below: reopening for it would
        // reopen every turn and still leave it missing.
        let carryable = carried_declarations(tx, conversation_id, &unwanted_references, &from_results).await?;
        // A wanted tool some reference names stays deferred only where the
        // projection sends deferred tools; anywhere else it is declared in view.
        let deferred_here = |name: &str| {
            desired.deferred.contains(name) && (sends_deferred(desired.search) || !referenced.contains(name))
        };
        let has_deferred = wanted.iter().any(|d| deferred_here(&d.name));
        // Carried tools are deferred where the projection sends deferred
        // tools, so such an epoch searches; anywhere else they are declared
        // in the initial snapshot, and searching would add nothing.
        let projection_for_new = if has_deferred || (!carryable.is_empty() && sends_deferred(desired.search)) {
            desired.search
        } else {
            ToolProjection::None
        };
        let shape_for = |projection: ToolProjection| match projection {
            ToolProjection::None => desired.wire_shape.to_owned(),
            _ => format!("{}{}", desired.wire_shape, desired.search_shape),
        };
        let declared_names: HashSet<&str> = declared.iter().map(|d| d.tool_name.as_str()).collect();
        // Where deferred tools stay off the wire, every tool a reference names
        // and that can be declared must already be declared in view. An
        // appended declaration is deferred (m0030), so the set is declared
        // afresh instead.
        let referenced_off_wire = |projection: ToolProjection| {
            !sends_deferred(projection)
                && wanted
                    .iter()
                    .map(|d| d.name.as_str())
                    .filter(|n| referenced.contains(*n))
                    .chain(carryable.iter().map(|t| t.wire_name.as_str()))
                    .any(|n| match declared.iter().find(|d| d.wire_name == n) {
                        None => true,
                        Some(row) => row.is_deferred.get(),
                    })
        };
        let reshaped = wanted.iter().any(|d| {
            declared
                .iter()
                .any(|row| row.tool_name == d.name && row.definition.0.parameters != d.parameters)
        });
        let hidden = match &latest {
            Some(set) => match notices_hidden_by_compaction(&context, set.epoch) {
                Ok(hidden) => hidden,
                Err(e) => return Ok(Err(e)),
            },
            None => false,
        };
        let open_new = match &latest {
            None => true,
            Some(set) if set.mode != desired.mode || set.wire_shape != shape_for(set.projection) => true,
            // Nothing is wanted: send nothing, rather than declarations a
            // model without tools may refuse outright - nothing but what the
            // history still refers to (and the helpers that make those
            // deferred), which a fresh epoch would declare again anyway.
            Some(_)
                if wanted.is_empty()
                    && declared.iter().any(|d| {
                        !helper_names.contains(d.tool_name.as_str())
                            && !unwanted_references.contains(&d.wire_name.as_str())
                    }) =>
            {
                true
            }
            // A schema a caller validates against cannot be changed by a
            // notice; the whole set is declared again instead.
            Some(_) if reshaped => true,
            // Compaction took notices out of what the model sees; declaring
            // afresh states the current set in the declarations themselves.
            Some(_) if hidden => true,
            Some(set) if referenced_off_wire(set.projection) => true,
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
                    is_deferred: deferred_here(&d.name),
                })
                .collect();
            let carried = carryable;
            let carried_names: Vec<String> = carried.iter().map(|t| t.wire_name.clone()).collect();
            let (carried_eagerly, carried_deferred) = match sends_deferred(projection_for_new) {
                true => (Vec::new(), carried),
                false => (carried, Vec::new()),
            };
            initial.extend(carried_eagerly.into_iter().map(|tool| InitialToolInsert {
                tool,
                is_deferred: false,
            }));
            if projection_for_new != ToolProjection::None {
                initial.extend(desired.helpers.iter().map(|h| InitialToolInsert {
                    tool: ConversationToolInsert {
                        wire_name: h.name.clone(),
                        definition: h.clone(),
                    },
                    is_deferred: false,
                }));
            }
            // Notices from an older epoch still on the live path would go on
            // contradicting the new declarations ("do not call it", an old
            // schema), and rows are never rewritten: one more row says they
            // no longer apply.
            let superseded = match latest.as_ref() {
                Some(_) => match live_notices_exist(context.live()) {
                    Ok(found) => found,
                    Err(e) => return Ok(Err(e)),
                },
                None => false,
            };
            let (set, written) = ledger::insert_set(
                tx,
                conversation_id,
                projection_for_new,
                desired.mode,
                &shape_for(projection_for_new),
                initial,
                now,
            )
            .await?;
            if superseded {
                notices.push((
                    source(set.epoch, ChangeKind::Reset, "all"),
                    notice(ChangeKind::Reset, "all", false, None),
                ));
            }
            let mut written = written;
            for name in &carried_names {
                notices.push((
                    source(set.epoch, ChangeKind::Remove, name),
                    notice(ChangeKind::Remove, name, false, None),
                ));
            }
            if !carried_deferred.is_empty() {
                written.extend(ledger::append_tools(tx, conversation_id, set.epoch, carried_deferred, now).await?);
            }
            (set, written)
        } else {
            let set = latest.expect("an existing epoch");
            let folded = match fold(&context.path, set.epoch, &declared) {
                Ok(folded) => folded,
                Err(e) => return Ok(Err(e)),
            };
            // The epoch is the conversation's; a reset is the branch's. A
            // sibling that continues an epoch opened on another branch can
            // still carry older notices nothing on its own path has
            // superseded.
            match unsuperseded(context.live(), set.epoch) {
                Ok(true) => notices.push((
                    source(set.epoch, ChangeKind::Reset, "all"),
                    notice(ChangeKind::Reset, "all", false, None),
                )),
                Ok(false) => {}
                Err(e) => return Ok(Err(e)),
            }
            let by_name: HashMap<&str, &crate::db::entity::conversation_tool::Model> =
                declared.iter().map(|d| (d.tool_name.as_str(), d)).collect();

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
                        // Against what the model was last told: the latest
                        // update notice, or else the declaration itself.
                        let text = notice(ChangeKind::Update, &def.name, false, Some(def));
                        let stale = match folded.latest_update.get(&def.name) {
                            Some(latest) => *latest != text.as_str(),
                            None => &row.definition.0 != *def,
                        };
                        if stale {
                            updates.push(def);
                        }
                    }
                }
            }
            // A reference this epoch does not declare yet (a branch reached
            // the epoch without the path that carried it): declared now,
            // announced as gone, never offered.
            let carried: Vec<ConversationToolInsert> = carryable
                .into_iter()
                .filter(|t| !declared.iter().any(|d| d.wire_name == t.wire_name))
                .collect();
            // Every unwanted reference this path has not been told is gone -
            // carried just now, or declared here by a sibling branch whose
            // notice this path never saw - is announced once.
            // Only a name this epoch now declares: one with no definition
            // anywhere was never declared, and a notice about it would be a
            // row no later turn can parse.
            for name in &unwanted_references {
                let declared_here =
                    declared.iter().any(|d| d.wire_name == *name) || carried.iter().any(|t| t.wire_name == *name);
                if declared_here && !folded.available.contains(*name) && !folded.announced.contains(*name) {
                    removes.insert(name, ());
                }
            }
            let mut written = declared.clone();
            written.extend(ledger::append_tools(tx, conversation_id, set.epoch, appended, now).await?);
            if !carried.is_empty() {
                written.extend(ledger::append_tools(tx, conversation_id, set.epoch, carried, now).await?);
            }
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
        let available: HashSet<String> = wanted.iter().map(|d| d.name.clone()).collect();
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
            available,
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
        shaped(db, cursor, defs, &deferred, mode, search, "").await
    }

    async fn searching(
        db: &Db,
        cursor: &str,
        defs: &[ToolDefinition],
        deferred: &[&str],
        search_shape: &str,
    ) -> Result<Reconciled, String> {
        let deferred: HashSet<String> = deferred.iter().map(|n| (*n).to_string()).collect();
        let search = ToolProjection::ResponsesClientSearch;
        let helpers = crate::agent::deferred_tools::helpers(search);
        reconcile(
            db,
            "c1",
            "t1",
            Some(cursor.to_owned()),
            Desired {
                tool_defs: defs,
                deferred: &deferred,
                mode: "work",
                search,
                helpers: &helpers,
                wire_shape: "",
                model: "claude-opus-5-5",
                provider_id: None,
                replays_anthropic_blocks: true,
                search_shape,
            },
        )
        .await
    }

    async fn shaped(
        db: &Db,
        cursor: &str,
        defs: &[ToolDefinition],
        deferred: &HashSet<String>,
        mode: &str,
        search: ToolProjection,
        wire_shape: &str,
    ) -> Result<Reconciled, String> {
        let helpers = crate::agent::deferred_tools::helpers(search);
        reconcile(
            db,
            "c1",
            "t1",
            Some(cursor.to_owned()),
            Desired {
                tool_defs: defs,
                deferred,
                mode,
                search,
                helpers: &helpers,
                wire_shape,
                model: "claude-opus-5-5",
                provider_id: None,
                replays_anthropic_blocks: true,
                search_shape: "",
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

    /// The model is told about the latest definition, not measured against
    /// the first one: A→B→A says A again, and a second B is said again too.
    #[tokio::test]
    async fn updates_follow_what_the_model_was_last_told() {
        let db = conversation().await;
        let a = [def("mcp__s__a", "A")];
        let b = [def("mcp__s__a", "B")];
        let r1 = turn(&db, "u1", &a, &[], "work", GATEWAY).await.unwrap();
        let mut cursor = r1.cursor.unwrap();
        let mut said = Vec::new();
        for defs in [&b, &a, &b, &b] {
            let r = turn(&db, &cursor, defs, &[], "work", GATEWAY).await.unwrap();
            assert!(!r.opened);
            said.push(r.notices.len());
            cursor = r.cursor.unwrap();
        }
        assert_eq!(said, [1, 1, 1, 0]);
    }

    /// A changed schema cannot be fixed by a notice: a caller that validates
    /// arguments reads the declaration. The set is declared again.
    #[tokio::test]
    async fn a_changed_schema_opens_a_new_epoch() {
        let db = conversation().await;
        let r1 = turn(&db, "u1", &[def("mcp__s__a", "a")], &[], "work", GATEWAY)
            .await
            .unwrap();
        let mut changed = def("mcp__s__a", "a");
        changed.parameters =
            serde_json::json!({"type": "object", "properties": {"id": {"type": "string"}}, "required": ["id"]});
        let r2 = turn(
            &db,
            r1.cursor.as_deref().unwrap(),
            &[changed.clone()],
            &[],
            "work",
            GATEWAY,
        )
        .await
        .unwrap();
        assert!(r2.opened && r2.notices.is_empty());
        assert_eq!(r2.frozen.tool_defs, [changed]);
    }

    /// A provider web search replacing a declared local one, or tools going
    /// away entirely, must not leave stale declarations on the wire.
    #[tokio::test]
    async fn a_new_wire_shape_or_no_tools_at_all_opens_a_new_epoch() {
        let db = conversation().await;
        let none = HashSet::new();
        let defs = [def("read_file", "r"), def("web_search", "w")];
        let r1 = shaped(&db, "u1", &defs, &none, "work", GATEWAY, "server_tools=[]")
            .await
            .unwrap();
        let r2 = shaped(
            &db,
            r1.cursor.as_deref().unwrap(),
            &defs[..1],
            &none,
            "work",
            GATEWAY,
            "server_tools=[\"web_search\"]",
        )
        .await
        .unwrap();
        assert!(r2.opened);
        assert_eq!(names(&r2.frozen), ["read_file"]);
        let r3 = shaped(
            &db,
            r2.cursor.as_deref().unwrap(),
            &[],
            &none,
            "work",
            GATEWAY,
            "server_tools=[\"web_search\"]",
        )
        .await
        .unwrap();
        assert!(r3.opened && r3.frozen.tool_defs.is_empty());
    }

    /// The search declaration counts only where an epoch searches: changing it
    /// reopens a search epoch, and leaves one with nothing deferred alone.
    #[tokio::test]
    async fn the_search_declaration_moves_only_an_epoch_that_searches() {
        let db = conversation().await;
        let eager = [def("read_file", "r")];
        let r1 = searching(&db, "u1", &eager, &[], ";client_search=v1").await.unwrap();
        assert_eq!(r1.frozen.projection, ToolProjection::None);
        let r2 = searching(&db, r1.cursor.as_deref().unwrap(), &eager, &[], ";client_search=v2")
            .await
            .unwrap();
        assert!(!r2.opened, "nothing deferred, nothing declared that the change touches");

        let both = [def("read_file", "r"), def("mcp__s__a", "a")];
        let r3 = searching(
            &db,
            r2.cursor.as_deref().unwrap(),
            &both,
            &["mcp__s__a"],
            ";client_search=v2",
        )
        .await
        .unwrap();
        assert!(r3.opened && r3.frozen.projection == ToolProjection::ResponsesClientSearch);
        let r4 = searching(
            &db,
            r3.cursor.as_deref().unwrap(),
            &both,
            &["mcp__s__a"],
            ";client_search=v2",
        )
        .await
        .unwrap();
        assert!(!r4.opened, "the same declaration keeps the epoch");
        let r5 = searching(
            &db,
            r4.cursor.as_deref().unwrap(),
            &both,
            &["mcp__s__a"],
            ";client_search=v3",
        )
        .await
        .unwrap();
        assert!(r5.opened, "a changed declaration is a new epoch, not a rewrite");
    }

    /// Appends one row after `parent` and returns its id.
    async fn append_row(db: &Db, parent: &str, row: message_entity::Model) -> String {
        let id = row.id.clone();
        db.write(async |tx| crate::db::sea::ops::message::append(tx, row, Some(parent)).await)
            .await
            .unwrap();
        id
    }

    /// A client search result naming `tool`, as the engine stores one.
    fn search_result_row(id: &str, tool: &ToolDefinition) -> message_entity::Model {
        let content = crate::provider::encode_tool_search_result(&crate::provider::FrozenToolSearchResult {
            format: "anthropic_client_ref".into(),
            tool_names: vec![tool.name.clone()],
            tools: vec![tool.clone()],
            summary: format!("Loaded {}", tool.name),
        })
        .unwrap();
        let mut row = crate::db::sea::ops::message::new_row(id, "c1", "tool", &content, 2);
        row.tool_call_id = Some("call_search".into());
        row.schema_version = crate::agent::deferred_tools::TOOL_SEARCH_RESULT_SCHEMA_VERSION;
        row
    }

    /// The scenario that made Anthropic refuse a whole conversation: a search
    /// found an MCP tool, then plan mode (which keeps no MCP tools) opened a
    /// new epoch. The history still refers to the tool, so it stays declared -
    /// deferred, never offered, announced as gone.
    #[tokio::test]
    async fn a_new_epoch_keeps_declaring_a_tool_the_history_refers_to() {
        let db = conversation().await;
        let search = ToolProjection::AnthropicClientReference;
        let mcp = def("mcp__s__a", "a");
        let work = [def("read_file", "r"), mcp.clone()];
        let r1 = turn(&db, "u1", &work, &["mcp__s__a"], "work", search).await.unwrap();
        let found = append_row(&db, r1.cursor.as_deref().unwrap(), search_result_row("found", &mcp)).await;

        let plan = [def("read_file", "r")];
        let r2 = turn(&db, &found, &plan, &[], "plan", search).await.unwrap();
        assert!(r2.opened);
        assert!(names(&r2.frozen).contains(&"mcp__s__a"), "{:?}", names(&r2.frozen));
        assert!(r2.frozen.deferred.contains("mcp__s__a"));
        assert_eq!(
            r2.frozen.projection, search,
            "carried tools are deferred, so the epoch searches"
        );
        assert!(!r2.available.contains("mcp__s__a"), "declared, never offered");
        assert!(r2.frozen.searchable.iter().all(|d| d.name != "mcp__s__a"));
        assert!(
            r2.notices.iter().any(|n| n.contains("mcp__s__a")),
            "announced as gone: {:?}",
            r2.notices
        );

        // Nothing is said twice on the next turn.
        let r3 = turn(&db, r2.cursor.as_deref().unwrap(), &plan, &[], "plan", search)
            .await
            .unwrap();
        assert!(!r3.opened && r3.notices.is_empty(), "{:?}", r3.notices);
    }

    /// A server search keeps its results in the assistant row's blocks, not in
    /// a tool row; those references count the same.
    #[tokio::test]
    async fn a_server_search_in_the_blocks_keeps_its_tool_declared() {
        let db = conversation().await;
        let search = ToolProjection::AnthropicServerSearch;
        let work = [def("read_file", "r"), def("mcp__s__a", "a")];
        let r1 = turn(&db, "u1", &work, &["mcp__s__a"], "work", search).await.unwrap();
        let mut acc = crate::provider::state::ProviderStateAccumulator::default();
        acc.apply(crate::provider::state::ProviderStateUpdate::AnthropicContentBlock {
            model: "claude-opus-5-5".into(),
            position: 0,
            block_json: r#"{"type":"tool_search_tool_result","tool_use_id":"srvtoolu_1","content":{"type":"tool_search_tool_search_result","tool_references":[{"type":"tool_reference","tool_name":"mcp__s__a"}]}}"#.into(),
            provider_id: None,
            prefix_digest: None,
        })
        .unwrap();
        let mut answer = crate::db::sea::ops::message::new_row("a1", "c1", "assistant", "found it", 2);
        answer.provider_state = Some(acc.finish().unwrap().to_storage_json().unwrap());
        let a1 = append_row(&db, r1.cursor.as_deref().unwrap(), answer).await;

        let r2 = turn(&db, &a1, &[def("read_file", "r")], &[], "plan", search)
            .await
            .unwrap();
        assert!(r2.opened);
        assert!(names(&r2.frozen).contains(&"mcp__s__a"), "{:?}", names(&r2.frozen));
        assert!(r2.frozen.deferred.contains("mcp__s__a"));
    }

    /// A branch can continue an epoch that was opened on another path, so the
    /// epoch may not declare what this path refers to; it is declared then.
    #[tokio::test]
    async fn a_reference_the_current_epoch_lacks_is_declared_where_it_stands() {
        let db = conversation().await;
        let search = ToolProjection::AnthropicClientReference;
        let mcp = def("mcp__s__a", "a");
        let r1 = turn(
            &db,
            "u1",
            &[def("read_file", "r"), mcp.clone()],
            &["mcp__s__a"],
            "work",
            search,
        )
        .await
        .unwrap();
        // A branch that found the tool...
        let found = append_row(&db, r1.cursor.as_deref().unwrap(), search_result_row("found", &mcp)).await;
        // ...and a sibling that opens plan mode's epoch without ever seeing it.
        // (It searches too, so its epoch can hold a deferred declaration; an
        // epoch without search cannot, and opens afresh instead.)
        let plan = [def("read_file", "r"), def("mcp__s__b", "b")];
        let r2 = turn(
            &db,
            r1.cursor.as_deref().unwrap(),
            &plan,
            &["mcp__s__b"],
            "plan",
            search,
        )
        .await
        .unwrap();
        assert!(r2.opened && !names(&r2.frozen).contains(&"mcp__s__a"));
        // The first branch continues plan mode's epoch.
        let r3 = turn(&db, &found, &plan, &["mcp__s__b"], "plan", search).await.unwrap();
        assert!(!r3.opened);
        assert!(names(&r3.frozen).contains(&"mcp__s__a"), "{:?}", names(&r3.frozen));
        assert!(r3.frozen.deferred.contains("mcp__s__a"));
        assert!(!r3.available.contains("mcp__s__a"));
        assert!(r3.notices.iter().any(|n| n.contains("mcp__s__a")), "{:?}", r3.notices);
    }

    /// An epoch without search cannot hold a deferred declaration: under no
    /// projection it would go out eagerly. A reference it lacks opens a
    /// searching epoch instead.
    #[tokio::test]
    async fn a_reference_an_epoch_without_search_lacks_opens_one_that_searches() {
        let db = conversation().await;
        let search = ToolProjection::AnthropicClientReference;
        let mcp = def("mcp__s__a", "a");
        let r1 = turn(
            &db,
            "u1",
            &[def("read_file", "r"), mcp.clone()],
            &["mcp__s__a"],
            "work",
            search,
        )
        .await
        .unwrap();
        let found = append_row(&db, r1.cursor.as_deref().unwrap(), search_result_row("found", &mcp)).await;
        let plan = [def("read_file", "r")];
        let r2 = turn(&db, r1.cursor.as_deref().unwrap(), &plan, &[], "plan", search)
            .await
            .unwrap();
        assert_eq!(r2.frozen.projection, ToolProjection::None);
        let r3 = turn(&db, &found, &plan, &[], "plan", search).await.unwrap();
        assert!(r3.opened);
        assert_eq!(r3.frozen.projection, search);
        assert!(r3.frozen.deferred.contains("mcp__s__a"));
    }

    /// Nothing wanted, but the history still refers to a tool: the epoch that
    /// carries it is what this turn sends, and the next turn keeps it rather
    /// than opening another with the same contents.
    #[tokio::test]
    async fn nothing_wanted_with_a_reference_settles_on_one_epoch() {
        let db = conversation().await;
        let search = ToolProjection::AnthropicClientReference;
        let mcp = def("mcp__s__a", "a");
        let r1 = turn(
            &db,
            "u1",
            &[def("read_file", "r"), mcp.clone()],
            &["mcp__s__a"],
            "work",
            search,
        )
        .await
        .unwrap();
        let found = append_row(&db, r1.cursor.as_deref().unwrap(), search_result_row("found", &mcp)).await;
        let r2 = turn(&db, &found, &[], &[], "work", search).await.unwrap();
        assert!(r2.opened && r2.frozen.deferred.contains("mcp__s__a"));
        let r3 = turn(&db, r2.cursor.as_deref().unwrap(), &[], &[], "work", search)
            .await
            .unwrap();
        assert!(!r3.opened, "the same contents again is not a new epoch");
        assert!(r3.notices.is_empty(), "{:?}", r3.notices);
        assert_eq!(r3.frozen.epoch, r2.frozen.epoch);
    }

    /// Only what goes out as a `tool_reference` counts. A gateway renders a
    /// client result as text, and Anthropic's server strategy does too; a
    /// server search's blocks go back only to the model that produced them.
    #[tokio::test]
    async fn references_count_only_where_they_are_sent_as_references() {
        let mcp = def("mcp__s__a", "a");
        for search in [ToolProjection::ClientGateway, ToolProjection::AnthropicServerSearch] {
            let db = conversation().await;
            let r1 = turn(
                &db,
                "u1",
                &[def("read_file", "r"), mcp.clone()],
                &["mcp__s__a"],
                "work",
                search,
            )
            .await
            .unwrap();
            let found = append_row(&db, r1.cursor.as_deref().unwrap(), search_result_row("found", &mcp)).await;
            let r2 = turn(&db, &found, &[def("read_file", "r")], &[], "plan", search)
                .await
                .unwrap();
            assert!(
                !names(&r2.frozen).contains(&"mcp__s__a"),
                "{search:?}: a client result is text here, nothing to carry"
            );
        }

        let db = conversation().await;
        let search = ToolProjection::AnthropicServerSearch;
        let r1 = turn(
            &db,
            "u1",
            &[def("read_file", "r"), mcp.clone()],
            &["mcp__s__a"],
            "work",
            search,
        )
        .await
        .unwrap();
        let mut acc = crate::provider::state::ProviderStateAccumulator::default();
        acc.apply(crate::provider::state::ProviderStateUpdate::AnthropicContentBlock {
            model: "claude-sonnet-5-5".into(),
            position: 0,
            block_json: r#"{"type":"tool_search_tool_result","tool_use_id":"srvtoolu_1","content":{"type":"tool_search_tool_search_result","tool_references":[{"type":"tool_reference","tool_name":"mcp__s__a"}]}}"#.into(),
            provider_id: None,
            prefix_digest: None,
        })
        .unwrap();
        let mut answer = crate::db::sea::ops::message::new_row("a1", "c1", "assistant", "found it", 2);
        answer.provider_state = Some(acc.finish().unwrap().to_storage_json().unwrap());
        let a1 = append_row(&db, r1.cursor.as_deref().unwrap(), answer).await;
        let r2 = turn(&db, &a1, &[def("read_file", "r")], &[], "plan", search)
            .await
            .unwrap();
        assert!(
            !names(&r2.frozen).contains(&"mcp__s__a"),
            "another model's blocks are not sent, so they refer to nothing"
        );
    }

    /// An assistant row whose stored blocks hold a server search that found
    /// `tool`, produced by `model`.
    fn server_hit_row(id: &str, model: &str, tool: &str) -> message_entity::Model {
        let mut acc = crate::provider::state::ProviderStateAccumulator::default();
        acc.apply(crate::provider::state::ProviderStateUpdate::AnthropicContentBlock {
            model: model.into(),
            position: 0,
            block_json: serde_json::json!({
                "type": "tool_search_tool_result",
                "tool_use_id": "srvtoolu_1",
                "content": {
                    "type": "tool_search_tool_search_result",
                    "tool_references": [{"type": "tool_reference", "tool_name": tool}],
                },
            })
            .to_string(),
            provider_id: None,
            prefix_digest: None,
        })
        .unwrap();
        let mut answer = crate::db::sea::ops::message::new_row(id, "c1", "assistant", "found it", 2);
        answer.provider_state = Some(acc.finish().unwrap().to_storage_json().unwrap());
        answer
    }

    /// The adapter replays a server search's blocks to their own model and
    /// provider whatever the deferred mode is now. Turned off, the gateway
    /// takes deferred tools off the wire, so the found tool is declared in
    /// the initial snapshot instead - in view, never offered.
    #[tokio::test]
    async fn a_server_hit_stays_on_the_wire_after_deferred_mode_is_turned_off() {
        let db = conversation().await;
        let work = [def("read_file", "r"), def("mcp__s__a", "a")];
        let r1 = turn(
            &db,
            "u1",
            &work,
            &["mcp__s__a"],
            "work",
            ToolProjection::AnthropicServerSearch,
        )
        .await
        .unwrap();
        let a1 = append_row(
            &db,
            r1.cursor.as_deref().unwrap(),
            server_hit_row("a1", "claude-opus-5-5", "mcp__s__a"),
        )
        .await;

        // Nothing else deferred: no search at all.
        let plan = [def("read_file", "r")];
        let r2 = turn(&db, &a1, &plan, &[], "plan", GATEWAY).await.unwrap();
        assert!(r2.opened);
        assert_eq!(r2.frozen.projection, ToolProjection::None);
        assert!(names(&r2.frozen).contains(&"mcp__s__a"), "{:?}", names(&r2.frozen));
        assert!(
            !r2.frozen.deferred.contains("mcp__s__a"),
            "deferred would leave the wire"
        );
        assert!(!r2.available.contains("mcp__s__a"));
        assert!(r2.notices.iter().any(|n| n.contains("mcp__s__a")), "{:?}", r2.notices);
        let r3 = turn(&db, r2.cursor.as_deref().unwrap(), &plan, &[], "plan", GATEWAY)
            .await
            .unwrap();
        assert!(!r3.opened && r3.notices.is_empty(), "{:?}", r3.notices);

        // Something else deferred: the gateway epoch still declares it in view.
        let db = conversation().await;
        let r1 = turn(
            &db,
            "u1",
            &work,
            &["mcp__s__a"],
            "work",
            ToolProjection::AnthropicServerSearch,
        )
        .await
        .unwrap();
        let a1 = append_row(
            &db,
            r1.cursor.as_deref().unwrap(),
            server_hit_row("a1", "claude-opus-5-5", "mcp__s__a"),
        )
        .await;
        let gateway = [def("read_file", "r"), def("mcp__s__b", "b")];
        let r2 = turn(&db, &a1, &gateway, &["mcp__s__b"], "work", GATEWAY).await.unwrap();
        assert_eq!(r2.frozen.projection, GATEWAY);
        assert!(names(&r2.frozen).contains(&"mcp__s__a"));
        assert!(!r2.frozen.deferred.contains("mcp__s__a"));
    }

    /// The names the adapter receives in `tools` once the epoch's projection
    /// has been applied - what a reference has to find.
    fn on_the_wire(frozen: &Frozen) -> Vec<String> {
        let mut defs = frozen.tool_defs.clone();
        let mut params = crate::provider::ChatParams::default();
        crate::agent::deferred_tools::DeferredToolSession::from_frozen(&mut defs, frozen, &mut params);
        defs.into_iter().map(|d| d.name).collect()
    }

    /// Wanted or not, a tool a replayed block names must be in `tools`. With
    /// deferred mode off and the tool still enabled, the gateway would take
    /// a deferred declaration of it off the wire; it is declared in view.
    #[tokio::test]
    async fn a_found_tool_still_wanted_stays_on_the_wire_under_the_gateway() {
        let db = conversation().await;
        let work = [def("read_file", "r"), def("mcp__s__a", "a"), def("mcp__s__b", "b")];
        let deferred = ["mcp__s__a", "mcp__s__b"];
        let r1 = turn(
            &db,
            "u1",
            &work,
            &deferred,
            "work",
            ToolProjection::AnthropicServerSearch,
        )
        .await
        .unwrap();
        let a1 = append_row(
            &db,
            r1.cursor.as_deref().unwrap(),
            server_hit_row("a1", "claude-opus-5-5", "mcp__s__a"),
        )
        .await;
        let r2 = turn(&db, &a1, &work, &deferred, "work", GATEWAY).await.unwrap();
        assert!(r2.opened && r2.frozen.projection == GATEWAY);
        assert!(!r2.frozen.deferred.contains("mcp__s__a"));
        assert!(
            r2.frozen.deferred.contains("mcp__s__b"),
            "what nothing refers to stays deferred"
        );
        assert!(r2.available.contains("mcp__s__a"), "still wanted, still offered");
        let wire = on_the_wire(&r2.frozen);
        assert!(wire.iter().any(|n| n == "mcp__s__a"), "{wire:?}");
        assert!(!wire.iter().any(|n| n == "mcp__s__b"), "{wire:?}");
        let r3 = turn(&db, r2.cursor.as_deref().unwrap(), &work, &deferred, "work", GATEWAY)
            .await
            .unwrap();
        assert!(!r3.opened, "in view already");
    }

    /// A sibling that never saw the hit opened the gateway epoch and declared
    /// the tool deferred - off the wire. The branch that saw it, wanting the
    /// tool or not, declares afresh.
    #[tokio::test]
    async fn a_gateway_epoch_holding_the_found_tool_deferred_is_declared_afresh() {
        for keep in [true, false] {
            let db = conversation().await;
            let work = [def("read_file", "r"), def("mcp__s__a", "a"), def("mcp__s__b", "b")];
            let deferred = ["mcp__s__a", "mcp__s__b"];
            let r1 = turn(
                &db,
                "u1",
                &work,
                &deferred,
                "work",
                ToolProjection::AnthropicServerSearch,
            )
            .await
            .unwrap();
            let a1 = append_row(
                &db,
                r1.cursor.as_deref().unwrap(),
                server_hit_row("a1", "claude-opus-5-5", "mcp__s__a"),
            )
            .await;
            let sibling = turn(&db, r1.cursor.as_deref().unwrap(), &work, &deferred, "work", GATEWAY)
                .await
                .unwrap();
            assert!(sibling.frozen.deferred.contains("mcp__s__a"));
            let now: Vec<ToolDefinition> = match keep {
                true => work.to_vec(),
                false => vec![def("read_file", "r"), def("mcp__s__b", "b")],
            };
            let r3 = turn(&db, &a1, &now, &deferred, "work", GATEWAY).await.unwrap();
            assert!(r3.opened, "keep={keep}");
            let wire = on_the_wire(&r3.frozen);
            assert!(wire.iter().any(|n| n == "mcp__s__a"), "keep={keep}: {wire:?}");
            assert_eq!(r3.available.contains("mcp__s__a"), keep);
        }
    }

    /// Blocks only refer to anything when the adapter replays them. Another
    /// adapter under the same model name sends none, so nothing is carried
    /// to it.
    #[tokio::test]
    async fn blocks_another_adapter_does_not_replay_refer_to_nothing() {
        let db = conversation().await;
        let work = [def("read_file", "r"), def("mcp__s__a", "a")];
        let r1 = turn(
            &db,
            "u1",
            &work,
            &["mcp__s__a"],
            "work",
            ToolProjection::AnthropicServerSearch,
        )
        .await
        .unwrap();
        let a1 = append_row(
            &db,
            r1.cursor.as_deref().unwrap(),
            server_hit_row("a1", "claude-opus-5-5", "mcp__s__a"),
        )
        .await;
        let none = HashSet::new();
        let plan = [def("read_file", "r")];
        let r2 = reconcile(
            &db,
            "c1",
            "t1",
            Some(a1),
            Desired {
                tool_defs: &plan,
                deferred: &none,
                mode: "plan",
                search: GATEWAY,
                helpers: &crate::agent::deferred_tools::helpers(GATEWAY),
                wire_shape: "",
                model: "claude-opus-5-5",
                provider_id: None,
                replays_anthropic_blocks: false,
                search_shape: "",
            },
        )
        .await
        .unwrap();
        assert_eq!(names(&r2.frozen), ["read_file"]);
    }

    /// A client result rendered as text refers to nothing, but the definition
    /// it froze is still the one a server reference can be declared with when
    /// the ledger never held the tool (a conversation older than the ledger).
    #[tokio::test]
    async fn a_text_result_still_supplies_the_definition_a_server_reference_needs() {
        let db = conversation().await;
        let search = ToolProjection::AnthropicServerSearch;
        let r1 = turn(&db, "u1", &[def("read_file", "r")], &[], "work", search)
            .await
            .unwrap();
        let mcp = def("mcp__s__a", "a");
        let found = append_row(&db, r1.cursor.as_deref().unwrap(), search_result_row("found", &mcp)).await;
        let a1 = append_row(&db, &found, server_hit_row("a1", "claude-opus-5-5", "mcp__s__a")).await;
        let r2 = turn(&db, &a1, &[def("read_file", "r")], &[], "work", search)
            .await
            .unwrap();
        assert!(names(&r2.frozen).contains(&"mcp__s__a"), "{:?}", names(&r2.frozen));
        assert!(on_the_wire(&r2.frozen).iter().any(|n| n == "mcp__s__a"));
    }

    /// A reference with no definition anywhere cannot be declared, so it does
    /// not reopen the set every turn under the gateway.
    #[tokio::test]
    async fn an_undefinable_reference_does_not_reopen_the_set_every_turn() {
        let db = conversation().await;
        let work = [def("read_file", "r"), def("mcp__s__a", "a")];
        let r1 = turn(
            &db,
            "u1",
            &work,
            &["mcp__s__a"],
            "work",
            ToolProjection::AnthropicServerSearch,
        )
        .await
        .unwrap();
        let a1 = append_row(
            &db,
            r1.cursor.as_deref().unwrap(),
            server_hit_row("a1", "claude-opus-5-5", "mcp__s__ghost"),
        )
        .await;
        let plan = [def("read_file", "r")];
        let r2 = turn(&db, &a1, &plan, &[], "plan", GATEWAY).await.unwrap();
        assert!(r2.opened);
        let r3 = turn(&db, r2.cursor.as_deref().unwrap(), &plan, &[], "plan", GATEWAY)
            .await
            .unwrap();
        assert!(!r3.opened);
    }

    /// A gateway epoch opened on a branch that never saw the hit cannot take
    /// the tool as an appended declaration, which is deferred and so off the
    /// wire there: the branch that saw it declares afresh.
    #[tokio::test]
    async fn a_reference_a_gateway_epoch_lacks_opens_a_fresh_one() {
        let db = conversation().await;
        let work = [def("read_file", "r"), def("mcp__s__a", "a")];
        let r1 = turn(
            &db,
            "u1",
            &work,
            &["mcp__s__a"],
            "work",
            ToolProjection::AnthropicServerSearch,
        )
        .await
        .unwrap();
        let a1 = append_row(
            &db,
            r1.cursor.as_deref().unwrap(),
            server_hit_row("a1", "claude-opus-5-5", "mcp__s__a"),
        )
        .await;
        let gateway = [def("read_file", "r"), def("mcp__s__b", "b")];
        let sibling = turn(
            &db,
            r1.cursor.as_deref().unwrap(),
            &gateway,
            &["mcp__s__b"],
            "work",
            GATEWAY,
        )
        .await
        .unwrap();
        assert!(sibling.opened && !names(&sibling.frozen).contains(&"mcp__s__a"));
        let r3 = turn(&db, &a1, &gateway, &["mcp__s__b"], "work", GATEWAY).await.unwrap();
        assert!(r3.opened, "an appended declaration would be deferred, off the wire");
        assert!(names(&r3.frozen).contains(&"mcp__s__a"));
        assert!(!r3.frozen.deferred.contains("mcp__s__a"));
    }

    /// A name a search result gives that nothing ever declared - not even a
    /// name any provider accepts - is not announced: no definition means no
    /// declaration, and a notice under a malformed name would stop every
    /// later turn from reading the path.
    #[tokio::test]
    async fn a_reference_nothing_declared_is_not_announced() {
        let db = conversation().await;
        let search = ToolProjection::AnthropicServerSearch;
        let work = [def("read_file", "r"), def("mcp__s__a", "a")];
        let r1 = turn(&db, "u1", &work, &["mcp__s__a"], "work", search).await.unwrap();
        let a1 = append_row(
            &db,
            r1.cursor.as_deref().unwrap(),
            server_hit_row("a1", "claude-opus-5-5", "not a tool name!"),
        )
        .await;
        let r2 = turn(&db, &a1, &work, &["mcp__s__a"], "work", search).await.unwrap();
        assert!(!r2.opened && r2.notices.is_empty(), "{:?}", r2.notices);
        turn(
            &db,
            r2.cursor.as_deref().unwrap(),
            &work,
            &["mcp__s__a"],
            "work",
            search,
        )
        .await
        .expect("the path still reads");
    }

    /// Two branches share the hit. One opens the new epoch and carries the
    /// tool; the other continues that epoch and still has to be told it is
    /// gone - once.
    #[tokio::test]
    async fn every_branch_that_saw_the_hit_is_told_the_tool_is_gone_once() {
        let db = conversation().await;
        let search = ToolProjection::AnthropicClientReference;
        let mcp = def("mcp__s__a", "a");
        let r1 = turn(
            &db,
            "u1",
            &[def("read_file", "r"), mcp.clone()],
            &["mcp__s__a"],
            "work",
            search,
        )
        .await
        .unwrap();
        let found = append_row(&db, r1.cursor.as_deref().unwrap(), search_result_row("found", &mcp)).await;
        let plan = [def("read_file", "r")];
        let a = turn(&db, &found, &plan, &[], "plan", search).await.unwrap();
        assert!(a.opened && a.notices.iter().any(|n| n.contains("mcp__s__a")));

        let b = turn(&db, &found, &plan, &[], "plan", search).await.unwrap();
        assert!(!b.opened);
        assert!(b.notices.iter().any(|n| n.contains("mcp__s__a")), "{:?}", b.notices);
        let b2 = turn(&db, b.cursor.as_deref().unwrap(), &plan, &[], "plan", search)
            .await
            .unwrap();
        assert!(b2.notices.is_empty(), "{:?}", b2.notices);
    }

    /// Once compaction hides a notice, the model no longer knows what it said;
    /// the set is declared afresh rather than trusted to a summary.
    #[tokio::test]
    async fn notices_hidden_by_compaction_open_a_new_epoch() {
        let db = conversation().await;
        let both = [def("read_file", "r"), def("write_file", "w")];
        let r1 = turn(&db, "u1", &both, &[], "work", GATEWAY).await.unwrap();
        let r2 = turn(&db, r1.cursor.as_deref().unwrap(), &both[..1], &[], "work", GATEWAY)
            .await
            .unwrap();
        let notice_id = r2.cursor.clone().unwrap();
        crate::db::sea::execute_for_tests(
            &db,
            &format!(
                "INSERT INTO messages (id, conversation_id, role, content, parent_id, created_at) \
                 VALUES ('u2', 'c1', 'user', 'more', '{notice_id}', 3); \
                 INSERT INTO messages (id, conversation_id, role, content, is_compact_summary, compact_anchor_id, created_at) \
                 VALUES ('s1', 'c1', 'assistant', 'summary', 1, 'u2', 4);"
            ),
        )
        .await
        .unwrap();
        let r3 = turn(&db, "u2", &both[..1], &[], "work", GATEWAY).await.unwrap();
        assert!(r3.opened, "the removal notice is behind the anchor");
        assert_eq!(names(&r3.frozen), ["read_file"]);
        let r4 = turn(&db, r3.cursor.as_deref().unwrap(), &both[..1], &[], "work", GATEWAY)
            .await
            .unwrap();
        assert!(!r4.opened, "and only once");
    }

    #[tokio::test]
    async fn a_tool_that_could_not_be_declared_is_not_available() {
        let db = conversation().await;
        let defs = [def("read_file", "r"), def("1bad", "x")];
        let r = turn(&db, "u1", &defs, &[], "work", GATEWAY).await.unwrap();
        assert_eq!(r.available, HashSet::from(["read_file".to_owned()]));
        let gateway = [def("read_file", "r"), def("mcp__s__a", "a")];
        let g = turn(
            &db,
            r.cursor.as_deref().unwrap(),
            &gateway,
            &["mcp__s__a"],
            "work",
            GATEWAY,
        )
        .await
        .unwrap();
        assert!(
            !g.available.contains("call_tool") && !g.available.contains("search_tools"),
            "helpers are intercepted, never dispatched to"
        );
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

    /// A fresh epoch does not rewrite the notices before it, so it says that
    /// they no longer apply — once, and only where there are any.
    #[tokio::test]
    async fn a_fresh_epoch_supersedes_older_notices_on_the_live_path() {
        let db = conversation().await;
        let both = [def("read_file", "r"), def("write_file", "w")];
        let r1 = turn(&db, "u1", &both, &[], "work", GATEWAY).await.unwrap();
        let r2 = turn(&db, r1.cursor.as_deref().unwrap(), &both[..1], &[], "work", GATEWAY)
            .await
            .unwrap();
        assert!(r2.notices[0].contains("no longer available"));
        let r3 = turn(&db, r2.cursor.as_deref().unwrap(), &both, &[], "plan", GATEWAY)
            .await
            .unwrap();
        assert!(r3.opened);
        assert_eq!(r3.notices.len(), 1);
        assert!(r3.notices[0].contains("declared afresh"), "{}", r3.notices[0]);

        // What the next turn replays: the old "no longer available" first,
        // then the reset after it.
        let rows = db
            .read(async |tx| crate::db::sea::ops::message::list(tx, "c1").await)
            .await
            .unwrap();
        let context = crate::db::sea::ops::message::active_context(&rows, r3.cursor.as_deref());
        let replayed: Vec<&str> = context
            .live()
            .iter()
            .filter(|m| m.role == "context")
            .map(|m| m.content.as_str())
            .collect();
        assert_eq!(replayed.len(), 2);
        assert!(replayed[0].contains("no longer available") && replayed[1].contains("declared afresh"));

        // A fresh epoch with nothing before it says nothing.
        let r4 = turn(&db, "u1", &both, &[], "review", GATEWAY).await.unwrap();
        assert!(r4.opened && r4.notices.is_empty());
    }

    /// A sibling branch that continues an epoch opened elsewhere gets its own
    /// reset, once.
    #[tokio::test]
    async fn a_sibling_continuing_a_newer_epoch_gets_its_own_reset() {
        let db = conversation().await;
        let both = [def("read_file", "r"), def("write_file", "w")];
        let r1 = turn(&db, "u1", &both, &[], "work", GATEWAY).await.unwrap();
        let r2 = turn(&db, r1.cursor.as_deref().unwrap(), &both[..1], &[], "work", GATEWAY)
            .await
            .unwrap();
        let removal = r2.cursor.clone().unwrap();
        // Branch A: a mode change opens epoch 2 with its reset.
        let a = turn(&db, &removal, &both, &[], "plan", GATEWAY).await.unwrap();
        assert!(a.opened && a.notices[0].contains("declared afresh"));
        // Branch B, also from the removal notice: epoch 2 already exists.
        crate::db::sea::execute_for_tests(
            &db,
            &format!(
                "INSERT INTO messages (id, conversation_id, role, content, parent_id, created_at) \
                 VALUES ('b1', 'c1', 'user', 'other way', '{removal}', 5);"
            ),
        )
        .await
        .unwrap();
        let b = turn(&db, "b1", &both, &[], "plan", GATEWAY).await.unwrap();
        assert!(!b.opened);
        assert_eq!(b.notices.len(), 1, "{:?}", b.notices);
        assert!(b.notices[0].contains("declared afresh"));
        let b_again = turn(&db, b.cursor.as_deref().unwrap(), &both, &[], "plan", GATEWAY)
            .await
            .unwrap();
        assert!(b_again.notices.is_empty(), "said once on this branch too");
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
        crate::db::sea::execute_for_tests(
            &db,
            "INSERT INTO messages (id, conversation_id, role, content, source, parent_id, created_at) \
             VALUES ('x2', 'c1', 'context', 'x', 'tools|0|add|read_file', 'u1', 2), \
                    ('x3', 'c1', 'context', 'x', 'tools|01|add|read_file', 'u1', 2), \
                    ('x4', 'c1', 'context', 'x', 'tools|1|remove|read_file|junk', 'u1', 2);",
        )
        .await
        .unwrap();
        for bad in ["x2", "x3", "x4"] {
            assert!(
                turn(&db, bad, &[def("read_file", "r")], &[], "work", GATEWAY)
                    .await
                    .is_err(),
                "{bad}"
            );
        }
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
