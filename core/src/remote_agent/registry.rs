//! Platform-neutral registry managing registered [`RemoteAgentAdapter`]
//! plugins and live [`RemoteAgentSession`] instances.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};

use crate::db::entity::conversation;
use crate::db::sea::ops::{conversation as conversation_ops, remote_agent_session as session_ops};
use crate::db::types::SqlBool;
use crate::services::Services;
use crate::util::now_ms;

use super::AGENT_KIND;
use super::adapter::{RemoteAgentAdapter, RemoteAgentDescriptor, RemoteSessionCreateParams};
use super::reconcile::{ReconcileReport, reconcile_conversation};
use super::session::RemoteAgentSession;
use super::workspace_tools::build_exposed_workspace_tools;

/// Parameters for opening (creating or mounting) a remote agent session in Meridian.
#[derive(Debug, Clone)]
pub struct OpenRemoteSessionInput {
    pub adapter_kind: String,
    /// When `Some`, mounts an existing remote conversation; when `None`, creates
    /// a new remote conversation using `remote_agent_id`.
    pub remote_session_id: Option<String>,
    pub remote_agent_id: Option<String>,
    pub title: Option<String>,
    pub cwd: String,
}

/// Outcome of opening or mounting a remote agent session.
#[derive(Debug, Clone)]
pub struct OpenedRemoteSession {
    pub conversation_id: String,
    pub adapter_kind: String,
    pub remote_session_id: String,
    pub remote_agent_id: String,
    pub remote_agent_name: String,
    pub cwd: String,
    pub reconcile: ReconcileReport,
}

#[derive(Default)]
pub struct RemoteAgentRegistry {
    adapters: RwLock<HashMap<String, Arc<dyn RemoteAgentAdapter>>>,
    sessions: Mutex<HashMap<String, Arc<RemoteAgentSession>>>,
}

impl RemoteAgentRegistry {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Register a concrete adapter (e.g. `FoxlineAdapter`) at application startup.
    pub fn register(&self, adapter: Arc<dyn RemoteAgentAdapter>) {
        let id = adapter.descriptor().id;
        self.adapters
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, adapter);
    }

    /// List descriptors of every registered remote agent adapter, sorted by `id`.
    pub fn list_descriptors(&self) -> Vec<RemoteAgentDescriptor> {
        let mut list: Vec<RemoteAgentDescriptor> = self
            .adapters
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .map(|a| a.descriptor())
            .collect();
        list.sort_by(|a, b| a.id.cmp(&b.id));
        list
    }

    pub fn adapter(&self, adapter_kind: &str) -> Result<Arc<dyn RemoteAgentAdapter>, String> {
        self.adapters
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(adapter_kind)
            .cloned()
            .ok_or_else(|| format!("unknown remote agent adapter `{adapter_kind}`"))
    }

    pub fn get_live(&self, conversation_id: &str) -> Option<Arc<RemoteAgentSession>> {
        let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        match guard.get(conversation_id) {
            Some(sess) if sess.is_alive() => Some(sess.clone()),
            Some(_) => {
                guard.remove(conversation_id);
                None
            }
            None => None,
        }
    }

    pub fn live_conversations(&self) -> Vec<String> {
        let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|_, s| s.is_alive());
        let mut ids: Vec<String> = guard.keys().cloned().collect();
        ids.sort();
        ids
    }

    /// Create or mount a remote session, persist `conversations` +
    /// `remote_agent_sessions`, and perform an initial incremental reconcile.
    pub async fn open_session(
        &self,
        services: &Services,
        input: OpenRemoteSessionInput,
    ) -> Result<OpenedRemoteSession, String> {
        let cwd = input.cwd.trim();
        if cwd.is_empty() {
            return Err("workspace directory (`cwd`) must not be empty".into());
        }
        let adapter = self.adapter(&input.adapter_kind)?;
        let now = now_ms();

        // Check if this remote session is already mounted locally.
        if let Some(remote_id) = input.remote_session_id.as_deref()
            // pool-read-before-write: fast-path check before remote HTTP fetch/create; unique index guards races
            && let Some(existing) = session_ops::find_by_remote(&services.db, &input.adapter_kind, remote_id)
                .await
                .map_err(|e| e.to_string())?
        {
            if existing.cwd != cwd {
                services
                    .db
                    .write(async |tx| session_ops::update_cwd(tx, &existing.conversation_id, cwd, now).await)
                    .await
                    .map_err(|e| e.to_string())?;
            }
            let (reconcile, _) = reconcile_conversation(services, adapter.as_ref(), &existing.conversation_id).await?;
            return Ok(OpenedRemoteSession {
                conversation_id: existing.conversation_id,
                adapter_kind: existing.adapter_kind,
                remote_session_id: existing.remote_session_id,
                remote_agent_id: existing.remote_agent_id,
                remote_agent_name: existing.remote_agent_name,
                cwd: cwd.to_owned(),
                reconcile,
            });
        }

        let (remote_session_id, title, remote_agent_id, remote_agent_name, adapter_state_json) =
            if let Some(remote_id) = input.remote_session_id {
                let meta = adapter.fetch_session_meta(services, &remote_id).await?;
                (
                    meta.remote_session_id,
                    meta.title,
                    meta.remote_agent_id,
                    meta.remote_agent_name,
                    meta.adapter_state_json,
                )
            } else {
                let remote_agent_id = input
                    .remote_agent_id
                    .ok_or("remote_agent_id is required when creating a new remote session")?;
                let created = adapter
                    .create_session(
                        services,
                        RemoteSessionCreateParams {
                            remote_agent_id,
                            title: input.title,
                        },
                    )
                    .await?;
                (
                    created.remote_session_id,
                    created.title,
                    created.remote_agent_id,
                    created.remote_agent_name,
                    created.adapter_state_json,
                )
            };

        let conv_id = uuid::Uuid::new_v4().to_string();
        let display_title = if title.trim().is_empty() {
            remote_agent_name.clone()
        } else {
            title
        };

        let conv_row = conversation::Model {
            id: conv_id.clone(),
            title: Some(display_title),
            assistant_id: None,
            is_pinned: SqlBool::FALSE,
            is_archived: SqlBool::FALSE,
            message_count: 0,
            created_at: now,
            updated_at: now,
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
            agent_kind: Some(AGENT_KIND.to_owned()),
            agent_provider_id: None,
            agent_model_id: None,
            logical_model_id: None,
            deployment_id: None,
        };

        let upsert_input = session_ops::RemoteAgentSessionUpsert {
            conversation_id: conv_id.clone(),
            adapter_kind: input.adapter_kind.clone(),
            remote_session_id: remote_session_id.clone(),
            remote_agent_id: remote_agent_id.clone(),
            remote_agent_name: remote_agent_name.clone(),
            cwd: cwd.to_owned(),
            adapter_state_json,
        };

        services
            .db
            .write(async |tx| {
                conversation_ops::insert(tx, conv_row).await?;
                session_ops::upsert(tx, upsert_input, now).await
            })
            .await
            .map_err(|e| e.to_string())?;

        let (reconcile, _) = reconcile_conversation(services, adapter.as_ref(), &conv_id).await?;
        let _ = services.events.emit_conversation_updated(&conv_id);

        Ok(OpenedRemoteSession {
            conversation_id: conv_id,
            adapter_kind: input.adapter_kind,
            remote_session_id,
            remote_agent_id,
            remote_agent_name,
            cwd: cwd.to_owned(),
            reconcile,
        })
    }

    /// Run incremental REST reconciliation for a mounted remote conversation.
    pub async fn fetch_history(&self, services: &Services, conversation_id: &str) -> Result<ReconcileReport, String> {
        let row = session_ops::get(&services.db, conversation_id)
            .await
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("conversation `{conversation_id}` is not a remote agent session"))?;
        let adapter = self.adapter(&row.adapter_kind)?;
        let (report, _) = reconcile_conversation(services, adapter.as_ref(), conversation_id).await?;
        Ok(report)
    }

    /// Ensure a live WS session exists (reconciling first on cold open) and send a prompt.
    pub async fn send_prompt(
        &self,
        services: &Services,
        conversation_id: &str,
        content: &str,
        turn_id: Option<String>,
    ) -> Result<(), String> {
        let session = self.ensure_connected(services, conversation_id).await?;
        let done_rx = session.send_prompt(content, turn_id).await?;
        match done_rx.await {
            Ok(result) => result,
            Err(_) => Err("Remote agent session closed before turn finished.".into()),
        }
    }

    /// Stop an active turn on `conversation_id`, if any.
    pub async fn stop_turn(&self, conversation_id: &str) {
        if let Some(session) = self.get_live(conversation_id) {
            session.stop_turn().await;
        }
    }

    /// Close and forget a live session (releasing remote exclusive locks).
    pub async fn close_session(&self, conversation_id: &str) {
        let removed = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(conversation_id);
        if let Some(session) = removed {
            session.close().await;
        }
    }

    /// Close all live sessions belonging to `adapter_kind` (used on disconnect/logout).
    pub async fn close_all_for_adapter(&self, adapter_kind: &str) {
        let targets: Vec<Arc<RemoteAgentSession>> = {
            let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            let ids: Vec<String> = guard
                .iter()
                .filter(|(_, s)| s.adapter_kind() == adapter_kind)
                .map(|(id, _)| id.clone())
                .collect();
            ids.into_iter().filter_map(|id| guard.remove(&id)).collect()
        };
        for session in targets {
            session.close().await;
        }
    }

    /// Close every live remote agent session (used on application shutdown).
    pub async fn close_all(&self) {
        let targets: Vec<Arc<RemoteAgentSession>> = {
            let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            guard.drain().map(|(_, s)| s).collect()
        };
        for session in targets {
            session.close().await;
        }
    }

    async fn ensure_connected(
        &self,
        services: &Services,
        conversation_id: &str,
    ) -> Result<Arc<RemoteAgentSession>, String> {
        if let Some(existing) = self.get_live(conversation_id) {
            return Ok(existing);
        }

        let row = session_ops::get(&services.db, conversation_id)
            .await
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("conversation `{conversation_id}` is not a remote agent session"))?;
        let adapter = self.adapter(&row.adapter_kind)?;

        // Reconcile against authoritative REST history before opening the live stream.
        let _ = reconcile_conversation(services, adapter.as_ref(), conversation_id).await?;

        let exposed_tools = build_exposed_workspace_tools(services);
        let (conn, rx) = adapter
            .connect(services, &row.remote_session_id, exposed_tools.clone())
            .await?;

        let session = RemoteAgentSession::spawn(
            services.clone(),
            adapter.as_ref(),
            conversation_id.to_owned(),
            row.remote_session_id,
            row.remote_agent_name,
            row.cwd,
            exposed_tools,
            conn,
            rx,
        );

        let replaced = {
            let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            guard.insert(conversation_id.to_owned(), session.clone())
        };
        if let Some(old) = replaced {
            old.close().await;
        }

        Ok(session)
    }
}
