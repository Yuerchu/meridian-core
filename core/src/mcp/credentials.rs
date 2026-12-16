//! Encrypted storage and hydration for MCP server `env` and `headers`.
//!
//! SQLite `mcp_servers.{env,headers}` columns are kept `NULL` for all new and
//! migrated rows; the actual maps live in [`SecretsManager`] under deterministic
//! derived secret names. IPC contracts (`McpServerInfoResponse`) remain
//! unchanged by hydrating rows at the command and reconnect boundaries.

use std::collections::BTreeMap;

use crate::db::entity::mcp_server::{self, McpServerChangeset};
use crate::db::sea::cap::Db;
use crate::db::sea::ops::mcp_server as mcp_server_ops;
use crate::db::types::Json;
use crate::secrets::{SecretName, SecretScope, SecretsManager, derived_id_secret_name};

pub fn env_secret_name(server_id: &str) -> SecretName {
    derived_id_secret_name("MCP_SERVER", server_id, "ENV")
}

pub fn headers_secret_name(server_id: &str) -> SecretName {
    derived_id_secret_name("MCP_SERVER", server_id, "HEADERS")
}

async fn load_secret_map(
    secrets: &SecretsManager,
    name: &SecretName,
    kind: &str,
    server_id: &str,
) -> Result<Option<BTreeMap<String, String>>, String> {
    let raw = secrets
        .get(&SecretScope::Global, name)
        .await
        .map_err(|error| format!("failed to read MCP server `{server_id}` {kind} secret: {error}"))?;
    let Some(raw) = raw else {
        return Ok(None);
    };
    let map: BTreeMap<String, String> = serde_json::from_str(&raw)
        .map_err(|error| format!("corrupted MCP server `{server_id}` {kind} secret JSON: {error}"))?;
    Ok(Some(map))
}

async fn write_secret_map(
    secrets: &SecretsManager,
    name: &SecretName,
    kind: &str,
    server_id: &str,
    value: Option<&BTreeMap<String, String>>,
) -> Result<(), String> {
    match value {
        Some(map) => {
            let encoded = serde_json::to_string(map)
                .map_err(|error| format!("failed to encode MCP server `{server_id}` {kind}: {error}"))?;
            secrets
                .set(&SecretScope::Global, name, &encoded)
                .await
                .map_err(|error| format!("failed to save MCP server `{server_id}` {kind} secret: {error}"))
        }
        None => {
            secrets
                .delete(&SecretScope::Global, name)
                .await
                .map_err(|error| format!("failed to delete MCP server `{server_id}` {kind} secret: {error}"))?;
            Ok(())
        }
    }
}

/// Save credentials for a newly created MCP server. Skips touching the secret
/// store for fields that are `None` so creating a credential-free server does
/// not unnecessarily open the keyring.
pub async fn save_server_credentials(
    secrets: &SecretsManager,
    server_id: &str,
    env: Option<&BTreeMap<String, String>>,
    headers: Option<&BTreeMap<String, String>>,
) -> Result<(), String> {
    if let Some(env_map) = env {
        write_secret_map(secrets, &env_secret_name(server_id), "env", server_id, Some(env_map)).await?;
    }
    if let Some(headers_map) = headers {
        write_secret_map(
            secrets,
            &headers_secret_name(server_id),
            "headers",
            server_id,
            Some(headers_map),
        )
        .await?;
    }
    Ok(())
}

/// Apply a partial update to an MCP server's stored credentials:
/// - `None`: leave untouched
/// - `Some(None)`: delete from the secret store
/// - `Some(Some(map))`: store JSON map (including `"{}"` to preserve `Some({})` vs `None`)
pub async fn update_server_credentials(
    secrets: &SecretsManager,
    server_id: &str,
    env: Option<Option<&BTreeMap<String, String>>>,
    headers: Option<Option<&BTreeMap<String, String>>>,
) -> Result<(), String> {
    if let Some(next_env) = env {
        write_secret_map(secrets, &env_secret_name(server_id), "env", server_id, next_env).await?;
    }
    if let Some(next_headers) = headers {
        write_secret_map(
            secrets,
            &headers_secret_name(server_id),
            "headers",
            server_id,
            next_headers,
        )
        .await?;
    }
    Ok(())
}

/// Delete both `env` and `headers` secrets for an MCP server.
pub async fn delete_server_credentials(secrets: &SecretsManager, server_id: &str) -> Result<(), String> {
    write_secret_map(secrets, &env_secret_name(server_id), "env", server_id, None).await?;
    write_secret_map(secrets, &headers_secret_name(server_id), "headers", server_id, None).await?;
    Ok(())
}

/// Populate `row.env` and `row.headers` from [`SecretsManager`].
///
/// Fails loudly if the secret store cannot be read or contains malformed JSON;
/// never silently degrades to `None` or `{}`.
pub async fn hydrate_server(secrets: &SecretsManager, mut row: mcp_server::Model) -> Result<mcp_server::Model, String> {
    let env = load_secret_map(secrets, &env_secret_name(&row.id), "env", &row.id).await?;
    let headers = load_secret_map(secrets, &headers_secret_name(&row.id), "headers", &row.id).await?;
    row.env = env.map(Json);
    row.headers = headers.map(Json);
    Ok(row)
}

/// Hydrate a list of MCP server rows from [`SecretsManager`].
pub async fn hydrate_servers(
    secrets: &SecretsManager,
    rows: Vec<mcp_server::Model>,
) -> Result<Vec<mcp_server::Model>, String> {
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        out.push(hydrate_server(secrets, row).await?);
    }
    Ok(out)
}

/// One-time idempotent migration from plaintext `mcp_servers.{env,headers}` in
/// SQLite into [`SecretsManager`].
///
/// For each row with non-NULL `env` or `headers`:
/// 1. Write missing credentials into [`SecretsManager`] first.
/// 2. Only after secret writes succeed, clear `env = NULL, headers = NULL` in SQLite.
///
/// Touches neither the secret store nor writes to SQLite when no legacy
/// plaintext columns remain.
pub async fn migrate_plaintext_credentials(db: &Db, secrets: &SecretsManager) -> Result<(), String> {
    // pool-read-before-write: SecretsManager file/keyring I/O must not run under a SQLite write lock;
    // the follow-up write transaction only clears plaintext columns after the encrypted write succeeds.
    let rows = mcp_server_ops::list(db)
        .await
        .map_err(|error| format!("failed to list MCP servers for credential migration: {error}"))?;

    let mut migrated = 0usize;
    for row in rows {
        if row.env.is_none() && row.headers.is_none() {
            continue;
        }
        if let Some(env) = &row.env {
            let name = env_secret_name(&row.id);
            let existing = secrets
                .get(&SecretScope::Global, &name)
                .await
                .map_err(|error| format!("failed to inspect MCP server `{}` env secret: {error}", row.id))?;
            if existing.is_none() {
                write_secret_map(secrets, &name, "env", &row.id, Some(&env.0)).await?;
            }
        }
        if let Some(headers) = &row.headers {
            let name = headers_secret_name(&row.id);
            let existing = secrets
                .get(&SecretScope::Global, &name)
                .await
                .map_err(|error| format!("failed to inspect MCP server `{}` headers secret: {error}", row.id))?;
            if existing.is_none() {
                write_secret_map(secrets, &name, "headers", &row.id, Some(&headers.0)).await?;
            }
        }

        let server_id = row.id.clone();
        db.write(async |tx| {
            mcp_server_ops::update(
                tx,
                &server_id,
                McpServerChangeset {
                    env: Some(None),
                    headers: Some(None),
                    ..Default::default()
                },
            )
            .await
        })
        .await
        .map_err(|error| format!("failed to clear plaintext MCP credentials for `{}`: {error}", row.id))?;
        migrated += 1;
    }

    if migrated > 0 {
        tracing::info!(
            migrated,
            "migrated legacy MCP server credentials into encrypted secrets vault"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::db::entity::mcp_server::McpTransport;
    use crate::db::sea::sea_test_db;
    use crate::db::types::SqlBool;
    use crate::keyring::test_support::MockKeyringStore;

    fn test_secrets() -> (tempfile::TempDir, SecretsManager) {
        let dir = tempfile::tempdir().unwrap();
        let mgr = SecretsManager::new_with_keyring_store(dir.path().to_path_buf(), Arc::new(MockKeyringStore::new()));
        (dir, mgr)
    }

    fn legacy_row(
        id: &str,
        env: Option<BTreeMap<String, String>>,
        headers: Option<BTreeMap<String, String>>,
    ) -> mcp_server::Model {
        mcp_server::Model {
            id: id.to_owned(),
            name: id.to_owned(),
            transport_type: McpTransport::Stdio,
            command: Some("npx".into()),
            args: Some(Json(vec!["-y".into(), "demo".into()])),
            env: env.map(Json),
            url: None,
            headers: headers.map(Json),
            is_enabled: SqlBool::TRUE,
            disabled_tools: Json(Vec::new()),
            default_policy_json: None,
            tool_policies_json: None,
            approved_always_tools_json: None,
            sort_order: 0,
            created_at: 10,
            updated_at: 20,
        }
    }

    #[tokio::test]
    async fn legacy_plaintext_mcp_credentials_migrate_and_clear_sqlite_columns() {
        let (_dir, secrets) = test_secrets();
        let db = sea_test_db().await;

        let env = BTreeMap::from([("API_KEY".into(), "secret-env-val".into())]);
        let headers = BTreeMap::from([("Authorization".into(), "Bearer secret-hdr".into())]);
        let row = legacy_row("srv-1", Some(env.clone()), Some(headers.clone()));
        db.write(async |tx| mcp_server_ops::create(tx, row).await)
            .await
            .unwrap();

        migrate_plaintext_credentials(&db, &secrets).await.unwrap();

        // Raw SQLite row must now have NULL env & headers.
        let raw = mcp_server_ops::get(&db, "srv-1").await.unwrap().unwrap();
        assert_eq!(raw.env, None);
        assert_eq!(raw.headers, None);
        assert_eq!(raw.updated_at, 20, "migration preserves updated_at");

        // Hydrating restores exact values from SecretsManager.
        let hydrated = hydrate_server(&secrets, raw).await.unwrap();
        assert_eq!(hydrated.env.map(Json::into_inner), Some(env));
        assert_eq!(hydrated.headers.map(Json::into_inner), Some(headers));
    }

    #[tokio::test]
    async fn empty_map_is_distinguished_from_none_and_corrupted_json_fails_loudly() {
        let (_dir, secrets) = test_secrets();
        let db = sea_test_db().await;

        let empty_map = BTreeMap::new();
        let row = legacy_row("srv-empty", None, None);
        db.write(async |tx| mcp_server_ops::create(tx, row).await)
            .await
            .unwrap();

        save_server_credentials(&secrets, "srv-empty", Some(&empty_map), None)
            .await
            .unwrap();
        let raw = mcp_server_ops::get(&db, "srv-empty").await.unwrap().unwrap();
        let hydrated = hydrate_server(&secrets, raw.clone()).await.unwrap();
        assert_eq!(hydrated.env.map(Json::into_inner), Some(BTreeMap::new()));
        assert_eq!(hydrated.headers, None);

        // Clearing via update_server_credentials removes the secret.
        update_server_credentials(&secrets, "srv-empty", Some(None), None)
            .await
            .unwrap();
        let cleared = hydrate_server(&secrets, raw.clone()).await.unwrap();
        assert_eq!(cleared.env, None);

        // Corrupted JSON in secret store must fail loudly rather than defaulting.
        secrets
            .set(&SecretScope::Global, &env_secret_name("srv-empty"), "not-valid-json")
            .await
            .unwrap();
        let err = hydrate_server(&secrets, raw)
            .await
            .expect_err("malformed MCP env secret must fail");
        assert!(err.contains("srv-empty"), "{err}");
    }
}
