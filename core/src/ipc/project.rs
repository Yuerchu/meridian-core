//! Shared IPC contracts for project CRUD requests and responses.

use serde::{Deserialize, Serialize};

use crate::db::entity::project::{self, ProjectSource};
use crate::ipc::RequiredNullable;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectCreateRequest {
    pub name: String,
    pub path: RequiredNullable<String>,
    pub source_type: ProjectSource,
    pub source_id: RequiredNullable<String>,
    pub assistant_id: RequiredNullable<String>,
    pub description: RequiredNullable<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectUpdateRequest {
    pub id: String,
    pub name: Option<String>,
    pub path: Option<String>,
    pub assistant_id: Option<String>,
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectDeleteRequest {
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProjectInfoResponse {
    pub id: String,
    pub name: String,
    pub path: Option<String>,
    pub source_type: ProjectSource,
    pub source_id: Option<String>,
    pub channel_kind: Option<String>,
    pub assistant_id: Option<String>,
    pub description: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

impl From<project::Model> for ProjectInfoResponse {
    fn from(row: project::Model) -> Self {
        Self {
            id: row.id,
            name: row.name,
            path: row.path,
            source_type: row.source_type,
            source_id: row.source_id,
            channel_kind: row.channel_kind,
            assistant_id: row.assistant_id,
            description: row.description,
            created_at: row.created_at,
            updated_at: row.updated_at,
        }
    }
}

pub type ProjectListResponse = Vec<ProjectInfoResponse>;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn project_create_requires_nullable_keys_and_rejects_unknown_fields() {
        let valid = json!({
            "name": "Meridian",
            "path": null,
            "source_type": "local",
            "source_id": null,
            "assistant_id": null,
            "description": null
        });
        assert!(serde_json::from_value::<ProjectCreateRequest>(valid.clone()).is_ok());

        let mut omitted = valid.clone();
        omitted.as_object_mut().unwrap().remove("description");
        assert!(serde_json::from_value::<ProjectCreateRequest>(omitted).is_err());

        let mut extra = valid;
        extra["extra"] = json!(1);
        assert!(serde_json::from_value::<ProjectCreateRequest>(extra).is_err());
    }
}
