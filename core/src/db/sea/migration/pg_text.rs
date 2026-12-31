//! PostgreSQL renderings for the SQLite migration chain.
//!
//! Sea-query renders tables, columns, keys and indexes. The expressions it
//! deliberately carries as text are translated here, with no skip-on-error
//! path. A new SQLite-only construct therefore fails migration loudly instead
//! of producing a weaker database.

use sea_orm::DbErr;
use sea_orm::sea_query::PostgresQueryBuilder;

use super::pg::TableSet;
use super::{
    BASELINE_NAME, Object, m0001_baseline, m0003_background_tasks, m0005_board_tasks, m0006_local_inference_backend,
    m0007_compact_keep_recent_tokens, m0008_mcp_disabled_tools, m0009_readable_mime_overrides,
    m0011_custom_tool_execution, m0012_many_to_many_models, m0013_media_generations, m0014_emoji_embeddings,
    m0015_cache_ttl_and_lifecycle, m0016_generalize_channel_sources, m0017_mcp_tool_policies,
    m0022_remote_agent_sessions, m0024_board_task_reviews, m0030_conversation_tools,
    m0032_foreign_key_and_hot_path_indexes,
};

/// The SQLite money checks allow zero or an unsigned canonical decimal with
/// at most 20 integer digits, at most 18 fractional digits, no leading zeroes
/// and no trailing fractional zero. One regular expression states the same
/// contract without SQLite's typeof/GLOB/instr/substr vocabulary.
const MONEY_PATTERN: &str = "^(0|[1-9][0-9]{0,19}|(0|[1-9][0-9]{0,19})\\.[0-9]{0,17}[1-9])$";

const JSON_HELPERS: &[&str] = &[
    "CREATE FUNCTION meridian_json_valid(value TEXT) RETURNS BOOLEAN AS $$
BEGIN
  IF value IS NULL THEN RETURN FALSE; END IF;
  PERFORM value::jsonb;
  RETURN TRUE;
EXCEPTION WHEN others THEN RETURN FALSE;
END $$ LANGUAGE plpgsql IMMUTABLE",
    "CREATE FUNCTION meridian_json_type(value TEXT) RETURNS TEXT AS $$
BEGIN
  IF value IS NULL OR NOT meridian_json_valid(value) THEN RETURN NULL; END IF;
  RETURN jsonb_typeof(value::jsonb);
END $$ LANGUAGE plpgsql IMMUTABLE",
];

fn replace_function(expression: &str, sqlite: &str, postgres: &str) -> String {
    let mut out = String::with_capacity(expression.len());
    let mut rest = expression;
    let needle = format!("{sqlite}(");
    while let Some(at) = rest.find(&needle) {
        let start = at + needle.len();
        let Some(end) = rest[start..].find(')') else {
            return expression.to_owned();
        };
        let argument = &rest[start..start + end];
        if argument.is_empty() || !argument.chars().all(|c| c == '_' || c.is_ascii_alphanumeric()) {
            return expression.to_owned();
        }
        out.push_str(&rest[..at]);
        out.push_str(postgres);
        out.push('(');
        out.push_str(argument);
        out.push(')');
        rest = &rest[start + end + 1..];
    }
    out.push_str(rest);
    out
}

/// Translates one SQLite CHECK body. Standard SQL passes through; the three
/// non-standard families are money, JSON and lowercase hexadecimal hashes.
pub(crate) fn check(expression: &str) -> Result<String, DbErr> {
    let expression = expression.trim();
    if expression.contains("typeof(") {
        let column = expression.split_whitespace().next().unwrap_or_default();
        if column.is_empty()
            || !column.chars().all(|c| c == '_' || c.is_ascii_alphanumeric())
            || !expression.contains("NOT GLOB '*[^0-9.]*'")
        {
            return Err(DbErr::Migration(format!("unknown SQLite money CHECK: {expression}")));
        }
        return Ok(format!("{column} IS NULL OR {column} ~ '{MONEY_PATTERN}'"));
    }

    let mut out = replace_function(expression, "json_valid", "meridian_json_valid");
    out = replace_function(&out, "json_type", "meridian_json_type");
    let hash = regex::Regex::new(r"([a-z_][a-z0-9_]*) NOT GLOB '\*\[\^0-9a-f\]\*'").unwrap();
    out = hash.replace_all(&out, "$1 ~ '^[0-9a-f]*$'").into_owned();

    let validation = out
        .replace("meridian_json_valid(", "json_ok(")
        .replace("meridian_json_type(", "json_kind(");
    for token in ["GLOB", "json_valid(", "json_type(", "typeof(", "instr(", "substr("] {
        if validation.contains(token) {
            return Err(DbErr::Migration(format!(
                "CHECK retains SQLite-only token {token}: {expression}"
            )));
        }
    }
    Ok(out)
}

/// Rewrites every CHECK body in a rendered CREATE TABLE. Parenthesis depth
/// and quoted strings are tracked so nested CASE expressions and 'array' do
/// not confuse the extractor.
fn translate_checks(sql: &str) -> Result<String, DbErr> {
    let mut out = String::with_capacity(sql.len());
    let mut cursor = 0;
    while let Some(relative) = sql[cursor..].find("CHECK") {
        let at = cursor + relative;
        let before_ok = at == 0 || !sql.as_bytes()[at - 1].is_ascii_alphanumeric();
        let after = at + 5;
        let after_ok = after >= sql.len() || !sql.as_bytes()[after].is_ascii_alphanumeric();
        let open = sql[after..].find('(').map(|i| after + i);
        if !before_ok || !after_ok || open.is_none() {
            out.push_str(&sql[cursor..after]);
            cursor = after;
            continue;
        }
        let open = open.unwrap();
        out.push_str(&sql[cursor..=open]);
        let mut depth = 1usize;
        let mut quote = None;
        let mut i = open + 1;
        let bytes = sql.as_bytes();
        while i < bytes.len() && depth > 0 {
            let ch = bytes[i] as char;
            if let Some(q) = quote {
                if ch == q {
                    if i + 1 < bytes.len() && bytes[i + 1] as char == q {
                        i += 2;
                        continue;
                    }
                    quote = None;
                }
            } else if ch == '\'' || ch == '"' {
                quote = Some(ch);
            } else if ch == '(' {
                depth += 1;
            } else if ch == ')' {
                depth -= 1;
            }
            i += 1;
        }
        if depth != 0 {
            return Err(DbErr::Migration(format!("unterminated CHECK in {sql}")));
        }
        let body = &sql[open + 1..i - 1];
        out.push_str(&check(body)?);
        out.push(')');
        cursor = i;
    }
    out.push_str(&sql[cursor..]);
    Ok(out)
}

fn target_table(sql: &str) -> Option<String> {
    let lower = sql.trim_start().to_ascii_lowercase();
    let lower = lower.replace('"', "");
    let direct = [
        "alter table ",
        "create table ",
        "insert into ",
        "update ",
        "delete from ",
        "drop table ",
    ];
    for prefix in direct {
        if let Some(rest) = lower.strip_prefix(prefix) {
            return rest
                .split(|c: char| !(c == '_' || c.is_ascii_alphanumeric()))
                .next()
                .map(str::to_owned);
        }
    }
    if lower.starts_with("create ") && lower.contains(" index ") || lower.starts_with("create trigger ") {
        let on = lower.find(" on ")?;
        return lower[on + 4..]
            .split(|c: char| !(c == '_' || c.is_ascii_alphanumeric()))
            .next()
            .map(str::to_owned);
    }
    None
}

fn filter(statements: Vec<String>, set: TableSet) -> Vec<String> {
    statements
        .into_iter()
        .filter(|sql| target_table(sql).is_none_or(|table| set.includes(&table)))
        .collect()
}

fn split_top_level(inner: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut depth = 0usize;
    let mut quote = None;
    let bytes = inner.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let ch = bytes[i] as char;
        if let Some(q) = quote {
            if ch == q {
                if i + 1 < bytes.len() && bytes[i + 1] as char == q {
                    i += 2;
                    continue;
                }
                quote = None;
            }
        } else {
            match ch {
                '\'' | '"' => quote = Some(ch),
                '(' => depth += 1,
                ')' => depth -= 1,
                ',' if depth == 0 => {
                    parts.push(inner[start..i].trim().to_owned());
                    start = i + 1;
                }
                _ => {}
            }
        }
        i += 1;
    }
    parts.push(inner[start..].trim().to_owned());
    parts
}

/// PostgreSQL requires referenced tables to exist, while SQLite accepts the
/// baseline's forward and cyclic references. Create tables first, then attach
/// every foreign key. The conversations/messages cycle makes sorting alone
/// insufficient.
fn table_without_foreign_keys(sql: &str) -> (String, Vec<String>) {
    let open = sql.find('(').expect("CREATE TABLE columns");
    let close = sql.rfind(')').expect("CREATE TABLE closing parenthesis");
    let mut columns = Vec::new();
    let mut keys = Vec::new();
    for part in split_top_level(&sql[open + 1..close]) {
        if part.to_ascii_uppercase().starts_with("FOREIGN KEY ") {
            keys.push(part);
        } else {
            columns.push(part);
        }
    }
    (
        format!("{}{}{}", &sql[..=open], columns.join(", "), &sql[close..]),
        keys,
    )
}

fn referenced_table(foreign_key: &str) -> Option<String> {
    let lower = foreign_key.to_ascii_lowercase().replace('"', "");
    let at = lower.find(" references ")?;
    lower[at + 12..]
        .split(|c: char| !(c == '_' || c.is_ascii_alphanumeric()))
        .next()
        .map(str::to_owned)
}

fn render(objects: &[Object], set: TableSet) -> Result<Vec<String>, DbErr> {
    let mut out = Vec::new();
    let mut foreign_keys = Vec::new();
    for object in objects {
        match object {
            Object::Table(table) => {
                let sql = table.to_string(PostgresQueryBuilder);
                let name = target_table(&sql).expect("table name");
                // SQLite has one floating-point storage class. sqlx on
                // PostgreSQL does not: assistant::Model reads these as f32.
                let sql = if name == "assistants" {
                    sql.replace("\"temperature\" double precision", "\"temperature\" real")
                        .replace("\"top_p\" double precision", "\"top_p\" real")
                } else {
                    sql
                };
                let (sql, keys) = table_without_foreign_keys(&sql);
                out.push(translate_checks(&sql)?);
                for key in keys {
                    if referenced_table(&key).is_none_or(|referenced| set.includes(&referenced)) {
                        foreign_keys.push((name.clone(), key));
                    }
                }
            }
            Object::Index(index) => out.push(index.to_string(PostgresQueryBuilder)),
            Object::Sqlite(sql) if sql.contains("trg_messages_count_insert") => {
                out.push(
                    "CREATE FUNCTION trg_messages_count_insert() RETURNS trigger AS $$ BEGIN
UPDATE conversations SET message_count = message_count + 1, updated_at = NEW.created_at WHERE id = NEW.conversation_id;
RETURN NULL; END $$ LANGUAGE plpgsql"
                        .into(),
                );
                out.push(
                    "CREATE TRIGGER trg_messages_count_insert AFTER INSERT ON messages FOR EACH ROW EXECUTE FUNCTION trg_messages_count_insert()"
                        .into(),
                );
            }
            Object::Sqlite(sql) if sql.contains("trg_messages_count_delete") => {
                out.push(
                    "CREATE FUNCTION trg_messages_count_delete() RETURNS trigger AS $$ BEGIN
UPDATE conversations SET message_count = message_count - 1 WHERE id = OLD.conversation_id;
RETURN NULL; END $$ LANGUAGE plpgsql"
                        .into(),
                );
                out.push(
                    "CREATE TRIGGER trg_messages_count_delete AFTER DELETE ON messages FOR EACH ROW EXECUTE FUNCTION trg_messages_count_delete()"
                        .into(),
                );
            }
            Object::Sqlite(sql) if sql.contains("trg_messages_sort_order") => {
                out.push(
                    "CREATE FUNCTION trg_messages_sort_order() RETURNS trigger AS $$ BEGIN
IF NEW.sort_order = 0 THEN
UPDATE messages SET sort_order = (SELECT COALESCE(MAX(sort_order), 0) + 1 FROM messages WHERE conversation_id = NEW.conversation_id) WHERE id = NEW.id;
END IF; RETURN NULL; END $$ LANGUAGE plpgsql"
                        .into(),
                );
                out.push(
                    "CREATE TRIGGER trg_messages_sort_order AFTER INSERT ON messages FOR EACH ROW EXECUTE FUNCTION trg_messages_sort_order()"
                        .into(),
                );
            }
            Object::Sqlite(sql) => {
                let Some(table) = append_only_table(sql) else {
                    return Err(DbErr::Migration(format!(
                        "no PostgreSQL rendering for SQLite object: {sql}"
                    )));
                };
                out.push(format!(
                    "CREATE FUNCTION trg_{table}_append_only() RETURNS trigger AS $$ BEGIN
RAISE EXCEPTION '{table} is append-only'; END $$ LANGUAGE plpgsql"
                ));
                out.push(format!(
                    "CREATE TRIGGER trg_{table}_append_only BEFORE UPDATE ON {table} FOR EACH ROW EXECUTE FUNCTION trg_{table}_append_only()"
                ));
            }
        }
    }
    for (table, key) in foreign_keys {
        // Deleting a subtree leaves head_message_id dangling until ON DELETE
        // SET NULL runs. PostgreSQL otherwise validates it on the message
        // count trigger's update of the same conversation row.
        let deferred = table == "conversations" && key.starts_with("FOREIGN KEY (\"head_message_id\")");
        out.push(format!(
            "ALTER TABLE \"{table}\" ADD {key}{}",
            if deferred { " DEFERRABLE INITIALLY DEFERRED" } else { "" }
        ));
    }
    Ok(filter(out, set))
}

/// The table an append-only guard trigger protects, when `sql` is exactly the
/// SQLite form those triggers are written in (`m0030`). Anything else is not
/// recognised, so an unfamiliar trigger still fails migration loudly.
fn append_only_table(sql: &str) -> Option<&str> {
    let rest = sql.strip_prefix("CREATE TRIGGER trg_")?;
    let (table, tail) = rest.split_once("_append_only BEFORE UPDATE ON ")?;
    let body = format!("{table} BEGIN SELECT RAISE(ABORT, '{table} is append-only'); END");
    (tail == body).then_some(table)
}

fn raw(statements: Vec<String>, set: TableSet) -> Vec<String> {
    filter(statements, set)
}

pub(super) fn statements(name: &str, set: TableSet) -> Result<Vec<String>, DbErr> {
    let statements = match name {
        BASELINE_NAME => {
            let mut all = JSON_HELPERS.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
            all.extend(render(&m0001_baseline::objects(), set)?);
            all
        }
        "m0002_skill_keys" => raw(
            // The baseline already has idx_skills_llm_name. SQLite recreates
            // it only because rebuilding the table drops the old one.
            vec![
                // Same rule as SLUG_CHECK: 1–64 characters, lowercase ASCII
                // letters, digits and inner hyphens. The bound is inclusive, so
                // the optional middle run is 0–62 long.
                "ALTER TABLE skills ADD CONSTRAINT skills_dir_name_slug CHECK (\
                 length(dir_name) BETWEEN 1 AND 64 \
                 AND dir_name ~ '^[a-z0-9]([a-z0-9-]{0,62}[a-z0-9])?$')"
                    .into(),
            ],
            set,
        ),
        "m0003_background_tasks" => render(&m0003_background_tasks::objects(), set)?,
        // This is a one-time repair of pre-migration-4 sticker JSON. No
        // PostgreSQL database can contain rows from that SQLite-only era.
        "m0004_frozen_stickers" => Vec::new(),
        "m0005_board_tasks" => render(&m0005_board_tasks::objects(), set)?,
        "m0006_local_inference_backend" => raw(m0006_local_inference_backend::sqlite_statements(), set),
        "m0007_compact_keep_recent_tokens" => raw(m0007_compact_keep_recent_tokens::sqlite_statements(), set),
        "m0008_mcp_disabled_tools" => raw(m0008_mcp_disabled_tools::sqlite_statements(), set),
        "m0009_readable_mime_overrides" => raw(m0009_readable_mime_overrides::sqlite_statements(), set),
        "m0010_stream_timing" => raw(
            vec![
                "ALTER TABLE messages ADD COLUMN ttft_ms BIGINT".into(),
                "ALTER TABLE messages ADD COLUMN generation_ms BIGINT".into(),
            ],
            set,
        ),
        "m0011_custom_tool_execution" => raw(m0011_custom_tool_execution::sqlite_statements(), set),
        "m0012_many_to_many_models" => raw(m0012_many_to_many_models::sqlite_statements(), set),
        "m0013_media_generations" => render(&m0013_media_generations::objects(), set)?,
        "m0014_emoji_embeddings" => render(&m0014_emoji_embeddings::objects(), set)?,
        "m0015_cache_ttl_and_lifecycle" => raw(m0015_cache_ttl_and_lifecycle::sqlite_statements(), set),
        "m0016_generalize_channel_sources" => raw(m0016_generalize_channel_sources::sqlite_statements(), set),
        "m0017_mcp_tool_policies" => raw(m0017_mcp_tool_policies::sqlite_statements(), set),
        "m0018_dream_memory" => raw(
            vec![
                "CREATE TABLE dream_watermarks (\
                 scope_type TEXT NOT NULL, scope_id TEXT NOT NULL, last_dream_at BIGINT, last_message_id TEXT, \
                 turns_since_dream INTEGER NOT NULL DEFAULT 0, updated_at BIGINT NOT NULL, \
                 PRIMARY KEY (scope_type, scope_id))"
                    .into(),
                "CREATE TABLE dream_runs (\
                 id TEXT PRIMARY KEY NOT NULL, scope_type TEXT NOT NULL, scope_id TEXT NOT NULL, \
                 status TEXT NOT NULL CHECK (status IN ('running', 'done', 'failed', 'skipped')), \
                 \"trigger\" TEXT NOT NULL CHECK (\"trigger\" IN ('auto', 'manual')), model_id TEXT, \
                 started_at BIGINT NOT NULL, finished_at BIGINT, turns_reviewed INTEGER NOT NULL DEFAULT 0, \
                 memories_created INTEGER NOT NULL DEFAULT 0, memories_updated INTEGER NOT NULL DEFAULT 0, \
                 memories_pruned INTEGER NOT NULL DEFAULT 0, proposals_created INTEGER NOT NULL DEFAULT 0, \
                 pruned_memory_ids_json TEXT, summary TEXT, error TEXT)"
                    .into(),
                "CREATE INDEX idx_dream_runs_scope_started ON dream_runs (scope_type, scope_id, started_at DESC)"
                    .into(),
                "CREATE INDEX idx_dream_runs_started ON dream_runs (started_at DESC)".into(),
            ],
            set,
        ),
        "m0019_turn_sequence" => raw(
            vec![
                // BIGINT matches turn::Model.seq. There is no rowid backfill:
                // supported PostgreSQL databases begin with this migration.
                "ALTER TABLE turns ADD COLUMN seq BIGINT NOT NULL DEFAULT 0".into(),
                "CREATE INDEX idx_turns_seq ON turns (seq)".into(),
            ],
            set,
        ),
        "m0020_drop_tool_presets" => raw(vec!["ALTER TABLE assistants DROP COLUMN tool_preset_id".into()], set),
        "m0021_drop_tool_categories" => raw(vec!["ALTER TABLE custom_tools DROP COLUMN category_id".into()], set),
        "m0022_remote_agent_sessions" => render(&m0022_remote_agent_sessions::objects(), set)?,
        "m0023_acp_agents" => {
            let mut out = render(&super::m0023_acp_agents::objects(), set)?;
            let mut stmts = vec![
                "INSERT INTO acp_agents (id, name, builtin_kind, command, args_json, env_json, registry_id, enabled, is_default, sort_order, created_at, updated_at) \
                 VALUES ('claude_code', 'Claude Code', 'claude_code', 'npx', '[\"-y\",\"@agentclientprotocol/claude-agent-acp@0.84.0\"]', '{}', NULL, 1, 1, 0, 0, 0) \
                 ON CONFLICT (id) DO NOTHING"
                    .into(),
                "INSERT INTO acp_agents (id, name, builtin_kind, command, args_json, env_json, registry_id, enabled, is_default, sort_order, created_at, updated_at) \
                 VALUES ('antigravity', 'Antigravity', 'antigravity', 'agy', '[\"acp\",\"--process-per-session\"]', '{}', NULL, 1, 0, 1, 0, 0) \
                 ON CONFLICT (id) DO NOTHING"
                    .into(),
                "DELETE FROM preferences WHERE key IN ('acp.command', 'acp.args')".into(),
                "ALTER TABLE acp_sessions ADD COLUMN agent_id TEXT NOT NULL DEFAULT 'claude_code' REFERENCES acp_agents(id) ON DELETE RESTRICT".into(),
            ];
            if set.includes("acp_sessions") {
                stmts.push("DROP INDEX IF EXISTS idx_acp_sessions_session".into());
            }
            stmts.extend([
                "CREATE UNIQUE INDEX idx_acp_sessions_agent_session ON acp_sessions (agent_id, acp_session_id)".into(),
                "CREATE INDEX idx_acp_sessions_agent ON acp_sessions (agent_id)".into(),
                "ALTER TABLE board_tasks ADD COLUMN acp_agent_id TEXT REFERENCES acp_agents(id) ON DELETE SET NULL".into(),
                "ALTER TABLE board_tasks DROP CONSTRAINT IF EXISTS board_tasks_agent_kind_check".into(),
                "UPDATE board_tasks SET agent_kind = 'acp', acp_agent_id = 'claude_code' WHERE agent_kind = 'claude_code'".into(),
                "ALTER TABLE board_tasks ADD CONSTRAINT board_tasks_agent_kind_check CHECK (agent_kind IN ('native', 'acp'))".into(),
                "ALTER TABLE background_tasks DROP CONSTRAINT IF EXISTS background_tasks_runner_check".into(),
                "UPDATE background_tasks SET runner = 'acp' WHERE runner = 'claude_code'".into(),
                "ALTER TABLE background_tasks ADD CONSTRAINT background_tasks_runner_check CHECK (runner IN ('native', 'acp'))".into(),
                "UPDATE conversations SET agent_kind = 'acp' WHERE agent_kind = 'claude_code'".into(),
                "UPDATE turns SET origin = 'acp' WHERE origin = 'claude_code'".into(),
                "UPDATE audit_messages SET turn_origin = 'acp' WHERE turn_origin = 'claude_code'".into(),
            ]);
            out.extend(raw(stmts, set));
            out
        }
        "m0024_board_task_reviews" => render(&m0024_board_task_reviews::objects(), set)?,
        "m0025_board_task_attach" => raw(
            vec![
                "ALTER TABLE board_tasks ADD COLUMN attached_notified_at BIGINT".into(),
                "ALTER TABLE board_tasks DROP CONSTRAINT IF EXISTS board_tasks_source_check".into(),
                "ALTER TABLE board_tasks ADD CONSTRAINT board_tasks_source_check CHECK (source IN ('local', 'attached'))"
                    .into(),
            ],
            set,
        ),
        "m0026_clear_remote_agent_message_source" => raw(
            vec!["UPDATE messages SET source = NULL WHERE source = 'remote_agent'".into()],
            set,
        ),
        "m0027_fix_remote_agent_tool_calls" => raw(
            vec![
                "UPDATE messages \
                 SET tool_calls = ( \
                     SELECT jsonb_agg( \
                         jsonb_build_object( \
                             'id', elem->>'id', \
                             'type', 'function', \
                             'function', jsonb_build_object( \
                                 'name', elem->>'name', \
                                 'arguments', COALESCE(elem->>'arguments', '') \
                             ) \
                         ) \
                     )::text \
                     FROM jsonb_array_elements(messages.tool_calls::jsonb) AS elem \
                 ) \
                 WHERE role = 'assistant' \
                   AND schema_version >= 2 \
                   AND tool_calls IS NOT NULL \
                   AND tool_calls LIKE '[%' \
                   AND EXISTS ( \
                       SELECT 1 FROM jsonb_array_elements(messages.tool_calls::jsonb) AS elem \
                       WHERE NOT (elem ? 'function') AND (elem ? 'name') \
                   )"
                .into(),
            ],
            set,
        ),
        "m0028_model_profile_pricing_source" => raw(
            vec![
                "ALTER TABLE model_profiles ADD COLUMN pricing_source TEXT CHECK (pricing_source IN ('manual', 'models_dev'))"
                    .into(),
            ],
            set,
        ),
        "m0030_conversation_tools" => render(&m0030_conversation_tools::objects(), set)?,
        "m0029_model_profile_derived_capabilities" => raw(
            vec![
                "ALTER TABLE model_profiles ADD COLUMN derived_capabilities TEXT".into(),
                "ALTER TABLE model_profiles ADD COLUMN capability_source TEXT CHECK (capability_source IN ('manual', 'models_dev'))"
                    .into(),
            ],
            set,
        ),
        "m0031_board_review_provider" => raw(
            vec![
                "ALTER TABLE board_review_configs ADD COLUMN pair_provider_id TEXT REFERENCES providers(id) ON DELETE SET NULL"
                    .into(),
                "ALTER TABLE board_review_configs ADD COLUMN final_provider_id TEXT REFERENCES providers(id) ON DELETE SET NULL"
                    .into(),
                "ALTER TABLE board_task_reviews ADD COLUMN provider_id TEXT REFERENCES providers(id) ON DELETE SET NULL"
                    .into(),
            ],
            set,
        ),
        "m0032_foreign_key_and_hot_path_indexes" => render(&m0032_foreign_key_and_hot_path_indexes::objects(), set)?,
        other => return Err(DbErr::Migration(format!("unknown PostgreSQL migration {other}"))),
    };
    Ok(statements)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_baseline_check_has_a_postgres_rendering() {
        let statements = render(&m0001_baseline::objects(), TableSet::All).unwrap();
        let checks = statements.iter().map(|sql| sql.matches("CHECK").count()).sum::<usize>();
        assert_eq!(checks, 75);
        for sql in statements {
            let validation = sql
                .replace("meridian_json_valid(", "json_ok(")
                .replace("meridian_json_type(", "json_kind(");
            for token in ["GLOB", "json_valid(", "json_type(", "typeof(", "instr(", "substr("] {
                assert!(!validation.contains(token), "{token} survived in {sql}");
            }
        }
    }

    #[test]
    fn the_tool_ledger_guards_render_as_plpgsql_triggers() {
        let stmts = statements("m0030_conversation_tools", TableSet::Server).unwrap();
        for table in ["conversation_tool_sets", "conversation_tools"] {
            assert!(
                stmts.iter().any(|sql| sql
                    == &format!(
                        "CREATE TRIGGER trg_{table}_append_only BEFORE UPDATE ON {table} FOR EACH ROW EXECUTE FUNCTION trg_{table}_append_only()"
                    )),
                "no append-only trigger for {table}: {stmts:#?}"
            );
        }
        assert_eq!(
            append_only_table("CREATE TRIGGER trg_x_append_only BEFORE UPDATE ON x BEGIN SELECT 1; END"),
            None
        );
    }

    #[test]
    fn server_filter_drops_cold_channel_tables() {
        let statements = render(&m0001_baseline::objects(), TableSet::Server).unwrap();
        assert!(!statements.iter().any(|sql| sql.contains("CREATE TABLE \"emojis\"")));
        assert!(statements.iter().any(|sql| sql.contains("CREATE TABLE \"messages\"")));
    }

    #[test]
    fn server_filter_drops_desktop_only_acp_agent_ddl_and_seed_inserts() {
        let stmts = statements("m0023_acp_agents", TableSet::Server).unwrap();
        assert!(
            !stmts.iter().any(|sql| sql.contains("acp_agents")
                || sql.contains("acp_sessions")
                || sql.contains("board_tasks")
                || sql.contains("background_tasks")),
            "desktop-only ACP tables leaked into TableSet::Server: {stmts:#?}"
        );
        assert!(stmts.iter().any(|sql| sql.contains("UPDATE conversations")));
    }

    /// PostgreSQL receives a live schema and alters it in place. The SQLite
    /// chain rebuilds tables in m0002, and `raw()` passes later migrations'
    /// statements through untouched, so the whole rendered chain is checked,
    /// not only the literal statements in this file.
    #[test]
    fn no_postgres_migration_rebuilds_a_table() {
        let rebuild = regex::Regex::new(
            r"(?i)\b(?:DROP\s+TABLE|RENAME\s+TO|INSERT\s+INTO\b[^;]*?\bSELECT|CREATE\s+TABLE\b[^;]*?\bAS\s+(?:SELECT|WITH))\b",
        )
        .unwrap();
        for name in super::super::pg::MIGRATION_NAMES {
            for sql in statements(name, TableSet::All).unwrap() {
                assert!(!rebuild.is_match(&sql), "{name} rebuilds a table on PostgreSQL:\n{sql}");
            }
        }
    }
}
