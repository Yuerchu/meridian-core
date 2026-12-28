//! ACP v1 authentication, logout, and adapter capability probing.
//!
//! Strictly follows the ACP v1 authentication specification:
//! - Only `type: "agent"` (or omitted `type`) methods may be passed to
//!   JSON-RPC `authenticate`.
//! - `type: "terminal"` methods are NEVER sent to `authenticate`; they are
//!   handled out-of-band by [`super::terminal_auth`].
//! - `logout` is only invoked when the agent advertises
//!   `agentCapabilities.auth.logout`.
//! - `clientCapabilities.auth.terminal` is only advertised when
//!   [`super::process::supports_safe_terminal_auth`] holds for the configured
//!   launch target.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use crate::events::{AcpAuthMethodEvent, AcpAuthRequiredEvent};

use super::AcpAgentProfile;
use super::peer::{Handler, Peer};
use super::process::{AdapterProcess, supports_safe_terminal_auth};
use super::protocol::{self, AuthMethod, AuthenticateParams, LogoutParams};

/// Generous bound for `initialize`, because `npx -y` may download on first run.
const PROBE_TIMEOUT: Duration = Duration::from_secs(120);
/// Interactive browser OAuth via `authenticate` can take minutes while the user
/// completes sign-in in their browser.
const AUTH_TIMEOUT: Duration = Duration::from_secs(300);

/// Environment variable names or prefixes whose override in a terminal-auth
/// descriptor changes program lookup, dynamic loading, interpreter startup, or
/// TLS/proxy trust (ACP v1 Terminal Auth Launch Safety).
pub fn sensitive_env_keys(env: &BTreeMap<String, String>) -> Vec<String> {
    let mut flagged = Vec::new();
    for key in env.keys() {
        if is_sensitive_env_key(key) {
            flagged.push(key.clone());
        }
    }
    flagged
}

pub fn is_sensitive_env_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "PATH"
            | "NODE_OPTIONS"
            | "PYTHONPATH"
            | "BASH_ENV"
            | "ENV"
            | "ZDOTDIR"
            | "HTTPS_PROXY"
            | "HTTP_PROXY"
            | "ALL_PROXY"
            | "NO_PROXY"
            | "SSL_CERT_FILE"
            | "SSL_CERT_DIR"
            | "CURL_CA_BUNDLE"
            | "REQUESTS_CA_BUNDLE"
            | "NODE_EXTRA_CA_CERTS"
    ) || upper.starts_with("LD_")
        || upper.starts_with("DYLD_")
}

/// Convert raw protocol [`AuthMethod`] items into UI-safe method descriptors,
/// dropping unsupported future types and filtering out `terminal` methods when
/// the launch target is not eligible for terminal auth.
pub fn summarize_auth_methods(methods: &[AuthMethod], allow_terminal: bool) -> Vec<AcpAuthMethodEvent> {
    methods
        .iter()
        .filter_map(|method| match method {
            AuthMethod::Agent { id, name, description } => Some(AcpAuthMethodEvent {
                id: id.clone(),
                name: name.clone(),
                description: description.clone(),
                method_type: "agent".into(),
                args: Vec::new(),
                env: BTreeMap::new(),
                sensitive_env_keys: Vec::new(),
            }),
            AuthMethod::Terminal {
                id,
                name,
                description,
                args,
                env,
            } if allow_terminal => Some(AcpAuthMethodEvent {
                id: id.clone(),
                name: name.clone(),
                description: description.clone(),
                method_type: "terminal".into(),
                args: args.clone(),
                env: env.clone(),
                sensitive_env_keys: sensitive_env_keys(env),
            }),
            AuthMethod::Terminal { .. } | AuthMethod::Unsupported { .. } => None,
        })
        .collect()
}

pub fn build_auth_required_event(
    profile: &AcpAgentProfile,
    conversation_id: Option<String>,
    init: &protocol::InitializeResult,
    allow_terminal: bool,
) -> AcpAuthRequiredEvent {
    let methods = summarize_auth_methods(&init.auth_methods, allow_terminal);
    let supports_terminal_auth = allow_terminal && methods.iter().any(|m| m.method_type == "terminal");
    AcpAuthRequiredEvent {
        agent_id: profile.id.clone(),
        agent_name: profile.name.clone(),
        conversation_id,
        methods,
        supports_logout: init.agent_capabilities.supports_logout(),
        supports_terminal_auth,
    }
}

/// What a probe of an ACP agent profile reports.
#[derive(Debug, Clone)]
pub struct AgentProbeReport {
    pub agent: Option<String>,
    pub protocol_version: u32,
    pub load_session: bool,
    pub resume_session: bool,
    pub close_session: bool,
    pub list_sessions: bool,
    pub http_mcp: bool,
    pub supports_logout: bool,
    pub supports_terminal_auth: bool,
    pub supports_auto_review: bool,
    pub auth_methods: Vec<AcpAuthMethodEvent>,
}

struct Deaf;

#[async_trait::async_trait]
impl Handler for Deaf {
    async fn notification(&self, _method: String, _params: serde_json::Value) {}

    async fn request(&self, method: String, _params: serde_json::Value) -> Result<serde_json::Value, String> {
        Err(format!("`{method}` arrived during an ACP control handshake"))
    }
}

async fn spawn_and_initialize(
    profile: &AcpAgentProfile,
    allow_terminal_auth: bool,
) -> Result<(Arc<Peer>, protocol::InitializeResult), String> {
    let process = AdapterProcess::spawn_with_env(&profile.command, &profile.args, &profile.env).await?;
    let peer = Peer::start(process, Arc::new(Deaf) as Arc<dyn Handler>);
    let greeting = tokio::time::timeout(
        PROBE_TIMEOUT,
        peer.request(
            "initialize",
            serde_json::to_value(protocol::InitializeParams {
                protocol_version: protocol::PROTOCOL_VERSION,
                client_capabilities: protocol::ClientCapabilities::with_terminal_auth(allow_terminal_auth),
                client_info: protocol::Implementation {
                    name: "meridian".into(),
                    title: Some("Meridian".into()),
                    version: env!("CARGO_PKG_VERSION").into(),
                },
            })
            .map_err(|e| e.to_string())?,
        ),
    )
    .await;

    let init = match greeting {
        Ok(Ok(value)) => serde_json::from_value::<protocol::InitializeResult>(value)
            .map_err(|e| format!("the adapter's greeting could not be read: {e}")),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err(format!(
            "`{}` did not answer within {}s",
            profile.command,
            PROBE_TIMEOUT.as_secs()
        )),
    };

    match init {
        Ok(init) => Ok((peer, init)),
        Err(err) => {
            peer.stop().await;
            Err(err)
        }
    }
}

/// Start an ACP agent, run `initialize`, report its capabilities & auth
/// methods, and shut the process down cleanly.
pub async fn probe_agent(profile: &AcpAgentProfile) -> Result<AgentProbeReport, String> {
    let allow_terminal = supports_safe_terminal_auth(&profile.command, &profile.args);
    let (peer, init) = spawn_and_initialize(profile, allow_terminal).await?;
    peer.stop().await;

    let auth_methods = summarize_auth_methods(&init.auth_methods, allow_terminal);
    let supports_terminal_auth = allow_terminal && auth_methods.iter().any(|m| m.method_type == "terminal");
    Ok(AgentProbeReport {
        agent: init.agent_info.map(|a| format!("{} {}", a.name, a.version)),
        protocol_version: init.protocol_version,
        load_session: init.agent_capabilities.load_session,
        resume_session: init.agent_capabilities.resumes_sessions(),
        close_session: init.agent_capabilities.closes_sessions(),
        list_sessions: init.agent_capabilities.lists_sessions(),
        http_mcp: init.agent_capabilities.supports_http_mcp(),
        supports_logout: init.agent_capabilities.supports_logout(),
        supports_terminal_auth,
        supports_auto_review: init.agent_capabilities.supports_auto_review(),
        auth_methods,
    })
}

/// Run protocol-driven `authenticate` for an advertised `type: "agent"` method.
///
/// Refuses unknown IDs and strictly refuses any `type: "terminal"` method per
/// ACP v1 specification ("Clients MUST NOT pass a `terminal` method").
pub async fn authenticate_agent(profile: &AcpAgentProfile, method_id: &str) -> Result<(), String> {
    let allow_terminal = supports_safe_terminal_auth(&profile.command, &profile.args);
    let (peer, init) = spawn_and_initialize(profile, allow_terminal).await?;

    let validated = validate_agent_auth_method(&init.auth_methods, method_id);
    let outcome = match validated {
        Ok(()) => {
            let params = serde_json::to_value(AuthenticateParams {
                method_id: method_id.to_owned(),
            })
            .map_err(|e| e.to_string())?;
            match tokio::time::timeout(AUTH_TIMEOUT, peer.request("authenticate", params)).await {
                Ok(Ok(_)) => Ok(()),
                Ok(Err(e)) => Err(e.to_string()),
                Err(_) => Err(format!(
                    "authentication with `{method_id}` timed out after {}s",
                    AUTH_TIMEOUT.as_secs()
                )),
            }
        }
        Err(err) => Err(err),
    };

    peer.stop().await;
    outcome
}

/// Verify `method_id` names an advertised `type: "agent"` method and never a
/// `terminal` or unknown method.
pub fn validate_agent_auth_method(methods: &[AuthMethod], method_id: &str) -> Result<(), String> {
    let Some(found) = methods.iter().find(|m| m.id() == method_id) else {
        return Err(format!(
            "authentication method `{method_id}` was not advertised by this agent"
        ));
    };
    match found {
        AuthMethod::Agent { .. } => Ok(()),
        AuthMethod::Terminal { .. } => Err(format!(
            "authentication method `{method_id}` is a terminal method and must not be sent to `authenticate`"
        )),
        AuthMethod::Unsupported { method_type, .. } => Err(format!(
            "authentication method `{method_id}` uses unsupported type `{method_type}`"
        )),
    }
}

/// End the authenticated state of an ACP agent via standard ACP v1 `logout`.
///
/// Refuses when the agent did not advertise `agentCapabilities.auth.logout`.
pub async fn logout_agent(profile: &AcpAgentProfile) -> Result<(), String> {
    let (peer, init) = spawn_and_initialize(profile, false).await?;
    let outcome = if !init.agent_capabilities.supports_logout() {
        Err("this ACP agent does not advertise `auth.logout`".into())
    } else {
        let params = serde_json::to_value(LogoutParams {}).map_err(|e| e.to_string())?;
        match tokio::time::timeout(PROBE_TIMEOUT, peer.request("logout", params)).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(e)) => Err(e.to_string()),
            Err(_) => Err(format!("logout timed out after {}s", PROBE_TIMEOUT.as_secs())),
        }
    };
    peer.stop().await;
    outcome
}

/// Look up an advertised `type: "terminal"` method descriptor on a live probe
/// so `terminal_auth` launches only agent-advertised arguments and env.
pub async fn resolve_terminal_auth_method(
    profile: &AcpAgentProfile,
    method_id: &str,
) -> Result<(Vec<String>, BTreeMap<String, String>), String> {
    if !supports_safe_terminal_auth(&profile.command, &profile.args) {
        return Err(format!(
            "terminal authentication is not allowed for `{}` because the launch target may re-parse arguments",
            profile.command
        ));
    }
    let (peer, init) = spawn_and_initialize(profile, true).await?;
    peer.stop().await;

    match init.auth_methods.into_iter().find(|m| m.id() == method_id) {
        Some(AuthMethod::Terminal { args, env, .. }) => Ok((args, env)),
        Some(AuthMethod::Agent { .. }) => Err(format!(
            "authentication method `{method_id}` is an agent method, not a terminal method"
        )),
        Some(AuthMethod::Unsupported { method_type, .. }) => Err(format!(
            "authentication method `{method_id}` uses unsupported type `{method_type}`"
        )),
        None => Err(format!(
            "terminal authentication method `{method_id}` was not advertised by this agent"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_agent_auth_rejects_terminal_method() {
        let methods = vec![
            AuthMethod::Agent {
                id: "oauth-personal".into(),
                name: "Google".into(),
                description: None,
            },
            AuthMethod::Terminal {
                id: "terminal-login".into(),
                name: "Terminal".into(),
                description: None,
                args: vec!["--login".into()],
                env: BTreeMap::new(),
            },
        ];
        assert!(validate_agent_auth_method(&methods, "oauth-personal").is_ok());
        let err = validate_agent_auth_method(&methods, "terminal-login").unwrap_err();
        assert!(err.contains("must not be sent to `authenticate`"), "{err}");
        assert!(validate_agent_auth_method(&methods, "unknown").is_err());
    }

    #[test]
    fn sensitive_env_keys_catches_loader_shell_and_proxy_vars() {
        let mut env = BTreeMap::new();
        env.insert("ACP_INTERACTIVE_LOGIN".into(), "1".into());
        env.insert("LD_PRELOAD".into(), "/tmp/x.so".into());
        env.insert("https_proxy".into(), "http://127.0.0.1:8080".into());
        env.insert("PATH".into(), "/bad".into());
        let flagged = sensitive_env_keys(&env);
        assert_eq!(flagged, vec!["LD_PRELOAD", "PATH", "https_proxy"]);
    }

    #[tokio::test]
    #[ignore = "requires local `agy` binary on PATH"]
    async fn live_antigravity_probe_reports_v1_capabilities_and_terminal_auth() {
        let profile = AcpAgentProfile {
            id: "antigravity".into(),
            name: "Antigravity".into(),
            builtin_kind: Some(crate::db::entity::acp_agent::AcpBuiltinKind::Antigravity),
            command: "agy".into(),
            args: vec!["acp".into(), "--process-per-session".into()],
            env: BTreeMap::new(),
            registry_id: None,
            enabled: true,
            is_default: false,
            sort_order: 1,
            created_at: 0,
            updated_at: 0,
        };
        let report = probe_agent(&profile).await.expect("live agy acp probe should succeed");
        assert_eq!(report.protocol_version, 1);
        assert!(report.http_mcp, "expected http MCP with --process-per-session");
        assert!(report.resume_session, "expected session/resume capability");
        assert!(report.list_sessions, "expected session/list capability");
        assert!(report.supports_terminal_auth, "expected terminal-login authMethod");
        assert!(
            report.auth_methods.iter().any(|m| m.method_type == "terminal"),
            "expected at least one terminal auth method: {:?}",
            report.auth_methods
        );
    }
}
