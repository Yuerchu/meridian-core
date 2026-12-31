//! Shared IPC contracts for conversation todo lists and checklist items.

use serde::{Deserialize, Serialize};

use crate::db::entity::{todo_item, todo_list};
use crate::db::sea::ops::todo::TodoListView;

pub use crate::db::entity::todo_item::ItemStatus as TodoItemStatus;
pub use crate::db::entity::todo_list::ListStatus as TodoListStatus;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TodoListReadRequest {
    pub conversation_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TodoListInfoResponse {
    pub id: String,
    pub conversation_id: String,
    pub title: String,
    pub status: TodoListStatus,
    pub created_at: i64,
    pub updated_at: i64,
}

impl From<todo_list::Model> for TodoListInfoResponse {
    fn from(row: todo_list::Model) -> Self {
        Self {
            id: row.id,
            conversation_id: row.conversation_id,
            title: row.title,
            status: row.status,
            created_at: row.created_at,
            updated_at: row.updated_at,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TodoItemInfoResponse {
    pub id: String,
    pub list_id: String,
    pub content: String,
    pub active_form: String,
    pub status: TodoItemStatus,
    pub sort_order: i32,
    pub created_at: i64,
}

impl From<todo_item::Model> for TodoItemInfoResponse {
    fn from(row: todo_item::Model) -> Self {
        Self {
            id: row.id,
            list_id: row.list_id,
            content: row.content,
            active_form: row.active_form,
            status: row.status,
            sort_order: row.sort_order,
            created_at: row.created_at,
        }
    }
}

pub type TodoItemListResponse = Vec<TodoItemInfoResponse>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TodoInfoResponse {
    pub list: TodoListInfoResponse,
    pub items: Vec<TodoItemInfoResponse>,
}

impl From<TodoListView> for TodoInfoResponse {
    fn from(view: TodoListView) -> Self {
        Self {
            list: view.list.into(),
            items: view.items.into_iter().map(Into::into).collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn todo_list_read_request_rejects_unknown_fields() {
        let valid = json!({ "conversation_id": "conv-1" });
        let parsed: TodoListReadRequest = serde_json::from_value(valid.clone()).unwrap();
        assert_eq!(parsed.conversation_id, "conv-1");

        let mut extra = valid;
        extra["extra"] = json!(true);
        assert!(serde_json::from_value::<TodoListReadRequest>(extra).is_err());
    }
}
