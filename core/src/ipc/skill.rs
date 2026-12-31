//! Shared IPC contracts for skills and skill anchor bindings.

use serde::{Deserialize, Serialize};

use crate::db::entity::skill::{self, SkillSource};
use crate::db::sea::ops::skill_binding::SkillLayer;
use crate::ipc::{RequiredNullable, deserialize_required_nullable};

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkillCreateRequest {
    pub dir_name: String,
    pub llm_description: String,
    pub body: String,
    pub display_name: RequiredNullable<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkillBodyReadRequest {
    pub dir_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkillDeleteRequest {
    pub dir_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkillUpdateRequest {
    pub dir_name: String,
    pub display_name: Option<String>,
    pub llm_description: Option<String>,
    pub body: Option<String>,
    pub is_enabled: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkillBindingListRequest {
    pub layer: SkillLayer,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub anchor_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkillBindingUpdateRequest {
    pub layer: SkillLayer,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub anchor_id: Option<String>,
    pub dir_name: String,
    pub bound: bool,
}

pub type SkillBindingNamesResponse = Vec<String>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SkillInfoResponse {
    pub dir_name: String,
    pub llm_name: String,
    pub llm_description: String,
    pub display_name: String,
    pub display_description: Option<String>,
    pub source: SkillSource,
    pub mtime_hash: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub is_enabled: bool,
    pub is_builtin: bool,
}

impl From<skill::Model> for SkillInfoResponse {
    fn from(row: skill::Model) -> Self {
        Self {
            dir_name: row.dir_name,
            llm_name: row.llm_name,
            llm_description: row.llm_description,
            display_name: row.display_name,
            display_description: row.display_description,
            source: row.source,
            mtime_hash: row.mtime_hash,
            created_at: row.created_at,
            updated_at: row.updated_at,
            is_enabled: row.is_enabled.get(),
            is_builtin: row.is_builtin.get(),
        }
    }
}

pub type SkillListResponse = Vec<SkillInfoResponse>;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn skill_binding_list_request_requires_anchor_id_and_rejects_unknown_fields() {
        let null_anchor = json!({
            "layer": "global",
            "anchor_id": null
        });
        let parsed_null: SkillBindingListRequest = serde_json::from_value(null_anchor.clone()).unwrap();
        assert_eq!(parsed_null.layer, SkillLayer::Global);
        assert_eq!(parsed_null.anchor_id, None);

        let string_anchor = json!({
            "layer": "project",
            "anchor_id": "proj-1"
        });
        let parsed_str: SkillBindingListRequest = serde_json::from_value(string_anchor).unwrap();
        assert_eq!(parsed_str.layer, SkillLayer::Project);
        assert_eq!(parsed_str.anchor_id.as_deref(), Some("proj-1"));

        let mut omitted_anchor = null_anchor.clone();
        omitted_anchor.as_object_mut().unwrap().remove("anchor_id");
        assert!(serde_json::from_value::<SkillBindingListRequest>(omitted_anchor).is_err());

        let mut extra_field = null_anchor;
        extra_field["legacy_layer"] = json!("project");
        assert!(serde_json::from_value::<SkillBindingListRequest>(extra_field).is_err());
    }

    #[test]
    fn skill_binding_update_request_requires_anchor_id_and_rejects_unknown_fields() {
        let null_anchor = json!({
            "layer": "global",
            "anchor_id": null,
            "dir_name": "meridian-diagnostics",
            "bound": true
        });
        let parsed_null: SkillBindingUpdateRequest = serde_json::from_value(null_anchor.clone()).unwrap();
        assert_eq!(parsed_null.layer, SkillLayer::Global);
        assert_eq!(parsed_null.anchor_id, None);
        assert_eq!(parsed_null.dir_name, "meridian-diagnostics");
        assert!(parsed_null.bound);

        let string_anchor = json!({
            "layer": "assistant",
            "anchor_id": "asst-1",
            "dir_name": "meridian-diagnostics",
            "bound": false
        });
        let parsed_str: SkillBindingUpdateRequest = serde_json::from_value(string_anchor).unwrap();
        assert_eq!(parsed_str.layer, SkillLayer::Assistant);
        assert_eq!(parsed_str.anchor_id.as_deref(), Some("asst-1"));
        assert_eq!(parsed_str.dir_name, "meridian-diagnostics");
        assert!(!parsed_str.bound);

        let mut omitted_anchor = null_anchor.clone();
        omitted_anchor.as_object_mut().unwrap().remove("anchor_id");
        assert!(serde_json::from_value::<SkillBindingUpdateRequest>(omitted_anchor).is_err());

        let mut extra_field = null_anchor;
        extra_field["legacy_layer"] = json!("assistant");
        assert!(serde_json::from_value::<SkillBindingUpdateRequest>(extra_field).is_err());
    }
}
