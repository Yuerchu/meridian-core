//! Shared IPC contracts for MCP server management, tool discovery, and policies.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::agent::hooks::{ToolApprovalPolicy, ToolLoading, ToolScope};
use crate::db::entity::mcp_server::{self, McpTransport};
use crate::db::types::Json;
use crate::ipc::{RequiredNullable, deserialize_required_nullable, double_option};
use crate::mcp;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct McpToolPolicyOverrideResponse {
    pub scope: Option<ToolScope>,
    pub loading: Option<ToolLoading>,
    pub approval: Option<ToolApprovalPolicy>,
}

impl From<mcp::policy::McpToolPolicyOverride> for McpToolPolicyOverrideResponse {
    fn from(value: mcp::policy::McpToolPolicyOverride) -> Self {
        Self {
            scope: value.scope,
            loading: value.loading,
            approval: value.approval,
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize)]
pub struct McpServerInfoResponse {
    pub id: String,
    pub name: String,
    pub transport_type: McpTransport,
    pub command: Option<String>,
    pub args: Option<Vec<String>>,
    pub env: Option<BTreeMap<String, String>>,
    pub url: Option<String>,
    pub is_enabled: bool,
    pub default_policy: Option<McpToolPolicyOverrideResponse>,
    pub tool_policies: Option<BTreeMap<String, McpToolPolicyOverrideResponse>>,
    pub approved_always_tools: Option<Vec<String>>,
    pub sort_order: i32,
    pub created_at: i64,
    pub updated_at: i64,
    pub headers: Option<BTreeMap<String, String>>,
}

impl fmt::Debug for McpServerInfoResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("McpServerInfoResponse")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("transport_type", &self.transport_type)
            .field("command", &self.command)
            .field("args", &self.args.as_ref().map(|_| "[REDACTED]"))
            .field("env", &self.env.as_ref().map(|_| "[REDACTED]"))
            .field("url", &self.url.as_ref().map(|_| "[REDACTED]"))
            .field("is_enabled", &self.is_enabled)
            .field("default_policy", &self.default_policy)
            .field("tool_policies", &self.tool_policies)
            .field("approved_always_tools", &self.approved_always_tools)
            .field("sort_order", &self.sort_order)
            .field("created_at", &self.created_at)
            .field("updated_at", &self.updated_at)
            .field("headers", &self.headers.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

impl From<mcp_server::Model> for McpServerInfoResponse {
    fn from(row: mcp_server::Model) -> Self {
        Self {
            id: row.id,
            name: row.name,
            transport_type: row.transport_type,
            command: row.command,
            args: row.args.map(Json::into_inner),
            env: row.env.map(Json::into_inner),
            url: row.url,
            is_enabled: row.is_enabled.get(),
            default_policy: row.default_policy_json.map(|j| j.into_inner().into()),
            tool_policies: row
                .tool_policies_json
                .map(|j| j.into_inner().into_iter().map(|(k, v)| (k, v.into())).collect()),
            approved_always_tools: row.approved_always_tools_json.map(Json::into_inner),
            sort_order: row.sort_order,
            created_at: row.created_at,
            updated_at: row.updated_at,
            headers: row.headers.map(Json::into_inner),
        }
    }
}

pub type McpServerListResponse = Vec<McpServerInfoResponse>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct McpResolvedToolPolicyInfoResponse {
    pub scope: ToolScope,
    pub loading: ToolLoading,
    pub approval: ToolApprovalPolicy,
    pub needs_always_reapproval: bool,
}

impl From<mcp::policy::ResolvedMcpToolPolicy> for McpResolvedToolPolicyInfoResponse {
    fn from(value: mcp::policy::ResolvedMcpToolPolicy) -> Self {
        Self {
            scope: value.scope,
            loading: value.loading,
            approval: value.approval,
            needs_always_reapproval: value.needs_always_reapproval,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct McpDefaultPolicyInfoResponse {
    pub scope: ToolScope,
    pub loading: ToolLoading,
    pub approval: ToolApprovalPolicy,
}

impl From<mcp::policy::McpToolPolicy> for McpDefaultPolicyInfoResponse {
    fn from(value: mcp::policy::McpToolPolicy) -> Self {
        Self {
            scope: value.scope,
            loading: value.loading,
            approval: value.approval,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct McpServerToolInfoResponse {
    pub server_id: String,
    pub server_name: String,
    pub qualified_name: String,
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
    pub enabled: bool,
    pub definition_tokens: usize,
    pub resolved_policy: McpResolvedToolPolicyInfoResponse,
}

impl McpServerToolInfoResponse {
    pub fn from_tool_def(
        value: mcp::McpToolDef,
        enabled: bool,
        resolved_policy: mcp::policy::ResolvedMcpToolPolicy,
    ) -> Self {
        let definition_tokens = mcp::definition_tokens(&value.qualified_name, &value.description, &value.input_schema);
        Self {
            server_id: value.server_id,
            server_name: value.server_name,
            qualified_name: value.qualified_name,
            name: value.name,
            description: value.description,
            input_schema: value.input_schema,
            enabled,
            definition_tokens,
            resolved_policy: resolved_policy.into(),
        }
    }
}

pub type McpServerToolListResponse = Vec<McpServerToolInfoResponse>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum McpConnectionStateResponse {
    Disconnected,
    Connecting,
    Connected,
}

impl From<mcp::ConnectionState> for McpConnectionStateResponse {
    fn from(value: mcp::ConnectionState) -> Self {
        match value {
            mcp::ConnectionState::Disconnected => Self::Disconnected,
            mcp::ConnectionState::Connecting => Self::Connecting,
            mcp::ConnectionState::Connected => Self::Connected,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct McpConnectionStatusInfoResponse {
    pub server_id: String,
    pub state: McpConnectionStateResponse,
    pub tool_count: usize,
}

impl From<mcp::McpConnectionStatus> for McpConnectionStatusInfoResponse {
    fn from(value: mcp::McpConnectionStatus) -> Self {
        Self {
            server_id: value.server_id,
            state: value.state.into(),
            tool_count: value.tool_count,
        }
    }
}

pub type McpConnectionStatusListResponse = Vec<McpConnectionStatusInfoResponse>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum McpToolSource {
    Builtin,
    Mcp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum McpToolScope {
    Any,
    Group,
    Private,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct McpToolInfoResponse {
    pub name: String,
    pub description: String,
    pub source: McpToolSource,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub server_name: Option<String>,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub admin_only: Option<bool>,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub needs_approval: Option<bool>,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub scope: Option<McpToolScope>,
}

pub type McpToolListResponse = Vec<McpToolInfoResponse>;

#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpServerCreateRequest {
    pub name: String,
    pub transport_type: McpTransport,
    pub command: RequiredNullable<String>,
    pub args: RequiredNullable<Vec<String>>,
    pub env: RequiredNullable<BTreeMap<String, String>>,
    pub url: RequiredNullable<String>,
    pub headers: RequiredNullable<BTreeMap<String, String>>,
}

impl fmt::Debug for McpServerCreateRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("McpServerCreateRequest")
            .field("name", &self.name)
            .field("transport_type", &self.transport_type)
            .field("command", &self.command)
            .field("args", &self.args.0.as_ref().map(|_| "[REDACTED]"))
            .field("env", &self.env.0.as_ref().map(|_| "[REDACTED]"))
            .field("url", &self.url.0.as_ref().map(|_| "[REDACTED]"))
            .field("headers", &self.headers.0.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpServerUpdateRequest {
    pub id: String,
    pub name: Option<String>,
    pub transport_type: Option<McpTransport>,
    #[serde(default, deserialize_with = "double_option")]
    pub command: Option<Option<String>>,
    #[serde(default, deserialize_with = "double_option")]
    pub args: Option<Option<Vec<String>>>,
    #[serde(default, deserialize_with = "double_option")]
    pub env: Option<Option<BTreeMap<String, String>>>,
    #[serde(default, deserialize_with = "double_option")]
    pub url: Option<Option<String>>,
    #[serde(default, deserialize_with = "double_option")]
    pub headers: Option<Option<BTreeMap<String, String>>>,
    pub is_enabled: Option<bool>,
}

impl fmt::Debug for McpServerUpdateRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("McpServerUpdateRequest")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("transport_type", &self.transport_type)
            .field("command", &self.command)
            .field("args", &self.args.as_ref().map(|v| v.as_ref().map(|_| "[REDACTED]")))
            .field("env", &self.env.as_ref().map(|v| v.as_ref().map(|_| "[REDACTED]")))
            .field("url", &self.url.as_ref().map(|v| v.as_ref().map(|_| "[REDACTED]")))
            .field(
                "headers",
                &self.headers.as_ref().map(|v| v.as_ref().map(|_| "[REDACTED]")),
            )
            .field("is_enabled", &self.is_enabled)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpServerDeleteRequest {
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpServerConnectRequest {
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpServerDisconnectRequest {
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpToolListRequest {
    pub server_id: RequiredNullable<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpDefaultPolicyUpdateRequest {
    pub scope: ToolScope,
    pub loading: ToolLoading,
    pub approval: ToolApprovalPolicy,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpServerPolicyUpdateRequest {
    pub server_id: String,
    pub scope: RequiredNullable<ToolScope>,
    pub loading: RequiredNullable<ToolLoading>,
    pub approval: RequiredNullable<ToolApprovalPolicy>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpToolPolicyUpdateRequest {
    pub server_id: String,
    pub tool_name: String,
    pub scope: RequiredNullable<ToolScope>,
    pub loading: RequiredNullable<ToolLoading>,
    pub approval: RequiredNullable<ToolApprovalPolicy>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpServerApproveAlwaysToolsRequest {
    pub server_id: String,
    pub tool_names: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpToolEnabledUpdateRequest {
    pub server_id: String,
    pub tool_name: String,
    pub enabled: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn mcp_tool_info_response_requires_nullable_keys_and_rejects_unknown_fields() {
        let valid = json!({
            "name": "bash",
            "description": "Run commands",
            "source": "builtin",
            "server_name": null,
            "admin_only": false,
            "needs_approval": true,
            "scope": "any"
        });
        let parsed: McpToolInfoResponse = serde_json::from_value(valid.clone()).unwrap();
        assert_eq!(parsed.source, McpToolSource::Builtin);
        assert_eq!(parsed.server_name, None);

        for key in ["server_name", "admin_only", "needs_approval", "scope"] {
            let mut omitted = valid.clone();
            omitted.as_object_mut().unwrap().remove(key);
            assert!(
                serde_json::from_value::<McpToolInfoResponse>(omitted).is_err(),
                "omitting {key} must fail"
            );
        }

        let mut extra = valid;
        extra["extra"] = json!(1);
        assert!(serde_json::from_value::<McpToolInfoResponse>(extra).is_err());
    }

    #[test]
    fn mcp_secret_bearing_dtos_redact_args_env_url_and_headers_in_debug() {
        let arg_secret = "SENTINEL_MCP_ARG_TOKEN_73104";
        let env_secret = "SENTINEL_MCP_ENV_SECRET_44123";
        let url_secret = "SENTINEL_MCP_URL_CRED_58291";
        let header_secret = "SENTINEL_MCP_HEADER_BEARER_99812";
        let sentinels = [arg_secret, env_secret, url_secret, header_secret];

        let args = vec!["--token".into(), arg_secret.into()];
        let mut env = BTreeMap::new();
        env.insert("API_KEY".into(), env_secret.into());
        let url = format!("https://user:{url_secret}@example.test/mcp?api_key={url_secret}");
        let mut headers = BTreeMap::new();
        headers.insert("Authorization".into(), header_secret.into());

        let assert_redacted = |label: &str, compact: &str, pretty: &str| {
            for (mode, rendered) in [(":?", compact), (":#?", pretty)] {
                for sentinel in sentinels {
                    assert!(
                        !rendered.contains(sentinel),
                        "{label} leaked sentinel `{sentinel}` in {mode} output: {rendered}"
                    );
                }
                assert_eq!(
                    rendered.matches("[REDACTED]").count(),
                    4,
                    "{label} expected 4 redacted carriers in {mode} output: {rendered}"
                );
            }
        };

        let create = McpServerCreateRequest {
            name: "docs".into(),
            transport_type: McpTransport::StreamableHttp,
            command: RequiredNullable(Some("npx".into())),
            args: RequiredNullable(Some(args.clone())),
            env: RequiredNullable(Some(env.clone())),
            url: RequiredNullable(Some(url.clone())),
            headers: RequiredNullable(Some(headers.clone())),
        };
        assert_redacted(
            "McpServerCreateRequest",
            &format!("{create:?}"),
            &format!("{create:#?}"),
        );

        let update = McpServerUpdateRequest {
            id: "srv-1".into(),
            name: None,
            transport_type: None,
            command: None,
            args: Some(Some(args.clone())),
            env: Some(Some(env.clone())),
            url: Some(Some(url.clone())),
            headers: Some(Some(headers.clone())),
            is_enabled: Some(true),
        };
        assert_redacted(
            "McpServerUpdateRequest",
            &format!("{update:?}"),
            &format!("{update:#?}"),
        );

        let info = McpServerInfoResponse {
            id: "srv-1".into(),
            name: "docs".into(),
            transport_type: McpTransport::StreamableHttp,
            command: Some("npx".into()),
            args: Some(args),
            env: Some(env),
            url: Some(url),
            is_enabled: true,
            default_policy: None,
            tool_policies: None,
            approved_always_tools: None,
            sort_order: 0,
            created_at: 1,
            updated_at: 2,
            headers: Some(headers),
        };
        assert_redacted("McpServerInfoResponse", &format!("{info:?}"), &format!("{info:#?}"));
    }

    #[test]
    fn mcp_server_update_distinguishes_omitted_vs_null_double_option() {
        let parsed: McpServerUpdateRequest = serde_json::from_value(json!({
            "id": "srv-1",
            "url": null,
            "is_enabled": false
        }))
        .unwrap();
        assert_eq!(parsed.url, Some(None));
        assert_eq!(parsed.command, None);
        assert_eq!(parsed.is_enabled, Some(false));
    }
}
