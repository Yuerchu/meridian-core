//! Platform-neutral incremental REST history reconciler.
//!
//! Aligns a remote hosted conversation's authoritative history with Meridian's
//! local `messages` tree using `remote_message_links` for O(1) idempotency.
//!
//! Strategy:
//! 1. Fetch lightweight session meta (`message_count`, `title`). Short-circuit
//!    with 0 message transfers when nothing changed.
//! 2. Fetch incrementally from `max(0, last_synced_message_count - OVERLAP)`
//!    in pages of `PAGE_SIZE`. Verify overlap records match existing links; if
//!    the remote conversation was edited or truncated, fall back to a full scan
//!    from offset 0.
//! 3. In one write transaction, append missing messages, update changed rows in
//!    place, update `remote_message_links` + sync watermark, and inspect the
//!    tail for unclosed client/server tool calls that need resuming.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::db::entity::message;
use crate::db::sea::ops::{
    conversation as conversation_ops, message as message_ops, remote_agent_session as session_ops,
};
use crate::db::types::SqlBool;
use crate::events::ToolOutcome;
use crate::services::Services;
use crate::util::now_ms;

use super::adapter::{
    RemoteAgentAdapter, RemoteMessageRecord, RemoteMessageRole, RemoteToolCall, RemoteToolConfirmationState,
};

const PAGE_SIZE: i64 = 100;
const OVERLAP_ROWS: i64 = 2;

/// Summary of one incremental reconciliation pass.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReconcileReport {
    pub conversation_id: String,
    pub added_messages: u64,
    pub updated_messages: u64,
    pub total_remote_messages: i64,
    pub pending_client_tool_calls: usize,
    pub pending_server_confirmations: usize,
    pub pending_user_inputs: usize,
}

/// Unresolved tool calls sitting at the tail of the reconciled remote transcript.
#[derive(Debug, Clone, Default)]
pub struct PendingTailState {
    pub assistant_message_id: Option<String>,
    pub client_tools: Vec<RemoteToolCall>,
    pub server_confirmations: Vec<RemoteToolCall>,
    pub user_inputs: Vec<RemoteToolCall>,
}

/// Reconcile local Meridian history for `conversation_id` against `adapter`.
pub async fn reconcile_conversation(
    services: &Services,
    adapter: &dyn RemoteAgentAdapter,
    conversation_id: &str,
) -> Result<(ReconcileReport, PendingTailState), String> {
    // pool-read-before-write: read session watermark before remote HTTP fetch; write tx opens after network I/O
    let session = session_ops::get(&services.db, conversation_id)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("conversation `{conversation_id}` has no remote_agent_sessions row"))?;

    let meta = adapter.fetch_session_meta(services, &session.remote_session_id).await?;
    // pool-read-before-write: compare title before remote message pagination; write tx opens after network I/O
    let conv = conversation_ops::get(&services.db, conversation_id)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("conversation `{conversation_id}` not found"))?;

    // Fast path: nothing new on remote and title unchanged.
    if session.last_synced_sequence.is_some()
        && meta.message_count == session.last_synced_message_count
        && (meta.title.is_empty() || conv.title.as_deref() == Some(meta.title.as_str()))
    {
        return Ok((
            ReconcileReport {
                conversation_id: conversation_id.to_owned(),
                added_messages: 0,
                updated_messages: 0,
                total_remote_messages: meta.message_count,
                pending_client_tool_calls: 0,
                pending_server_confirmations: 0,
                pending_user_inputs: 0,
            },
            PendingTailState::default(),
        ));
    }

    // pool-read-before-write: verify overlap window across remote HTTP pagination before opening write tx
    let existing_links = session_ops::list_links(&services.db, conversation_id)
        .await
        .map_err(|e| e.to_string())?;
    let link_map: HashMap<String, (Option<i64>, String)> = existing_links
        .into_iter()
        .map(|l| (l.remote_message_id, (l.remote_sequence, l.meridian_message_id)))
        .collect();

    // Decide incremental start offset; fall back to full scan if remote shrank
    // or overlap verification fails.
    let start_offset =
        if session.last_synced_message_count > 0 && meta.message_count >= session.last_synced_message_count {
            (session.last_synced_message_count - OVERLAP_ROWS).max(0)
        } else {
            0
        };

    let mut fetched = fetch_all_from(services, adapter, &session.remote_session_id, start_offset).await?;

    if start_offset > 0 {
        let overlap_ok =
            fetched
                .iter()
                .take(OVERLAP_ROWS as usize)
                .all(|record| match link_map.get(&record.remote_message_id) {
                    Some((seq, _)) => seq.is_none_or(|s| s == record.remote_sequence),
                    None => false,
                });
        if !overlap_ok {
            fetched = fetch_all_from(services, adapter, &session.remote_session_id, 0).await?;
        }
    }

    fetched.sort_by_key(|r| r.remote_sequence);

    let now = now_ms();
    let title_to_write =
        (!meta.title.is_empty() && conv.title.as_deref() != Some(meta.title.as_str())).then(|| meta.title.clone());
    let agent_model_label = format!("{}:{}", session.adapter_kind, session.remote_agent_name);

    let (added_messages, updated_messages, last_assistant_local_id) = services
        .db
        .write(async |tx| {
            let mut added = 0u64;
            let mut updated = 0u64;
            let mut head = conversation_ops::get(tx, conversation_id)
                .await?
                .and_then(|c| c.head_message_id);
            let mut latest_assistant_local_id: Option<String> = None;
            let mut max_seq = session.last_synced_sequence;

            for record in &fetched {
                max_seq = Some(max_seq.map_or(record.remote_sequence, |prev| prev.max(record.remote_sequence)));

                if let Some(link) = session_ops::get_link(tx, conversation_id, &record.remote_message_id).await? {
                    if record.role == RemoteMessageRole::Assistant {
                        latest_assistant_local_id = Some(link.meridian_message_id.clone());
                    }
                    let changed = update_existing_row(tx, &link.meridian_message_id, record).await?;
                    if changed {
                        updated += 1;
                    }
                    if link.remote_sequence != Some(record.remote_sequence) {
                        session_ops::upsert_link(
                            tx,
                            conversation_id,
                            &record.remote_message_id,
                            Some(record.remote_sequence),
                            &link.meridian_message_id,
                            now,
                        )
                        .await?;
                    }
                    continue;
                }

                let row = build_message_row(conversation_id, record, &agent_model_label);
                let new_id = row.id.clone();
                if record.role == RemoteMessageRole::Assistant {
                    latest_assistant_local_id = Some(new_id.clone());
                }
                message_ops::append(tx, row, head.as_deref()).await?;
                session_ops::upsert_link(
                    tx,
                    conversation_id,
                    &record.remote_message_id,
                    Some(record.remote_sequence),
                    &new_id,
                    now,
                )
                .await?;
                head = Some(new_id);
                added += 1;
            }

            session_ops::update_sync_watermark(tx, conversation_id, max_seq, meta.message_count, now).await?;
            if let Some(title) = title_to_write.as_deref() {
                conversation_ops::update_title(tx, conversation_id, title, now).await?;
            }

            Ok::<_, sea_orm::DbErr>((added, updated, latest_assistant_local_id))
        })
        .await
        .map_err(|e| e.to_string())?;

    let tail = detect_pending_tail(&fetched, last_assistant_local_id);

    if added_messages > 0 || updated_messages > 0 || title_to_write.is_some() {
        let _ = services.events.emit_conversation_updated(conversation_id);
    }

    Ok((
        ReconcileReport {
            conversation_id: conversation_id.to_owned(),
            added_messages,
            updated_messages,
            total_remote_messages: meta.message_count,
            pending_client_tool_calls: tail.client_tools.len(),
            pending_server_confirmations: tail.server_confirmations.len(),
            pending_user_inputs: tail.user_inputs.len(),
        },
        tail,
    ))
}

async fn fetch_all_from(
    services: &Services,
    adapter: &dyn RemoteAgentAdapter,
    remote_session_id: &str,
    mut offset: i64,
) -> Result<Vec<RemoteMessageRecord>, String> {
    let mut all = Vec::new();
    loop {
        let page = adapter
            .fetch_messages(services, remote_session_id, offset, PAGE_SIZE)
            .await?;
        let count = page.len() as i64;
        all.extend(page);
        if count < PAGE_SIZE {
            break;
        }
        offset += count;
    }
    Ok(all)
}

pub(crate) fn serialize_tool_calls_json(tool_calls: &[RemoteToolCall]) -> Option<String> {
    let calls: Vec<crate::provider::ToolCall> = tool_calls
        .iter()
        .filter_map(|tc| {
            let name = tc
                .client_tool_ref
                .as_ref()
                .map(|r| r.original_tool_name.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(tc.name.as_str());
            if tc.id.is_empty() || name.is_empty() {
                return None;
            }
            Some(crate::provider::ToolCall {
                id: tc.id.clone(),
                name: name.to_owned(),
                arguments: tc.arguments.clone(),
            })
        })
        .collect();
    if calls.is_empty() {
        return None;
    }
    Some(crate::agent::tool_calls::serialize_tool_calls_openai(&calls))
}

fn build_message_row(conversation_id: &str, record: &RemoteMessageRecord, model_label: &str) -> message::Model {
    let role = match record.role {
        RemoteMessageRole::User => "user",
        RemoteMessageRole::Assistant => "assistant",
        RemoteMessageRole::Tool => "tool",
        RemoteMessageRole::System => "context",
    };
    let tool_outcome = if record.role == RemoteMessageRole::Tool {
        Some(match record.tool_is_error {
            Some(true) => ToolOutcome::Error.as_str().to_owned(),
            _ => ToolOutcome::Success.as_str().to_owned(),
        })
    } else {
        None
    };

    message::Model {
        id: uuid::Uuid::new_v4().to_string(),
        conversation_id: conversation_id.to_owned(),
        role: role.to_owned(),
        content: record.content.clone(),
        provider_id: None,
        model_id: (record.role == RemoteMessageRole::Assistant).then(|| model_label.to_owned()),
        input_tokens: None,
        output_tokens: None,
        tool_calls: (record.role == RemoteMessageRole::Assistant)
            .then(|| serialize_tool_calls_json(&record.tool_calls))
            .flatten(),
        tool_call_id: (record.role == RemoteMessageRole::Tool)
            .then(|| record.tool_call_id.clone())
            .flatten(),
        sort_order: 0,
        created_at: record.created_at_ms,
        reasoning_content: (record.role == RemoteMessageRole::Assistant)
            .then(|| record.reasoning.clone())
            .flatten(),
        rating: None,
        schema_version: 2,
        is_compact_summary: SqlBool::FALSE,
        sender_id: None,
        parent_id: None,
        compact_anchor_id: None,
        source: None,
        turn_id: None,
        tool_outcome,
        cache_read_tokens: None,
        cache_write_tokens: None,
        cache_write_1h_tokens: None,
        provider_name: None,
        provider_state: None,
        auto_review: None,
        server_tool_calls: None,
        tool_diffs: None,
        response_model_id: None,
        ttft_ms: None,
        generation_ms: None,
    }
}

async fn update_existing_row(
    tx: &crate::db::sea::cap::WriteTx,
    meridian_message_id: &str,
    record: &RemoteMessageRecord,
) -> Result<bool, sea_orm::DbErr> {
    let Some(existing) = message_ops::get(tx, meridian_message_id).await? else {
        return Ok(false);
    };
    let next_tool_calls = serialize_tool_calls_json(&record.tool_calls);
    if existing.content == record.content
        && existing.reasoning_content == record.reasoning
        && existing.tool_calls == next_tool_calls
    {
        return Ok(false);
    }
    if record.role == RemoteMessageRole::Assistant {
        message_ops::update_assistant(
            tx,
            meridian_message_id,
            &record.content,
            record.reasoning.as_deref(),
            next_tool_calls.as_deref(),
            existing.provider_state.as_deref(),
            &crate::db::models::message::MessageUsage::default(),
            existing.response_model_id.as_deref(),
            crate::db::models::message::StreamTiming::default(),
        )
        .await?;
        return Ok(true);
    }
    Ok(false)
}

fn detect_pending_tail(records: &[RemoteMessageRecord], last_assistant_local_id: Option<String>) -> PendingTailState {
    let answered_ids: HashSet<&str> = records
        .iter()
        .filter(|r| r.role == RemoteMessageRole::Tool)
        .filter_map(|r| r.tool_call_id.as_deref())
        .collect();

    let Some(last_assistant) = records.iter().rev().find(|r| r.role == RemoteMessageRole::Assistant) else {
        return PendingTailState::default();
    };

    let mut state = PendingTailState {
        assistant_message_id: last_assistant_local_id,
        ..Default::default()
    };

    for tc in &last_assistant.tool_calls {
        if answered_ids.contains(tc.id.as_str()) {
            continue;
        }
        if tc.client_tool_ref.is_some() && tc.confirmation_state == RemoteToolConfirmationState::AwaitingInput {
            state.client_tools.push(tc.clone());
        } else if tc.client_tool_ref.is_none() && tc.confirmation_state == RemoteToolConfirmationState::Pending {
            state.server_confirmations.push(tc.clone());
        } else if tc.client_tool_ref.is_none() && tc.confirmation_state == RemoteToolConfirmationState::AwaitingInput {
            state.user_inputs.push(tc.clone());
        }
    }
    state
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use async_trait::async_trait;
    use tokio::sync::mpsc;

    use super::*;
    use crate::db::sea::ops::remote_agent_session::RemoteAgentSessionUpsert;
    use crate::remote_agent::adapter::*;

    struct FakeAdapter {
        title: Mutex<String>,
        messages: Mutex<Vec<RemoteMessageRecord>>,
        fetch_calls: Mutex<Vec<(i64, i64)>>,
    }

    #[async_trait]
    impl RemoteAgentAdapter for FakeAdapter {
        fn descriptor(&self) -> RemoteAgentDescriptor {
            RemoteAgentDescriptor {
                id: "fake".into(),
                display_name: "Fake".into(),
                auth_kind: RemoteAuthKind::DeviceCode,
                base_url: None,
            }
        }
        async fn start_auth(&self, _: &Services) -> Result<RemoteAuthChallenge, String> {
            unimplemented!()
        }
        async fn cancel_auth(&self) -> Result<(), String> {
            Ok(())
        }
        async fn auth_status(&self, _: &Services) -> Result<RemoteAuthStatus, String> {
            unimplemented!()
        }
        async fn disconnect(&self, _: &Services) -> Result<(), String> {
            Ok(())
        }
        async fn list_agents(&self, _: &Services, _: RemoteAgentListQuery) -> Result<RemoteAgentPage, String> {
            unimplemented!()
        }
        async fn list_sessions(&self, _: &Services, _: RemoteSessionListQuery) -> Result<RemoteSessionPage, String> {
            unimplemented!()
        }
        async fn create_session(
            &self,
            _: &Services,
            _: RemoteSessionCreateParams,
        ) -> Result<RemoteSessionCreated, String> {
            unimplemented!()
        }
        async fn fetch_session_meta(&self, _: &Services, id: &str) -> Result<RemoteSessionMeta, String> {
            let msgs = self.messages.lock().unwrap();
            Ok(RemoteSessionMeta {
                remote_session_id: id.to_owned(),
                title: self.title.lock().unwrap().clone(),
                remote_agent_id: "a1".into(),
                remote_agent_name: "Agent".into(),
                message_count: msgs.len() as i64,
                adapter_state_json: None,
            })
        }
        async fn fetch_messages(
            &self,
            _: &Services,
            _: &str,
            offset: i64,
            limit: i64,
        ) -> Result<Vec<RemoteMessageRecord>, String> {
            self.fetch_calls.lock().unwrap().push((offset, limit));
            let msgs = self.messages.lock().unwrap();
            let start = offset.max(0) as usize;
            let end = (start + limit.max(0) as usize).min(msgs.len());
            if start >= msgs.len() {
                return Ok(Vec::new());
            }
            Ok(msgs[start..end].to_vec())
        }
        async fn connect(
            &self,
            _: &Services,
            _: &str,
            _: Vec<ExposedToolSpec>,
        ) -> Result<(Box<dyn RemoteAgentConnection>, mpsc::Receiver<RemoteAgentEvent>), String> {
            unimplemented!()
        }
    }

    fn msg(id: &str, seq: i64, role: RemoteMessageRole, content: &str) -> RemoteMessageRecord {
        RemoteMessageRecord {
            remote_message_id: id.into(),
            remote_sequence: seq,
            role,
            content: content.into(),
            reasoning: None,
            tool_calls: Vec::new(),
            tool_call_id: None,
            tool_is_error: None,
            created_at_ms: 1000 + seq,
        }
    }

    #[tokio::test]
    async fn incremental_reconcile_is_idempotent_and_appends_new_remote_messages() {
        let dir = tempfile::tempdir().unwrap();
        let services = crate::services::bare_services(dir.path()).await;

        services
            .db
            .write(async |tx| {
                let conv = crate::db::entity::conversation::Model {
                    id: "c1".into(),
                    title: Some("Initial".into()),
                    assistant_id: None,
                    is_pinned: SqlBool::FALSE,
                    is_archived: SqlBool::FALSE,
                    message_count: 0,
                    created_at: 1,
                    updated_at: 1,
                    project_id: None,
                    thinking_level: None,
                    fast_mode: SqlBool::FALSE,
                    mode: None,
                    head_message_id: None,
                    accept_edits: SqlBool::FALSE,
                    parent_conversation_id: None,
                    spawned_by_message_id: None,
                    spawned_by_call_id: None,
                    spawned_turn_id: None,
                    agent_kind: Some(crate::remote_agent::AGENT_KIND.into()),
                    agent_provider_id: None,
                    agent_model_id: None,
                    logical_model_id: None,
                    deployment_id: None,
                };
                conversation_ops::insert(tx, conv).await?;
                session_ops::upsert(
                    tx,
                    RemoteAgentSessionUpsert {
                        conversation_id: "c1".into(),
                        adapter_kind: "fake".into(),
                        remote_session_id: "rs-1".into(),
                        remote_agent_id: "a1".into(),
                        remote_agent_name: "Agent".into(),
                        cwd: dir.path().to_string_lossy().into_owned(),
                        adapter_state_json: None,
                    },
                    1,
                )
                .await
            })
            .await
            .unwrap();

        let adapter = FakeAdapter {
            title: Mutex::new("Remote Title".into()),
            messages: Mutex::new(vec![
                msg("r1", 1, RemoteMessageRole::User, "hello"),
                msg("r2", 2, RemoteMessageRole::Assistant, "hi there"),
            ]),
            fetch_calls: Mutex::new(Vec::new()),
        };

        // Pass 1: initial sync brings in 2 messages and updates title.
        let (rep1, _) = reconcile_conversation(&services, &adapter, "c1").await.unwrap();
        assert_eq!(rep1.added_messages, 2);
        assert_eq!(message_ops::list(&services.db, "c1").await.unwrap().len(), 2);
        assert_eq!(
            conversation_ops::get(&services.db, "c1")
                .await
                .unwrap()
                .unwrap()
                .title
                .as_deref(),
            Some("Remote Title")
        );

        // Pass 2: no changes -> fast path skips fetch_messages entirely.
        adapter.fetch_calls.lock().unwrap().clear();
        let (rep2, _) = reconcile_conversation(&services, &adapter, "c1").await.unwrap();
        assert_eq!(rep2.added_messages, 0);
        assert!(adapter.fetch_calls.lock().unwrap().is_empty());

        // Pass 3: another client appended 2 more messages -> incremental fetch only adds 2, zero duplicates.
        adapter
            .messages
            .lock()
            .unwrap()
            .push(msg("r3", 3, RemoteMessageRole::User, "from web"));
        adapter
            .messages
            .lock()
            .unwrap()
            .push(msg("r4", 4, RemoteMessageRole::Assistant, "web reply"));
        let (rep3, _) = reconcile_conversation(&services, &adapter, "c1").await.unwrap();
        assert_eq!(rep3.added_messages, 2);
        let all_msgs = message_ops::list(&services.db, "c1").await.unwrap();
        assert_eq!(all_msgs.len(), 4);
        assert!(all_msgs.iter().all(|m| m.source.is_none()));
    }

    #[tokio::test]
    async fn detects_unclosed_client_tool_at_tail() {
        let mut assistant = msg("r1", 1, RemoteMessageRole::Assistant, "");
        assistant.tool_calls.push(RemoteToolCall {
            id: "call_1".into(),
            name: "mcp_meridian_read_file".into(),
            arguments: r#"{"path":"README.md"}"#.into(),
            confirmation_state: RemoteToolConfirmationState::AwaitingInput,
            client_tool_ref: Some(RemoteClientToolRef {
                label: "meridian".into(),
                original_tool_name: "read_file".into(),
            }),
        });
        let tail = detect_pending_tail(&[assistant], Some("local-m1".into()));
        assert_eq!(tail.client_tools.len(), 1);
        assert_eq!(tail.client_tools[0].id, "call_1");
    }
}
