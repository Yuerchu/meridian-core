//! Shared IPC contracts for Auto-Dream background memory consolidation.

use serde::{Deserialize, Serialize};

use crate::agent::dream::DreamConfig;
use crate::db::entity::dream_run::{self, DreamRunStatus, DreamTrigger};
use crate::db::entity::memory::MemoryScope;
use crate::decimal::Decimal;
use crate::ipc::RequiredNullable;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DreamModelSelectionRequest {
    pub provider_id: String,
    pub model_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DreamModelSelectionInfoResponse {
    pub provider_id: String,
    pub model_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DreamConfigInfoResponse {
    pub enabled: bool,
    pub model: Option<DreamModelSelectionInfoResponse>,
    pub cooldown_hours: u32,
    pub min_turns: u32,
    pub daily_budget_usd: Decimal,
}

impl From<DreamConfig> for DreamConfigInfoResponse {
    fn from(cfg: DreamConfig) -> Self {
        Self {
            enabled: cfg.enabled,
            model: cfg.model.map(|m| DreamModelSelectionInfoResponse {
                provider_id: m.provider_id,
                model_id: m.model_id,
            }),
            cooldown_hours: cfg.cooldown_hours,
            min_turns: cfg.min_turns,
            daily_budget_usd: cfg.daily_budget_usd,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DreamConfigUpdateRequest {
    pub enabled: bool,
    pub model: RequiredNullable<DreamModelSelectionRequest>,
    pub cooldown_hours: u32,
    pub min_turns: u32,
    pub daily_budget_usd: Decimal,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DreamRunListRequest {
    pub scope: RequiredNullable<MemoryScope>,
    pub scope_id: RequiredNullable<String>,
    pub limit: RequiredNullable<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DreamRunStartRequest {
    pub scope: MemoryScope,
    pub scope_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DreamRunRestoreRequest {
    pub run_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DreamRunInfoResponse {
    pub id: String,
    pub scope_type: MemoryScope,
    pub scope_id: String,
    pub status: DreamRunStatus,
    pub trigger: DreamTrigger,
    pub model_id: Option<String>,
    pub started_at: i64,
    pub finished_at: Option<i64>,
    pub turns_reviewed: i32,
    pub memories_created: i32,
    pub memories_updated: i32,
    pub memories_pruned: i32,
    pub proposals_created: i32,
    pub pruned_memory_ids: Vec<String>,
    pub summary: Option<String>,
    pub error: Option<String>,
}

impl From<dream_run::Model> for DreamRunInfoResponse {
    fn from(row: dream_run::Model) -> Self {
        Self {
            id: row.id,
            scope_type: row.scope_type,
            scope_id: row.scope_id,
            status: row.status,
            trigger: row.trigger,
            model_id: row.model_id,
            started_at: row.started_at,
            finished_at: row.finished_at,
            turns_reviewed: row.turns_reviewed,
            memories_created: row.memories_created,
            memories_updated: row.memories_updated,
            memories_pruned: row.memories_pruned,
            proposals_created: row.proposals_created,
            pruned_memory_ids: row.pruned_memory_ids_json.map(|j| j.0).unwrap_or_default(),
            summary: row.summary,
            error: row.error,
        }
    }
}

pub type DreamRunListResponse = Vec<DreamRunInfoResponse>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DreamRunRestoreInfoResponse {
    pub run_id: String,
    pub restored_count: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn dream_config_update_enforces_decimal_string_budget_and_strict_fields() {
        let valid = json!({
            "enabled": true,
            "model": null,
            "cooldown_hours": 12,
            "min_turns": 5,
            "daily_budget_usd": "2.5"
        });
        assert!(serde_json::from_value::<DreamConfigUpdateRequest>(valid.clone()).is_ok());

        let mut numeric_budget = valid.clone();
        numeric_budget["daily_budget_usd"] = json!(2.5);
        assert!(serde_json::from_value::<DreamConfigUpdateRequest>(numeric_budget).is_err());

        let mut extra = valid;
        extra["extra"] = json!(1);
        assert!(serde_json::from_value::<DreamConfigUpdateRequest>(extra).is_err());
    }
}
