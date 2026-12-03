//! `acp_agents`: configured ACP coding-agent profiles (built-in presets like
//! Claude Code and Antigravity, plus arbitrary user-defined ACP agents).

use std::collections::BTreeMap;

use sea_orm::entity::prelude::*;

use crate::db::types::{EpochMs, Json, SqlBool, checked_text_enum};

checked_text_enum!(
    /// Optional built-in adapter identity for agents that carry documented
    /// non-standard extensions (e.g. Claude Code's `_meta.claudeCode`).
    /// `None` means a pure standard ACP v1 agent.
    AcpBuiltinKind {
        ClaudeCode = "claude_code",
        Antigravity = "antigravity",
    }
);

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "acp_agents")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: String,
    pub name: String,
    pub builtin_kind: Option<AcpBuiltinKind>,
    pub command: String,
    pub args_json: Json<Vec<String>>,
    pub env_json: Json<BTreeMap<String, String>>,
    pub registry_id: Option<String>,
    pub enabled: SqlBool,
    pub is_default: SqlBool,
    pub sort_order: i32,
    pub created_at: EpochMs,
    pub updated_at: EpochMs,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use sea_orm::{ActiveEnum, Iterable};

    use super::*;
    use crate::db::entity::allowed_by_check;

    #[test]
    fn builtin_kind_matches_check_constraint() {
        let stored: BTreeSet<String> = AcpBuiltinKind::iter()
            .map(|variant| {
                let db = variant.to_value();
                assert_eq!(AcpBuiltinKind::as_str(variant), db);
                assert_eq!(AcpBuiltinKind::try_from_value(&db).unwrap(), variant);
                db
            })
            .collect();
        assert_eq!(stored, allowed_by_check("acp_agents", "builtin_kind"));
    }
}
