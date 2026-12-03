//! Multi-agent ACP profiles (`acp_agents`), per-session agent binding
//! (`acp_sessions.agent_id`), and generalizing legacy `'claude_code'` runner
//! spellings across `conversations`, `turns`, `audit_messages`, `board_tasks`,
//! and `background_tasks` to `'acp'`.

use sea_orm::sea_query::IndexOrder::Asc;

use super::{Object, big_int, check, index, integer, render_sqlite, t, table, text};

/// Default Claude Code adapter package, mirrored here so migration SQL stays
/// self-contained even if the runtime default changes later.
const DEFAULT_CLAUDE_ARGS_JSON: &str = r#"["-y","@agentclientprotocol/claude-agent-acp@0.84.0"]"#;
const DEFAULT_ANTIGRAVITY_ARGS_JSON: &str = r#"["acp","--process-per-session"]"#;

#[rustfmt::skip]
pub(super) fn objects() -> Vec<Object> {
    vec![
        t(table("acp_agents")
            .col(text("id").not_null().primary_key())
            .col(text("name").not_null())
            .col(text("builtin_kind"))
            .col(text("command").not_null())
            .col(text("args_json").not_null().default("[]"))
            .col(text("env_json").not_null().default("{}"))
            .col(text("registry_id"))
            .col(integer("enabled").not_null().default(1))
            .col(integer("is_default").not_null().default(0))
            .col(integer("sort_order").not_null().default(0))
            .col(big_int("created_at").not_null())
            .col(big_int("updated_at").not_null())
            .check(check("builtin_kind IN ('claude_code', 'antigravity')"))
            .check(check("json_valid(args_json) AND json_type(args_json) = 'array'"))
            .check(check("json_valid(env_json) AND json_type(env_json) = 'object'"))
            .check(check("enabled IN (0, 1)"))
            .check(check("is_default IN (0, 1)"))
        ),
        index(
            "idx_acp_agents_sort",
            "acp_agents",
            &[("sort_order", Asc), ("created_at", Asc)],
            false,
            None,
        ),
    ]
}

/// The statements SQLite runs for this migration, in order.
pub fn sqlite_statements() -> Vec<String> {
    let mut out = render_sqlite(&objects());
    // Seed built-in profiles, carrying over any user-configured legacy
    // `acp.command` / `acp.args` into `claude_code`.
    out.push(format!(
        "INSERT INTO \"acp_agents\" \
         (\"id\", \"name\", \"builtin_kind\", \"command\", \"args_json\", \"env_json\", \"registry_id\", \
          \"enabled\", \"is_default\", \"sort_order\", \"created_at\", \"updated_at\") \
         VALUES (\
           'claude_code', 'Claude Code', 'claude_code', \
           COALESCE((SELECT value FROM preferences WHERE key = 'acp.command' AND trim(value) <> ''), 'npx'), \
           COALESCE((SELECT value FROM preferences WHERE key = 'acp.args' AND json_valid(value) AND json_type(value) = 'array'), '{DEFAULT_CLAUDE_ARGS_JSON}'), \
           '{{}}', NULL, 1, 1, 0, 0, 0\
         )"
    ));
    out.push(format!(
        "INSERT INTO \"acp_agents\" \
         (\"id\", \"name\", \"builtin_kind\", \"command\", \"args_json\", \"env_json\", \"registry_id\", \
          \"enabled\", \"is_default\", \"sort_order\", \"created_at\", \"updated_at\") \
         VALUES (\
           'antigravity', 'Antigravity', 'antigravity', \
           'agy', '{DEFAULT_ANTIGRAVITY_ARGS_JSON}', \
           '{{}}', NULL, 1, 0, 1, 0, 0\
         )"
    ));
    out.push("DELETE FROM \"preferences\" WHERE \"key\" IN ('acp.command', 'acp.args')".into());

    // Rebuild `acp_sessions` to add `agent_id` with a foreign key to `acp_agents`
    // and scope uniqueness to `(agent_id, acp_session_id)`. Keep `agent_id` last
    // so column order matches PostgreSQL's `ALTER TABLE ... ADD COLUMN`.
    out.push(
        "CREATE TABLE \"acp_sessions_m0023\" ( \
           \"conversation_id\" text NOT NULL PRIMARY KEY, \
           \"acp_session_id\" text, \
           \"cwd\" text NOT NULL, \
           \"created_at\" integer NOT NULL, \
           \"updated_at\" integer NOT NULL, \
           \"agent_id\" text NOT NULL DEFAULT 'claude_code', \
           FOREIGN KEY (\"conversation_id\") REFERENCES \"conversations\" (\"id\") ON DELETE CASCADE, \
           FOREIGN KEY (\"agent_id\") REFERENCES \"acp_agents\" (\"id\") ON DELETE RESTRICT \
         )"
        .into(),
    );
    out.push(
        "INSERT INTO \"acp_sessions_m0023\" \
         (\"conversation_id\", \"acp_session_id\", \"cwd\", \"created_at\", \"updated_at\", \"agent_id\") \
         SELECT \"conversation_id\", \"acp_session_id\", \"cwd\", \"created_at\", \"updated_at\", 'claude_code' \
         FROM \"acp_sessions\""
            .into(),
    );
    out.push("DROP TABLE \"acp_sessions\"".into());
    out.push("ALTER TABLE \"acp_sessions_m0023\" RENAME TO \"acp_sessions\"".into());
    out.push(
        "CREATE UNIQUE INDEX \"idx_acp_sessions_agent_session\" \
         ON \"acp_sessions\" (\"agent_id\" ASC, \"acp_session_id\" ASC)"
            .into(),
    );
    out.push("CREATE INDEX \"idx_acp_sessions_agent\" ON \"acp_sessions\" (\"agent_id\" ASC)".into());

    // Rebuild `board_tasks` to widen `agent_kind` from `'claude_code'` to `'acp'`
    // and carry `acp_agent_id`. Keep `acp_agent_id` last so column order matches
    // PostgreSQL's `ALTER TABLE ... ADD COLUMN`.
    out.push(
        "CREATE TABLE \"board_tasks_m0023\" ( \
           \"id\" text NOT NULL PRIMARY KEY, \
           \"project_id\" text NOT NULL, \
           \"conversation_id\" text, \
           \"source\" text NOT NULL, \
           \"title\" text NOT NULL, \
           \"request\" text, \
           \"stage\" text NOT NULL, \
           \"position\" integer NOT NULL, \
           \"agent_kind\" text, \
           \"worktree_path\" text, \
           \"created_at\" integer NOT NULL, \
           \"updated_at\" integer NOT NULL, \
           \"worktree_removed_at\" integer, \
           \"acp_agent_id\" text, \
           FOREIGN KEY (\"project_id\") REFERENCES \"projects\" (\"id\") ON DELETE CASCADE, \
           FOREIGN KEY (\"conversation_id\") REFERENCES \"conversations\" (\"id\") ON DELETE SET NULL, \
           FOREIGN KEY (\"acp_agent_id\") REFERENCES \"acp_agents\" (\"id\") ON DELETE SET NULL, \
           CHECK (source IN ('local')), \
           CHECK (stage IN ('backlog', 'running', 'review', 'done')), \
           CHECK (agent_kind IN ('native', 'acp')) \
         )"
        .into(),
    );
    out.push(
        "INSERT INTO \"board_tasks_m0023\" \
         (\"id\", \"project_id\", \"conversation_id\", \"source\", \"title\", \"request\", \"stage\", \"position\", \
          \"agent_kind\", \"worktree_path\", \"created_at\", \"updated_at\", \"worktree_removed_at\", \"acp_agent_id\") \
         SELECT \"id\", \"project_id\", \"conversation_id\", \"source\", \"title\", \"request\", \"stage\", \"position\", \
                CASE WHEN \"agent_kind\" = 'claude_code' THEN 'acp' ELSE \"agent_kind\" END, \
                \"worktree_path\", \"created_at\", \"updated_at\", \"worktree_removed_at\", \
                CASE WHEN \"agent_kind\" = 'claude_code' THEN 'claude_code' ELSE NULL END \
         FROM \"board_tasks\""
            .into(),
    );
    out.push("DROP TABLE \"board_tasks\"".into());
    out.push("ALTER TABLE \"board_tasks_m0023\" RENAME TO \"board_tasks\"".into());
    out.push("CREATE INDEX \"idx_board_tasks_stage\" ON \"board_tasks\" (\"stage\" ASC, \"position\" ASC)".into());
    out.push(
        "CREATE UNIQUE INDEX \"idx_board_tasks_conversation\" ON \"board_tasks\" (\"conversation_id\" ASC)".into(),
    );

    // Rebuild `background_tasks` so `runner` uses `'acp'` instead of `'claude_code'`.
    out.push(
        "CREATE TABLE \"background_tasks_m0023\" ( \
           \"id\" text NOT NULL PRIMARY KEY, \
           \"conversation_id\" text NOT NULL, \
           \"runner\" text NOT NULL, \
           \"external_id\" text, \
           \"spawned_turn_id\" text, \
           \"spawned_call_id\" text, \
           \"kind\" text NOT NULL, \
           \"command\" text, \
           \"description\" text, \
           \"cwd\" text, \
           \"sandbox\" text, \
           \"state\" text NOT NULL, \
           \"exit_code\" integer, \
           \"ended_reason\" text, \
           \"output_path\" text, \
           \"output_bytes\" integer NOT NULL DEFAULT 0, \
           \"output_truncated\" integer NOT NULL DEFAULT 0, \
           \"started_at\" integer NOT NULL, \
           \"ended_at\" integer, \
           \"notified_at\" integer, \
           \"notified_turn_id\" text, \
           FOREIGN KEY (\"conversation_id\") REFERENCES \"conversations\" (\"id\") ON DELETE CASCADE, \
           CHECK (runner IN ('native', 'acp')), \
           CHECK (kind IN ('command', 'agent')), \
           CHECK (state IN ('running', 'completed', 'failed', 'stopped', 'lost')), \
           CHECK (output_truncated IN (0, 1)) \
         )"
        .into(),
    );
    out.push(
        "INSERT INTO \"background_tasks_m0023\" \
         (\"id\", \"conversation_id\", \"runner\", \"external_id\", \"spawned_turn_id\", \"spawned_call_id\", \
          \"kind\", \"command\", \"description\", \"cwd\", \"sandbox\", \"state\", \"exit_code\", \"ended_reason\", \
          \"output_path\", \"output_bytes\", \"output_truncated\", \"started_at\", \"ended_at\", \"notified_at\", \
          \"notified_turn_id\") \
         SELECT \"id\", \"conversation_id\", \
                CASE WHEN \"runner\" = 'claude_code' THEN 'acp' ELSE \"runner\" END, \
                \"external_id\", \"spawned_turn_id\", \"spawned_call_id\", \
                \"kind\", \"command\", \"description\", \"cwd\", \"sandbox\", \"state\", \"exit_code\", \"ended_reason\", \
                \"output_path\", \"output_bytes\", \"output_truncated\", \"started_at\", \"ended_at\", \"notified_at\", \
                \"notified_turn_id\" \
         FROM \"background_tasks\""
            .into(),
    );
    out.push("DROP TABLE \"background_tasks\"".into());
    out.push("ALTER TABLE \"background_tasks_m0023\" RENAME TO \"background_tasks\"".into());
    out.push(
        "CREATE INDEX \"idx_background_tasks_conversation\" \
         ON \"background_tasks\" (\"conversation_id\" ASC, \"started_at\" ASC)"
            .into(),
    );

    // Generalize remaining stored enum spellings.
    out.push("UPDATE \"conversations\" SET \"agent_kind\" = 'acp' WHERE \"agent_kind\" = 'claude_code'".into());
    out.push("UPDATE \"turns\" SET \"origin\" = 'acp' WHERE \"origin\" = 'claude_code'".into());
    out.push("UPDATE \"audit_messages\" SET \"turn_origin\" = 'acp' WHERE \"turn_origin\" = 'claude_code'".into());
    out
}

#[cfg(test)]
mod tests {
    use sea_orm::{ConnectionTrait, Database, DbBackend, Statement};

    #[tokio::test]
    async fn migrates_legacy_acp_config_sessions_board_and_turns() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.execute_unprepared("PRAGMA foreign_keys = ON").await.unwrap();
        for sql in super::super::m0001_baseline::sqlite_statements() {
            db.execute_unprepared(&sql).await.unwrap();
        }
        for sql in super::super::m0003_background_tasks::sqlite_statements() {
            db.execute_unprepared(&sql).await.unwrap();
        }
        for sql in super::super::m0005_board_tasks::sqlite_statements() {
            db.execute_unprepared(&sql).await.unwrap();
        }

        // Seed legacy preferences, conversation, acp_session, board_task, background_task, turn.
        db.execute_unprepared(
            "INSERT INTO preferences (key, value, updated_at) VALUES \
             ('acp.command', 'custom-claude', 1), \
             ('acp.args', '[\"--acp\"]', 1)",
        )
        .await
        .unwrap();
        db.execute_unprepared(
            "INSERT INTO projects (id, name, path, created_at, updated_at) VALUES ('p1', 'repo', '/repo', 1, 1)",
        )
        .await
        .unwrap();
        db.execute_unprepared(
            "INSERT INTO conversations (id, project_id, agent_kind, created_at, updated_at) \
             VALUES ('c1', 'p1', 'claude_code', 1, 1)",
        )
        .await
        .unwrap();
        db.execute_unprepared(
            "INSERT INTO acp_sessions (conversation_id, acp_session_id, cwd, created_at, updated_at) \
             VALUES ('c1', 'sess-1', '/repo', 1, 1)",
        )
        .await
        .unwrap();
        db.execute_unprepared(
            "INSERT INTO board_tasks (id, project_id, conversation_id, source, title, stage, position, agent_kind, created_at, updated_at) \
             VALUES ('b1', 'p1', 'c1', 'local', 'task', 'running', 0, 'claude_code', 1, 1)",
        )
        .await
        .unwrap();
        db.execute_unprepared(
            "INSERT INTO background_tasks (id, conversation_id, runner, kind, state, started_at) \
             VALUES ('bg1', 'c1', 'claude_code', 'command', 'running', 1)",
        )
        .await
        .unwrap();
        db.execute_unprepared(
            "INSERT INTO turns (id, conversation_id, origin, status, started_at, updated_at) \
             VALUES ('t1', 'c1', 'claude_code', 'done', 1, 1)",
        )
        .await
        .unwrap();

        for sql in super::sqlite_statements() {
            db.execute_unprepared(&sql).await.unwrap();
        }

        // Legacy preferences migrated into claude_code agent and removed.
        let cc = db
            .query_one_raw(Statement::from_string(
                DbBackend::Sqlite,
                "SELECT command, args_json, is_default FROM acp_agents WHERE id = 'claude_code'",
            ))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(cc.try_get_by_index::<String>(0).unwrap(), "custom-claude");
        assert_eq!(cc.try_get_by_index::<String>(1).unwrap(), r#"["--acp"]"#);
        assert_eq!(cc.try_get_by_index::<i32>(2).unwrap(), 1);

        let agy = db
            .query_one_raw(Statement::from_string(
                DbBackend::Sqlite,
                "SELECT command, args_json, builtin_kind FROM acp_agents WHERE id = 'antigravity'",
            ))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(agy.try_get_by_index::<String>(0).unwrap(), "agy");
        assert_eq!(
            agy.try_get_by_index::<String>(1).unwrap(),
            r#"["acp","--process-per-session"]"#
        );
        assert_eq!(agy.try_get_by_index::<String>(2).unwrap(), "antigravity");

        let pref_count = db
            .query_one_raw(Statement::from_string(
                DbBackend::Sqlite,
                "SELECT COUNT(*) FROM preferences WHERE key IN ('acp.command', 'acp.args')",
            ))
            .await
            .unwrap()
            .unwrap()
            .try_get_by_index::<i64>(0)
            .unwrap();
        assert_eq!(pref_count, 0);

        let sess = db
            .query_one_raw(Statement::from_string(
                DbBackend::Sqlite,
                "SELECT agent_id, acp_session_id FROM acp_sessions WHERE conversation_id = 'c1'",
            ))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sess.try_get_by_index::<String>(0).unwrap(), "claude_code");
        assert_eq!(
            sess.try_get_by_index::<Option<String>>(1).unwrap().as_deref(),
            Some("sess-1")
        );

        let card = db
            .query_one_raw(Statement::from_string(
                DbBackend::Sqlite,
                "SELECT agent_kind, acp_agent_id FROM board_tasks WHERE id = 'b1'",
            ))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(card.try_get_by_index::<String>(0).unwrap(), "acp");
        assert_eq!(
            card.try_get_by_index::<Option<String>>(1).unwrap().as_deref(),
            Some("claude_code")
        );

        let conv_kind = db
            .query_one_raw(Statement::from_string(
                DbBackend::Sqlite,
                "SELECT agent_kind FROM conversations WHERE id = 'c1'",
            ))
            .await
            .unwrap()
            .unwrap()
            .try_get_by_index::<String>(0)
            .unwrap();
        assert_eq!(conv_kind, "acp");

        let bg_runner = db
            .query_one_raw(Statement::from_string(
                DbBackend::Sqlite,
                "SELECT runner FROM background_tasks WHERE id = 'bg1'",
            ))
            .await
            .unwrap()
            .unwrap()
            .try_get_by_index::<String>(0)
            .unwrap();
        assert_eq!(bg_runner, "acp");

        let turn_origin = db
            .query_one_raw(Statement::from_string(
                DbBackend::Sqlite,
                "SELECT origin FROM turns WHERE id = 't1'",
            ))
            .await
            .unwrap()
            .unwrap()
            .try_get_by_index::<String>(0)
            .unwrap();
        assert_eq!(turn_origin, "acp");
    }
}
