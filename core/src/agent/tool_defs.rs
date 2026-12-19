//! Assembly of the tool definitions sent to a provider.
//!
//! Both the desktop chat loop and the OneBot loop build this list, and the
//! generated manual reads it to describe what Meridian can do. Keeping the
//! assembly here is what makes the manual a single source of truth: a tool that
//! disappears from the registry disappears from the manual with it.

use crate::db::entity::skill;
use crate::provider::ToolDefinition;
use crate::tools::ToolRegistry;

use super::modes::Modes;
use super::skills::{MAX_AVAILABLE_SKILLS, is_valid_slug};
use super::sub_agents::{RUN_AGENT_TOOL, SubAgentCatalog};

pub const LOAD_SKILL_TOOL: &str = "load_skill";

/// Narrow the tool set to what the current mode allows.
///
/// Runs after the assistant's own filtering and can only ever take tools away —
/// a mode that could add them would be a way around the user's configuration.
/// The exception is the mode's exit tool, which is pulled straight from the
/// registry: no assistant enables it in advance because it means nothing
/// outside the mode.
///
/// Doing this here, while the payload is being assembled, is the whole point.
/// A tool the model cannot see needs no instructions telling it not to call
/// that tool.
pub(crate) fn apply_mode(defs: &mut Vec<ToolDefinition>, modes: Modes, registry: &ToolRegistry) {
    let mode = modes.spec();
    // Transition tools belong to the mode that declares them, and which ones
    // apply depends entirely on where the conversation currently is. Stripping
    // all of them first means the answer comes from `offered_tools` alone
    // -- no ordinary conversation is shown `exit_plan`, and no planning
    // conversation is shown a second way in.
    // Computed from the working tools only, so a transition tool left over in
    // the input cannot make another one look necessary.
    let working: Vec<String> = defs
        .iter()
        .map(|d| d.name.clone())
        .filter(|n| !super::modes::transition_tools().any(|t| t == n) && !super::modes::owned_tools().any(|t| t == n))
        .collect();
    // A runner that cannot switch modes is offered neither way. Left in, the
    // model calls one and gets back the registry tool's refusal to be called
    // outside the loop -- as a tool result, in its own transcript.
    let offered = if modes.switchable() {
        mode.offered_tools(&working, registry)
    } else {
        Vec::new()
    };
    defs.retain(|d| {
        let name = d.name.as_str();
        let mode_tool =
            super::modes::transition_tools().any(|t| t == name) || super::modes::owned_tools().any(|t| t == name);
        !mode_tool || offered.contains(&name)
    });

    if let Some(keeps) = mode.tools {
        defs.retain(|d| {
            registry.builtin_spec(&d.name).is_some_and(|s| keeps(&s)) || offered.contains(&d.name.as_str())
        });
    }

    for name in offered {
        if defs.iter().any(|d| d.name == name) {
            continue;
        }
        if let Some(tool) = registry.get(name) {
            defs.push(ToolDefinition {
                name: tool.name().to_string(),
                description: tool.description().to_string(),
                parameters: tool.parameters_schema(),
            });
        }
    }
}

/// Builtin + custom + MCP definitions, filtered to what the assistant enables.
/// `enabled` of `None` means every tool is allowed.
pub(crate) fn collect(
    registry: &ToolRegistry,
    mcp_defs: Vec<ToolDefinition>,
    enabled: Option<&[String]>,
) -> Vec<ToolDefinition> {
    let mut defs = registry.definitions();
    defs.extend(mcp_defs);
    match enabled {
        Some(list) => defs.into_iter().filter(|t| list.iter().any(|n| n == &t.name)).collect(),
        None => defs,
    }
}

/// The first stage of skill disclosure: what exists and what each one is for,
/// rendered as the `<available_skills>` block (`catalog_context`).
///
/// `load_skill`'s own definition is static. It used to carry this list in its
/// description and an `enum` on `skill_name`, so installing a skill rewrote a
/// definition the model had already been sent; the list is a frozen context
/// row now, and `load_skill` refuses a name it does not know at execute time,
/// naming the ones it does. With no usable skill the tool is dropped rather
/// than offered with an empty menu — that is a change in which tools exist,
/// not in what one of them says.
pub(crate) fn apply_skill_catalog(defs: &mut Vec<ToolDefinition>, skills: &[skill::Model]) -> Option<String> {
    let idx = defs.iter().position(|d| d.name == LOAD_SKILL_TOOL)?;

    // Names come off disk and so bypassed every Rust-side check; validate here,
    // at the boundary where they turn into something the model reads. A model
    // shown an illegal name will call `load_skill` with it.
    let usable: Vec<&skill::Model> = skills
        .iter()
        .filter(|s| is_valid_slug(&s.llm_name))
        .take(MAX_AVAILABLE_SKILLS)
        .collect();

    if usable.is_empty() {
        defs.remove(idx);
        return None;
    }

    let mut catalog = String::from(
        "<available_skills>
Load one with `load_skill` before acting on a task it covers.
",
    );
    let mut listed: Vec<&str> = Vec::new();
    for s in &usable {
        if listed.contains(&s.llm_name.as_str()) {
            continue;
        }
        listed.push(&s.llm_name);
        let clashes = usable.iter().filter(|o| o.llm_name == s.llm_name).count();
        if clashes > 1 {
            // Surfaced rather than silently resolved: the model should be able to
            // tell the user why the name is unusable. execute() refuses it too.
            catalog.push_str(&format!(
                "- {}: [unavailable — {} skills claim this name]\n",
                s.llm_name, clashes
            ));
        } else {
            catalog.push_str(&format!("- {}: {}\n", s.llm_name, s.llm_description));
        }
    }
    catalog.push_str("</available_skills>");
    Some(catalog)
}

/// Decide whether `run_agent` is offered at all, and render the models it may
/// name as the `<sub_agent_models>` block (`catalog_context`).
///
/// * `None` — this runner has no way to run a sub-agent. The tool goes. Left
///   in, the model calls it and gets the registry entry's refusal back as a
///   tool result, which is the shape of the `enter_plan` leak that reached
///   OneBot for a whole release.
/// * `Some`, empty — delegation works, but no model has been configured well
///   enough to name. The tool stays with no block: `model` is to be omitted,
///   and the runner refuses any name it is given.
/// * `Some`, populated — the roster, prices included, becomes the block.
///
/// The definition itself never changes. It used to gain an `enum` and the
/// roster in its description, or lose its `model` property, so a price change
/// rewrote a definition the model had already been sent.
pub(crate) fn apply_sub_agent_catalog(
    defs: &mut Vec<ToolDefinition>,
    catalog: Option<&SubAgentCatalog>,
) -> Option<String> {
    let idx = defs.iter().position(|d| d.name == RUN_AGENT_TOOL)?;

    let Some(catalog) = catalog else {
        defs.remove(idx);
        return None;
    };

    if catalog.models.is_empty() {
        return None;
    }
    Some(format!(
        "<sub_agent_models>\nValues for `run_agent`'s `model`.{}\n</sub_agent_models>",
        catalog.describe().trim_end()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn skill(dir: &str, name: &str, desc: &str) -> skill::Model {
        skill::Model {
            dir_name: dir.into(),
            llm_name: name.into(),
            llm_description: desc.into(),
            display_name: dir.into(),
            display_description: None,
            source: crate::db::entity::skill::SkillSource::User,
            is_enabled: crate::db::types::SqlBool::TRUE,
            is_builtin: crate::db::types::SqlBool::FALSE,
            mtime_hash: None,
            created_at: 0,
            updated_at: 0,
        }
    }

    fn registry() -> ToolRegistry {
        ToolRegistry::new(
            std::path::PathBuf::from("/nonexistent"),
            std::path::PathBuf::from("/nonexistent"),
            std::sync::Arc::new(crate::redaction::RedactionEngine::disabled()),
        )
    }

    fn named(names: &[&str]) -> Vec<ToolDefinition> {
        names
            .iter()
            .map(|n| ToolDefinition {
                name: (*n).into(),
                description: "d".into(),
                parameters: serde_json::json!({}),
            })
            .collect()
    }

    fn names_of(defs: &[ToolDefinition]) -> Vec<String> {
        defs.iter().map(|d| d.name.clone()).collect()
    }

    /// `run_agent` as the registry hands it over, so the tests act on the real
    /// schema rather than a stand-in that happens to have a `model` property.
    fn run_agent_defs() -> Vec<ToolDefinition> {
        let tool = registry().get(RUN_AGENT_TOOL).expect("registered");
        vec![
            ToolDefinition {
                name: "read_file".into(),
                description: "d".into(),
                parameters: serde_json::json!({}),
            },
            ToolDefinition {
                name: tool.name().into(),
                description: tool.description().into(),
                parameters: tool.parameters_schema(),
            },
        ]
    }

    fn model_property(defs: &[ToolDefinition]) -> Option<&serde_json::Value> {
        defs.iter()
            .find(|d| d.name == RUN_AGENT_TOOL)?
            .parameters
            .get("properties")?
            .get("model")
    }

    fn catalog(names: &[&str]) -> SubAgentCatalog {
        SubAgentCatalog {
            models: names
                .iter()
                .map(|n| crate::agent::sub_agents::AgentModel {
                    provider_id: "p".into(),
                    provider_name: "P".into(),
                    model_id: (*n).into(),
                    display_name: None,
                    context_window: Some(64_000),
                    input_price: Some("0.5".parse().unwrap()),
                    output_price: Some("1".parse().unwrap()),
                    supports_thinking: false,
                })
                .collect(),
        }
    }

    /// A runner with nowhere to run a sub-agent must not be shown the tool. Left
    /// in, the model calls it and the registry entry answers with its refusal to
    /// be called outside the loop — as this turn's tool result, in its own
    /// transcript. That is exactly how `enter_plan` leaked onto OneBot.
    #[test]
    fn a_runner_that_cannot_delegate_is_not_offered_the_tool() {
        let mut defs = run_agent_defs();
        assert_eq!(apply_sub_agent_catalog(&mut defs, None), None);
        assert_eq!(names_of(&defs), ["read_file"]);
    }

    /// Whatever the roster holds, the definition the model sees is the
    /// registry's, byte for byte: a roster change must not rewrite a
    /// definition that has already been sent.
    #[test]
    fn the_definition_is_the_same_whatever_the_roster() {
        let pristine = run_agent_defs();
        for roster in [
            SubAgentCatalog { models: Vec::new() },
            catalog(&["cheap"]),
            catalog(&["cheap", "dear"]),
        ] {
            let mut defs = run_agent_defs();
            apply_sub_agent_catalog(&mut defs, Some(&roster));
            assert_eq!(defs, pristine);
        }
    }

    /// Delegation works but nothing has been configured well enough to name. The
    /// tool stays — the default still resolves — and there is no list to show.
    #[test]
    fn an_empty_roster_keeps_the_tool_and_shows_no_list() {
        let mut defs = run_agent_defs();
        let block = apply_sub_agent_catalog(&mut defs, Some(&SubAgentCatalog { models: Vec::new() }));
        assert!(names_of(&defs).contains(&RUN_AGENT_TOOL.to_string()));
        assert_eq!(block, None);
        assert!(model_property(&defs).is_some(), "the schema is static");
    }

    #[test]
    fn a_roster_becomes_a_readable_block() {
        let mut defs = run_agent_defs();
        let block = apply_sub_agent_catalog(&mut defs, Some(&catalog(&["cheap", "dear"]))).unwrap();
        assert!(
            block.starts_with("<sub_agent_models>") && block.ends_with("</sub_agent_models>"),
            "{block}"
        );
        assert!(block.contains("p:cheap") && block.contains("p:dear"), "{block}");
        assert!(block.contains("64K context"), "{block}");
        assert_eq!(model_property(&defs).unwrap().get("enum"), None);
    }

    /// The function is only ever handed a whole tool set, and most of them do not
    /// contain this tool.
    #[test]
    fn a_tool_set_without_it_is_left_alone() {
        let mut defs = named(&["read_file"]);
        assert_eq!(apply_sub_agent_catalog(&mut defs, None), None);
        assert_eq!(apply_sub_agent_catalog(&mut defs, Some(&catalog(&["m"]))), None);
        assert_eq!(names_of(&defs), ["read_file"]);
    }

    #[test]
    fn work_mode_narrows_nothing_and_offers_the_way_into_plan() {
        let mut defs = named(&["read_file", "write_file", "run_command"]);
        apply_mode(
            &mut defs,
            Modes::Switchable(super::super::modes::resolve(None).unwrap()),
            &registry(),
        );
        assert_eq!(
            names_of(&defs),
            ["read_file", "write_file", "run_command", "enter_plan"],
        );
    }

    #[test]
    fn plan_mode_keeps_readers_and_drops_writers() {
        let mut defs = named(&["read_file", "write_file", "apply_patch", "run_command", "save_memory"]);
        apply_mode(
            &mut defs,
            Modes::Switchable(super::super::modes::resolve(Some("plan")).unwrap()),
            &registry(),
        );

        let names = names_of(&defs);
        assert!(names.contains(&"read_file".to_string()));
        assert!(names.contains(&"run_command".to_string()));
        assert!(names.contains(&"read_plan".to_string()));
        assert!(names.contains(&"update_plan".to_string()));
        assert!(!names.contains(&"write_file".to_string()));
        assert!(!names.contains(&"apply_patch".to_string()));
        assert!(!names.contains(&"save_memory".to_string()));
    }

    #[test]
    fn plan_mode_injects_its_exit_tool() {
        let mut defs = named(&["read_file"]);
        apply_mode(
            &mut defs,
            Modes::Switchable(super::super::modes::resolve(Some("plan")).unwrap()),
            &registry(),
        );
        let exit = defs.iter().find(|d| d.name == "exit_plan").expect("exit tool injected");
        // Pulled from the registry, so the schema the model sees is the real one.
        assert!(!exit.description.is_empty());
        assert_eq!(exit.parameters["properties"], serde_json::json!({}));
        assert_eq!(exit.parameters["additionalProperties"], false);
        assert!(defs.iter().any(|d| d.name == "read_plan"));
        assert!(defs.iter().any(|d| d.name == "update_plan"));
    }

    #[test]
    fn the_exit_tool_is_absent_outside_its_mode() {
        // It lives in the registry, so an assistant with no tool filter would
        // otherwise be offered it in every ordinary conversation.
        let mut defs = named(&["read_file", "exit_plan"]);
        apply_mode(
            &mut defs,
            Modes::Switchable(super::super::modes::resolve(None).unwrap()),
            &registry(),
        );
        // No `enter_plan` either: read_file alone is already read-only, so
        // planning would take nothing away.
        assert_eq!(names_of(&defs), ["read_file"]);
    }

    /// A runner with no transitions port. Left switchable it would be handed
    /// `enter_plan` — a write tool in the set is the whole condition — and
    /// calling it reaches the registry tool, whose refusal to be called outside
    /// the loop lands in the transcript as that turn's tool result.
    #[test]
    fn a_runner_that_cannot_switch_modes_is_offered_neither_way() {
        let mut defs = named(&["read_file", "write_file", "exit_plan"]);
        apply_mode(&mut defs, Modes::Fixed, &registry());
        assert_eq!(names_of(&defs), ["read_file", "write_file"]);
    }

    #[test]
    fn the_way_into_plan_appears_only_when_it_would_restrict_something() {
        let mut read_only = named(&["read_file", "web_search"]);
        apply_mode(
            &mut read_only,
            Modes::Switchable(super::super::modes::resolve(None).unwrap()),
            &registry(),
        );
        assert_eq!(names_of(&read_only), ["read_file", "web_search"]);

        let mut can_edit = named(&["read_file", "write_file"]);
        apply_mode(
            &mut can_edit,
            Modes::Switchable(super::super::modes::resolve(None).unwrap()),
            &registry(),
        );
        assert!(names_of(&can_edit).contains(&"enter_plan".to_string()));
    }

    #[test]
    fn you_cannot_re_enter_the_mode_you_are_already_in() {
        let mut defs = named(&["read_file", "enter_plan"]);
        apply_mode(
            &mut defs,
            Modes::Switchable(super::super::modes::resolve(Some("plan")).unwrap()),
            &registry(),
        );
        let names = names_of(&defs);
        assert!(!names.contains(&"enter_plan".to_string()), "already there");
        assert!(names.contains(&"exit_plan".to_string()), "but can leave");
    }

    #[test]
    fn a_mode_can_only_narrow_never_widen() {
        // The assistant allows two tools; plan mode's whitelist is much wider,
        // but must not hand back anything the assistant had already excluded.
        let mut defs = named(&["read_file", "glob"]);
        apply_mode(
            &mut defs,
            Modes::Switchable(super::super::modes::resolve(Some("plan")).unwrap()),
            &registry(),
        );

        let names = names_of(&defs);
        assert!(
            !names.contains(&"list_directory".to_string()),
            "not enabled by the assistant"
        );
        assert!(
            !names.contains(&"web_search".to_string()),
            "not enabled by the assistant"
        );
        assert_eq!(
            names.len(),
            5,
            "read_file, glob, the two plan document tools and the injected exit tool"
        );
    }

    #[test]
    fn injection_does_not_duplicate_an_existing_definition() {
        let mut defs = named(&["read_file", "exit_plan"]);
        apply_mode(
            &mut defs,
            Modes::Switchable(super::super::modes::resolve(Some("plan")).unwrap()),
            &registry(),
        );
        assert_eq!(defs.iter().filter(|d| d.name == "exit_plan").count(), 1);
    }

    fn defs_with_load_skill() -> Vec<ToolDefinition> {
        vec![
            ToolDefinition {
                name: "read_file".into(),
                description: "Read a file".into(),
                parameters: serde_json::json!({"type": "object", "properties": {}}),
            },
            ToolDefinition {
                name: LOAD_SKILL_TOOL.into(),
                description: "Load a skill.".into(),
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": { "skill_name": { "type": "string" } }
                }),
            },
        ]
    }

    #[test]
    fn catalog_lists_skills_and_leaves_the_definition_alone() {
        let mut defs = defs_with_load_skill();
        let block = apply_skill_catalog(
            &mut defs,
            &[
                skill("pdf-tools", "pdf-tools", "Fill PDF forms"),
                skill("git-helper", "git-helper", "Explain git state"),
            ],
        )
        .unwrap();

        assert!(
            block.starts_with("<available_skills>") && block.ends_with("</available_skills>"),
            "{block}"
        );
        assert!(block.contains("- pdf-tools: Fill PDF forms\n"), "{block}");
        assert!(block.contains("- git-helper: Explain git state\n"), "{block}");
        assert_eq!(defs, defs_with_load_skill(), "the definition is static");
    }

    #[test]
    fn tool_is_dropped_when_nothing_is_bound() {
        let mut defs = defs_with_load_skill();
        assert_eq!(apply_skill_catalog(&mut defs, &[]), None);
        assert!(defs.iter().all(|d| d.name != LOAD_SKILL_TOOL));
        assert_eq!(defs.len(), 1, "other tools must survive");
    }

    #[test]
    fn illegal_names_are_never_shown() {
        let mut defs = defs_with_load_skill();
        let block = apply_skill_catalog(
            &mut defs,
            &[
                skill("good", "good", "Fine"),
                skill("bad", "Not A Slug", "Would be called and refused"),
            ],
        )
        .unwrap();
        assert!(block.contains("- good: Fine"));
        assert!(!block.contains("Not A Slug"), "{block}");
    }

    #[test]
    fn all_names_illegal_drops_the_tool() {
        let mut defs = defs_with_load_skill();
        assert_eq!(apply_skill_catalog(&mut defs, &[skill("bad", "Has Spaces", "x")]), None);
        assert!(defs.iter().all(|d| d.name != LOAD_SKILL_TOOL));
    }

    #[test]
    fn clashing_names_are_flagged_and_listed_once() {
        let mut defs = defs_with_load_skill();
        let block = apply_skill_catalog(
            &mut defs,
            &[
                skill("mine-pdf", "pdf", "Mine"),
                skill("theirs-pdf", "pdf", "Theirs"),
                skill("solo", "solo", "Alone"),
            ],
        )
        .unwrap();

        assert!(
            block.contains("- pdf: [unavailable — 2 skills claim this name]"),
            "{block}"
        );
        assert!(!block.contains("- pdf: Mine"));
        assert_eq!(block.matches("- pdf:").count(), 1, "clashing name appears once");
        assert!(block.contains("- solo: Alone"));
    }

    #[test]
    fn catalog_is_capped() {
        let skills: Vec<skill::Model> = (0..MAX_AVAILABLE_SKILLS + 20)
            .map(|i| skill(&format!("s-{i:03}"), &format!("s-{i:03}"), "d"))
            .collect();
        let mut defs = defs_with_load_skill();
        let block = apply_skill_catalog(&mut defs, &skills).unwrap();
        assert_eq!(block.matches("\n- ").count(), MAX_AVAILABLE_SKILLS);
    }

    #[test]
    fn missing_load_skill_tool_is_a_no_op() {
        let mut defs = vec![ToolDefinition {
            name: "read_file".into(),
            description: "Read a file".into(),
            parameters: serde_json::json!({}),
        }];
        assert_eq!(apply_skill_catalog(&mut defs, &[skill("s", "s", "d")]), None);
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0].description, "Read a file");
    }

    #[test]
    fn collect_filters_to_the_enabled_list() {
        let registry = ToolRegistry::new(
            std::path::PathBuf::from("/nonexistent"),
            std::path::PathBuf::from("/nonexistent"),
            std::sync::Arc::new(crate::redaction::RedactionEngine::disabled()),
        );
        let mcp = vec![ToolDefinition {
            name: "mcp__srv__thing".into(),
            description: "d".into(),
            parameters: serde_json::json!({}),
        }];

        let all = collect(&registry, mcp.clone(), None);
        assert!(all.iter().any(|d| d.name == "read_file"));
        assert!(all.iter().any(|d| d.name == "mcp__srv__thing"));

        let filtered = collect(
            &registry,
            mcp,
            Some(&["read_file".to_string(), "mcp__srv__thing".to_string()]),
        );
        assert_eq!(filtered.len(), 2);
    }
}
