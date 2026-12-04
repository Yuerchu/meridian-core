//! Project-scoped lease mutex locks for concurrent Kanban board cards.
//!
//! Multiple cards working in parallel on the same repository (e.g., pushing to
//! shared remotes or modifying shared environment state) serialize cleanly via
//! named locks keyed by `(project_id, name)`.
//!
//! Locks live in process memory backed by `tokio::sync::Notify` + lazy TTL
//! expiry: if Meridian restarts, no turn from the previous process is alive so
//! stale locks cannot survive a crash. Stopping or deleting a conversation
//! immediately releases any locks it held.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::util::now_ms;

/// Default lease duration (15 minutes) when callers omit a TTL.
pub const DEFAULT_LOCK_TTL_SECS: u64 = 900;
/// Hard ceiling (2 hours) so no buggy caller can pin a lock forever.
pub const MAX_LOCK_TTL_SECS: u64 = 7200;

/// Public snapshot of an active project lock, emitted over IPC and returned by
/// `board_lock(status)` / `list_board_locks`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BoardLockInfo {
    pub project_id: String,
    pub name: String,
    pub holder_conversation_id: String,
    pub holder_task_id: Option<String>,
    pub holder_title: Option<String>,
    pub purpose: Option<String>,
    pub acquired_at: i64,
    pub expires_at: i64,
}

#[derive(Debug, Clone)]
pub struct LockHolder {
    pub conversation_id: String,
    pub task_id: Option<String>,
    pub title: Option<String>,
    pub purpose: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcquireOutcome {
    Acquired(BoardLockInfo),
    Busy(BoardLockInfo),
    Cancelled,
}

struct LockSlot {
    holder: Option<BoardLockInfo>,
    notify: Arc<Notify>,
}

impl LockSlot {
    fn new() -> Self {
        Self {
            holder: None,
            notify: Arc::new(Notify::new()),
        }
    }

    fn clear_if_expired(&mut self, now: i64) -> bool {
        if self.holder.as_ref().is_some_and(|h| h.expires_at <= now) {
            self.holder = None;
            true
        } else {
            false
        }
    }
}

#[derive(Default)]
pub struct BoardLocks {
    slots: Mutex<HashMap<(String, String), LockSlot>>,
}

impl BoardLocks {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn guard(&self) -> std::sync::MutexGuard<'_, HashMap<(String, String), LockSlot>> {
        self.slots.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Validate a lock name (`[a-zA-Z0-9._-]+`, up to 64 chars).
    pub fn validate_name(name: &str) -> Result<&str, String> {
        let trimmed = name.trim();
        if trimmed.is_empty() || trimmed.len() > 64 {
            return Err("lock name must be 1..=64 characters".into());
        }
        if !trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        {
            return Err(format!(
                "lock name `{trimmed}` may only contain ASCII letters, digits, '-', '_' and '.'"
            ));
        }
        Ok(trimmed)
    }

    /// Acquire `(project_id, name)` for `holder`. Re-entrant for the same
    /// `holder.conversation_id` (refreshes the lease). When `wait` is true,
    /// sleeps on `tokio::sync::Notify` until released, expired, or `cancel`
    /// fires.
    pub async fn acquire(
        &self,
        project_id: &str,
        name: &str,
        holder: LockHolder,
        ttl_secs: u64,
        wait: bool,
        cancel: &CancellationToken,
    ) -> Result<AcquireOutcome, String> {
        let name = Self::validate_name(name)?;
        let ttl_secs = ttl_secs.clamp(5, MAX_LOCK_TTL_SECS);
        let ttl_ms = i64::try_from(ttl_secs.saturating_mul(1000)).unwrap_or(i64::MAX);
        let key = (project_id.to_owned(), name.to_owned());

        loop {
            if cancel.is_cancelled() {
                return Ok(AcquireOutcome::Cancelled);
            }
            let (notify, wait_until_ms, busy_info) = {
                let mut map = self.guard();
                let now = now_ms();
                let slot = map.entry(key.clone()).or_insert_with(LockSlot::new);
                slot.clear_if_expired(now);

                let can_take = match &slot.holder {
                    None => true,
                    Some(existing) => existing.holder_conversation_id == holder.conversation_id,
                };
                if can_take {
                    let info = BoardLockInfo {
                        project_id: project_id.to_owned(),
                        name: name.to_owned(),
                        holder_conversation_id: holder.conversation_id.clone(),
                        holder_task_id: holder.task_id.clone(),
                        holder_title: holder.title.clone(),
                        purpose: holder.purpose.clone(),
                        acquired_at: now,
                        expires_at: now.saturating_add(ttl_ms),
                    };
                    slot.holder = Some(info.clone());
                    return Ok(AcquireOutcome::Acquired(info));
                }

                let existing = slot.holder.clone().expect("checked Some above");
                if !wait {
                    return Ok(AcquireOutcome::Busy(existing));
                }
                let remaining_ms = (existing.expires_at - now).max(10) as u64;
                (slot.notify.clone(), remaining_ms, existing)
            };

            let _ = &busy_info;
            let notified = notify.notified();
            tokio::select! {
                _ = cancel.cancelled() => return Ok(AcquireOutcome::Cancelled),
                _ = notified => {}
                _ = tokio::time::sleep(Duration::from_millis(wait_until_ms.min(5_000))) => {}
            }
        }
    }

    /// Release `(project_id, name)` if currently held by `conversation_id`.
    pub fn release(&self, project_id: &str, name: &str, conversation_id: &str) -> Result<bool, String> {
        let name = Self::validate_name(name)?;
        let key = (project_id.to_owned(), name.to_owned());
        let mut map = self.guard();
        let now = now_ms();
        let Some(slot) = map.get_mut(&key) else {
            return Ok(false);
        };
        if slot.clear_if_expired(now) {
            slot.notify.notify_waiters();
            return Ok(false);
        }
        let Some(existing) = &slot.holder else {
            return Ok(false);
        };
        if existing.holder_conversation_id != conversation_id {
            return Err(format!(
                "lock `{name}` is held by another conversation (`{}`)",
                existing.holder_conversation_id
            ));
        }
        slot.holder = None;
        slot.notify.notify_waiters();
        Ok(true)
    }

    /// Force-clear `(project_id, name)` regardless of holder (human override).
    pub fn force_clear(&self, project_id: &str, name: &str) -> Result<bool, String> {
        let name = Self::validate_name(name)?;
        let key = (project_id.to_owned(), name.to_owned());
        let mut map = self.guard();
        let Some(slot) = map.get_mut(&key) else {
            return Ok(false);
        };
        let had = slot.holder.take().is_some();
        if had {
            slot.notify.notify_waiters();
        }
        Ok(had)
    }

    /// Release every lock held by `conversation_id` (called when a card stops
    /// or its conversation is deleted).
    pub fn release_all_for_conversation(&self, conversation_id: &str) -> usize {
        let mut map = self.guard();
        let mut released = 0usize;
        for slot in map.values_mut() {
            if slot
                .holder
                .as_ref()
                .is_some_and(|h| h.holder_conversation_id == conversation_id)
            {
                slot.holder = None;
                slot.notify.notify_waiters();
                released += 1;
            }
        }
        released
    }

    /// Inspect one lock's active holder (pruning expired leases lazily).
    pub fn status(&self, project_id: &str, name: &str) -> Result<Option<BoardLockInfo>, String> {
        let name = Self::validate_name(name)?;
        let key = (project_id.to_owned(), name.to_owned());
        let mut map = self.guard();
        let now = now_ms();
        let Some(slot) = map.get_mut(&key) else {
            return Ok(None);
        };
        if slot.clear_if_expired(now) {
            slot.notify.notify_waiters();
        }
        Ok(slot.holder.clone())
    }

    /// List all active (non-expired) locks, optionally filtered by `project_id`.
    pub fn list(&self, project_id: Option<&str>) -> Vec<BoardLockInfo> {
        let mut map = self.guard();
        let now = now_ms();
        let mut out = Vec::new();
        for slot in map.values_mut() {
            if slot.clear_if_expired(now) {
                slot.notify.notify_waiters();
            }
            if let Some(info) = &slot.holder
                && project_id.is_none_or(|pid| info.project_id == pid)
            {
                out.push(info.clone());
            }
        }
        out.sort_by(|a, b| (&a.project_id, &a.name).cmp(&(&b.project_id, &b.name)));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn holder(conv: &str) -> LockHolder {
        LockHolder {
            conversation_id: conv.into(),
            task_id: Some(format!("task-{conv}")),
            title: Some(format!("Card {conv}")),
            purpose: Some("git push".into()),
        }
    }

    #[tokio::test]
    async fn acquire_blocks_second_holder_until_first_releases() {
        let locks = BoardLocks::new();
        let cancel = CancellationToken::new();

        let first = locks
            .acquire("p-1", "git-push", holder("c-1"), 60, false, &cancel)
            .await
            .unwrap();
        assert!(matches!(first, AcquireOutcome::Acquired(_)));

        let busy = locks
            .acquire("p-1", "git-push", holder("c-2"), 60, false, &cancel)
            .await
            .unwrap();
        assert!(matches!(busy, AcquireOutcome::Busy(info) if info.holder_conversation_id == "c-1"));

        let waiter_locks = locks.clone();
        let waiter_cancel = cancel.clone();
        let waiter = tokio::spawn(async move {
            waiter_locks
                .acquire("p-1", "git-push", holder("c-2"), 60, true, &waiter_cancel)
                .await
                .unwrap()
        });

        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(locks.release("p-1", "git-push", "c-1").unwrap());

        let got = waiter.await.unwrap();
        assert!(matches!(got, AcquireOutcome::Acquired(info) if info.holder_conversation_id == "c-2"));
    }

    #[tokio::test]
    async fn non_holder_cannot_release_and_release_all_clears_conversation_locks() {
        let locks = BoardLocks::new();
        let cancel = CancellationToken::new();

        locks
            .acquire("p-1", "git-push", holder("c-1"), 60, false, &cancel)
            .await
            .unwrap();
        assert!(locks.release("p-1", "git-push", "c-2").is_err());
        assert_eq!(locks.release_all_for_conversation("c-1"), 1);
        assert!(locks.status("p-1", "git-push").unwrap().is_none());
    }
}
