//! Rewrite flat `messages.tool_calls` rows (`[{"id","name","arguments"}]`)
//! persisted by early remote-agent turns/reconciliation into Meridian's
//! canonical schema_version >= 2 OpenAI format
//! (`[{"id","type":"function","function":{"name","arguments"}}]`).

/// The statements SQLite runs for this migration, in order.
pub fn sqlite_statements() -> Vec<String> {
    vec![
        "UPDATE \"messages\" \
         SET \"tool_calls\" = ( \
             SELECT json_group_array( \
                 json_object( \
                     'id', json_extract(je.value, '$.id'), \
                     'type', 'function', \
                     'function', json_object( \
                         'name', json_extract(je.value, '$.name'), \
                         'arguments', COALESCE(json_extract(je.value, '$.arguments'), '') \
                     ) \
                 ) \
             ) \
             FROM json_each(\"messages\".\"tool_calls\") AS je \
         ) \
         WHERE \"role\" = 'assistant' \
           AND \"schema_version\" >= 2 \
           AND \"tool_calls\" IS NOT NULL \
           AND json_valid(\"tool_calls\") \
           AND json_type(\"tool_calls\") = 'array' \
           AND EXISTS ( \
               SELECT 1 FROM json_each(\"messages\".\"tool_calls\") AS je \
               WHERE json_type(je.value, '$.function') IS NULL \
                 AND json_type(je.value, '$.name') = 'text' \
           )"
        .into(),
    ]
}

#[cfg(test)]
mod tests {
    use sea_orm::{ConnectionTrait, Database, DbBackend, Statement};

    use crate::agent::tool_calls::parse_stored_tool_calls;

    #[tokio::test]
    async fn rewrites_flat_remote_tool_calls_and_preserves_valid_and_legacy_rows() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.execute_unprepared("PRAGMA foreign_keys = OFF").await.unwrap();
        for sql in super::super::m0001_baseline::sqlite_statements() {
            db.execute_unprepared(&sql).await.unwrap();
        }
        db.execute_unprepared("PRAGMA foreign_keys = ON").await.unwrap();

        let flat = r#"[{"arguments":"{\"path\":\"a.rs\"}","id":"call_flat","name":"read_file"}]"#;
        let openai = r#"[{"id":"call_ok","type":"function","function":{"name":"glob","arguments":"{}"}}]"#;
        let legacy = r#"[{"type":"tool_call","data":{"call_id":"c_old","tool_name":"ls","arguments":"{}"}}]"#;

        db.execute_unprepared(&format!(
            "INSERT INTO conversations (id, agent_kind, created_at, updated_at) VALUES ('c1', 'remote_agent', 1, 1); \
             INSERT INTO messages (id, conversation_id, role, content, schema_version, created_at, tool_calls) VALUES \
               ('m_flat', 'c1', 'assistant', '', 2, 1, '{}'), \
               ('m_ok', 'c1', 'assistant', '', 2, 2, '{}'), \
               ('m_legacy', 'c1', 'assistant', '', 1, 3, '{}')",
            flat.replace('\'', "''"),
            openai.replace('\'', "''"),
            legacy.replace('\'', "''"),
        ))
        .await
        .unwrap();

        for sql in super::sqlite_statements() {
            db.execute_unprepared(&sql).await.unwrap();
        }

        let rows = db
            .query_all_raw(Statement::from_string(
                DbBackend::Sqlite,
                "SELECT id, schema_version, tool_calls FROM messages ORDER BY id",
            ))
            .await
            .unwrap();
        let mut by_id = std::collections::HashMap::<String, (i32, String)>::new();
        for row in rows {
            let id: String = row.try_get_by_index(0).unwrap();
            let ver: i32 = row.try_get_by_index(1).unwrap();
            let tc: String = row.try_get_by_index(2).unwrap();
            by_id.insert(id, (ver, tc));
        }

        let (flat_ver, flat_tc) = &by_id["m_flat"];
        let parsed = parse_stored_tool_calls(*flat_ver, Some(flat_tc)).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].id, "call_flat");
        assert_eq!(parsed[0].name, "read_file");
        assert_eq!(parsed[0].arguments, r#"{"path":"a.rs"}"#);

        assert_eq!(by_id["m_ok"].1, openai);
        assert_eq!(by_id["m_legacy"].1, legacy);
    }
}
