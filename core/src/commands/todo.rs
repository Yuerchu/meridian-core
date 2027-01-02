//! Shared todo list command handlers.

use crate::commands::CommandCtx;
use crate::db::sea::ops::todo as todo_ops;
use crate::ipc::todo::{TodoInfoResponse, TodoListReadRequest};

/// The checklist the model is currently working through, if any.
pub async fn get_todo_list(ctx: &CommandCtx, request: TodoListReadRequest) -> Result<Option<TodoInfoResponse>, String> {
    let view = ctx
        .db
        .read(async |tx| todo_ops::get_active_view(tx, &request.conversation_id).await)
        .await
        .map_err(|e| e.to_string())?;
    Ok(view.map(Into::into))
}
