//! Shared IPC contracts for layered memory management and subjects.

use sea_orm::Iterable;
use serde::{Deserialize, Serialize};

use crate::db::entity::memory::{self, DeletedBy, MemoryScope, MemoryType, Origin, Visibility};
use crate::db::entity::memory_subject;
use crate::ipc::RequiredNullable;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum MemoryListFilter {
    /// Empty struct variant (not a unit variant) so `serde(deny_unknown_fields)`
    /// actually rejects extraneous keys beside `"kind": "all"`.
    All {},
    Project {
        project_id: String,
    },
    Trash {
        limit: RequiredNullable<i64>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryListRequest {
    pub filter: MemoryListFilter,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryCreateRequest {
    pub scope: MemoryScope,
    pub project_id: RequiredNullable<String>,
    pub subject_scope_id: RequiredNullable<String>,
    pub key: String,
    pub content: String,
    pub memory_type: RequiredNullable<MemoryType>,
    pub owner_only: RequiredNullable<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryUpdateRequest {
    pub id: String,
    pub content: Option<String>,
    pub memory_type: Option<MemoryType>,
    pub owner_only: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryDeleteRequest {
    pub ids: Vec<String>,
    pub permanent: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryRestoreRequest {
    pub ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemorySubjectDeleteRequest {
    pub subject_scope_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemorySubjectUpdateRequest {
    pub subject_scope_id: String,
    pub is_pinned: RequiredNullable<bool>,
    pub opted_out: RequiredNullable<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MemoryInfoResponse {
    pub id: String,
    pub scope_type: MemoryScope,
    pub scope_id: String,
    pub key: String,
    pub content: String,
    pub memory_type: MemoryType,
    pub subject_scope_id: Option<String>,
    pub origin: Origin,
    pub visibility: Visibility,
    pub source_session_id: Option<String>,
    pub deleted_at: Option<i64>,
    pub deleted_by: Option<DeletedBy>,
    pub created_at: i64,
    pub updated_at: i64,
}

impl From<memory::Model> for MemoryInfoResponse {
    fn from(row: memory::Model) -> Self {
        Self {
            id: row.id,
            scope_type: row.scope_type,
            scope_id: row.scope_id,
            key: row.key,
            content: row.content,
            memory_type: row.memory_type,
            subject_scope_id: row.subject_scope_id,
            origin: row.origin,
            visibility: row.visibility,
            source_session_id: row.source_session_id,
            deleted_at: row.deleted_at,
            deleted_by: row.deleted_by,
            created_at: row.created_at,
            updated_at: row.updated_at,
        }
    }
}

pub type MemoryListResponse = Vec<MemoryInfoResponse>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MemorySubjectInfoResponse {
    pub scope_id: String,
    pub display_name: Option<String>,
    pub last_seen_at: i64,
    pub created_at: i64,
    pub is_protected: bool,
    pub is_pinned: bool,
    pub opted_out: bool,
}

impl From<memory_subject::Model> for MemorySubjectInfoResponse {
    fn from(row: memory_subject::Model) -> Self {
        Self {
            scope_id: row.scope_id,
            display_name: row.display_name,
            last_seen_at: row.last_seen_at,
            created_at: row.created_at,
            is_protected: row.is_protected.get(),
            is_pinned: row.is_pinned.get(),
            opted_out: row.opted_out.get(),
        }
    }
}

pub type MemorySubjectListResponse = Vec<MemorySubjectInfoResponse>;

/// Enum values live in Rust and reach the front end through here, so the UI
/// never keeps its own copy that can drift out of sync.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MemoryEnumsResponse {
    pub scopes: Vec<MemoryScope>,
    pub origins: Vec<Origin>,
    pub visibilities: Vec<Visibility>,
    pub memory_types: Vec<MemoryType>,
}

impl MemoryEnumsResponse {
    pub fn all() -> Self {
        Self {
            scopes: MemoryScope::iter().collect(),
            origins: Origin::iter().collect(),
            visibilities: Visibility::iter().collect(),
            memory_types: MemoryType::iter().collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn memory_list_filter_validates_tagged_variants_and_rejects_omitted_or_unknown_fields() {
        let all: MemoryListRequest = serde_json::from_value(json!({ "filter": { "kind": "all" } })).unwrap();
        assert_eq!(all.filter, MemoryListFilter::All {});

        let project: MemoryListRequest = serde_json::from_value(json!({
            "filter": { "kind": "project", "project_id": "proj-1" }
        }))
        .unwrap();
        assert_eq!(
            project.filter,
            MemoryListFilter::Project {
                project_id: "proj-1".into()
            }
        );

        let trash_null: MemoryListRequest = serde_json::from_value(json!({
            "filter": { "kind": "trash", "limit": null }
        }))
        .unwrap();
        assert_eq!(
            trash_null.filter,
            MemoryListFilter::Trash {
                limit: RequiredNullable(None)
            }
        );

        let trash_some: MemoryListRequest = serde_json::from_value(json!({
            "filter": { "kind": "trash", "limit": 50 }
        }))
        .unwrap();
        assert_eq!(
            trash_some.filter,
            MemoryListFilter::Trash {
                limit: RequiredNullable(Some(50))
            }
        );

        // Omitting `limit` on trash must fail (`RequiredNullable`).
        assert!(serde_json::from_value::<MemoryListRequest>(json!({ "filter": { "kind": "trash" } })).is_err());
        // Unknown variant / extra field must fail.
        assert!(serde_json::from_value::<MemoryListRequest>(json!({ "filter": { "kind": "future" } })).is_err());
        assert!(
            serde_json::from_value::<MemoryListRequest>(json!({ "filter": { "kind": "all", "extra": true } })).is_err()
        );
    }

    #[test]
    fn memory_create_update_and_subject_requests_enforce_strict_contracts() {
        let valid_create = json!({
            "scope": "project",
            "project_id": "proj-1",
            "subject_scope_id": null,
            "key": "style",
            "content": "concise",
            "memory_type": "preference",
            "owner_only": false
        });
        assert!(serde_json::from_value::<MemoryCreateRequest>(valid_create.clone()).is_ok());

        for key in ["project_id", "subject_scope_id", "memory_type", "owner_only"] {
            let mut omitted = valid_create.clone();
            omitted.as_object_mut().unwrap().remove(key);
            assert!(
                serde_json::from_value::<MemoryCreateRequest>(omitted).is_err(),
                "omitting {key} must fail"
            );
        }

        assert!(
            serde_json::from_value::<MemoryUpdateRequest>(json!({
                "id": "memory-1",
                "memory_type": "preference"
            }))
            .is_ok()
        );
        assert!(
            serde_json::from_value::<MemoryUpdateRequest>(json!({
                "id": "memory-1",
                "memory_type": "future"
            }))
            .is_err()
        );

        assert!(
            serde_json::from_value::<MemorySubjectUpdateRequest>(json!({
                "subject_scope_id": "channel:42",
                "is_pinned": true,
                "opted_out": null
            }))
            .is_ok()
        );
        assert!(
            serde_json::from_value::<MemorySubjectUpdateRequest>(json!({
                "subject_scope_id": "channel:42",
                "is_pinned": true
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<MemorySubjectUpdateRequest>(json!({
                "subject_scope_id": "channel:42",
                "is_pinned": true,
                "opted_out": null,
                "extra": true
            }))
            .is_err()
        );
    }

    #[test]
    fn memory_enums_response_serializes_closed_typed_variants() {
        let enums = serde_json::to_value(MemoryEnumsResponse::all()).unwrap();
        assert_eq!(
            enums,
            json!({
                "scopes": MemoryScope::all(),
                "origins": Origin::all(),
                "visibilities": Visibility::all(),
                "memory_types": MemoryType::all(),
            })
        );
    }
}
