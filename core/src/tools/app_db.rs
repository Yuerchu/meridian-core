use async_trait::async_trait;
use serde_json::{Value, json};

use super::{Permission, Tool, ToolContext};
use crate::db::sql::{DiagnosticTable, diagnostic_read_query, diagnostic_write_statement};
use crate::util::take_bytes_at_char_boundary;

pub const INSPECT_APP_DB_TOOL: &str = "inspect_app_db";
pub const MUTATE_APP_DB_TOOL: &str = "mutate_app_db";

const DEFAULT_ROW_LIMIT: usize = 50;
const MAX_ROW_LIMIT: usize = 200;
const MAX_OUTPUT_BYTES: usize = 16 * 1024;
const MAX_CELL_CHARS: usize = 400;

/// Strict allowlist of read-only SQLite/SQLCipher PRAGMAs permitted through
/// `inspect_app_db(action="query")`. Anything involving keys, export, schema
/// mutation, or engine configuration is excluded.
const ALLOWED_READ_PRAGMAS: &[&str] = &[
    "table_info",
    "table_xinfo",
    "table_list",
    "index_list",
    "index_info",
    "index_xinfo",
    "foreign_key_list",
    "foreign_key_check",
    "integrity_check",
    "quick_check",
    "compile_options",
    "user_version",
    "schema_version",
    "page_count",
    "page_size",
    "freelist_count",
    "journal_mode",
    "synchronous",
    "foreign_keys",
    "cipher_version",
    "cipher_provider",
    "cipher_provider_version",
    "cipher_page_size",
    "cipher_kdf_iter",
    "cipher_hmac_algorithm",
    "cipher_kdf_algorithm",
    "database_list",
];

/// SQL functions that can write files, export decrypted copies, or load native
/// extensions even when invoked inside a `SELECT` expression.
const FORBIDDEN_FUNCTIONS: &[&str] = &["SQLCIPHER_EXPORT", "LOAD_EXTENSION"];

/// Read-only in-process diagnostics against Meridian's own application database
/// (works seamlessly when `meridian.db` is SQLCipher-encrypted, without ever
/// exposing database keys to the model or external processes).
pub struct InspectAppDbTool;

/// Transactional DML repair against Meridian's own application database.
/// Always requires explicit interactive human approval (bypassing `auto_review`
/// and denied in unattended contexts).
pub struct MutateAppDbTool;

#[derive(Debug, Clone, PartialEq, Eq)]
enum SqlToken {
    Word { raw: String, upper: String },
    QuotedIdent(String),
    StringLit,
    LParen,
    RParen,
    Comma,
    Semicolon,
    Equals,
    Dot,
    Other(char),
}

fn tokenize_sql(sql: &str) -> Result<Vec<SqlToken>, String> {
    let bytes = sql.as_bytes();
    let mut i = 0usize;
    let mut tokens = Vec::new();

    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // Line comment: -- ... \n
        if b == b'-' && i + 1 < bytes.len() && bytes[i + 1] == b'-' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Block comment: /* ... */
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            let mut closed = false;
            while i + 1 < bytes.len() {
                if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    i += 2;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                return Err("SQL contains an unterminated block comment.".into());
            }
            continue;
        }
        // Single-quoted string literal
        if b == b'\'' {
            i += 1;
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i] == b'\'' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                return Err("SQL contains an unterminated string literal.".into());
            }
            tokens.push(SqlToken::StringLit);
            continue;
        }
        // Double-quoted identifier
        if b == b'"' {
            i += 1;
            let start = i;
            let mut closed = false;
            let mut ident = String::new();
            while i < bytes.len() {
                if bytes[i] == b'"' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                        ident.push('"');
                        i += 2;
                        continue;
                    }
                    i += 1;
                    closed = true;
                    break;
                }
                let ch = sql[i..].chars().next().unwrap();
                ident.push(ch);
                i += ch.len_utf8();
            }
            if !closed {
                let _ = start;
                return Err("SQL contains an unterminated quoted identifier.".into());
            }
            tokens.push(SqlToken::QuotedIdent(ident));
            continue;
        }
        // Backtick-quoted identifier
        if b == b'`' {
            i += 1;
            let mut closed = false;
            let mut ident = String::new();
            while i < bytes.len() {
                if bytes[i] == b'`' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'`' {
                        ident.push('`');
                        i += 2;
                        continue;
                    }
                    i += 1;
                    closed = true;
                    break;
                }
                let ch = sql[i..].chars().next().unwrap();
                ident.push(ch);
                i += ch.len_utf8();
            }
            if !closed {
                return Err("SQL contains an unterminated backtick identifier.".into());
            }
            tokens.push(SqlToken::QuotedIdent(ident));
            continue;
        }
        // Bracket-quoted identifier [name]
        if b == b'[' {
            i += 1;
            let mut closed = false;
            let mut ident = String::new();
            while i < bytes.len() {
                if bytes[i] == b']' {
                    i += 1;
                    closed = true;
                    break;
                }
                let ch = sql[i..].chars().next().unwrap();
                ident.push(ch);
                i += ch.len_utf8();
            }
            if !closed {
                return Err("SQL contains an unterminated bracket identifier.".into());
            }
            tokens.push(SqlToken::QuotedIdent(ident));
            continue;
        }
        // Word / keyword / identifier
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let raw = sql[start..i].to_string();
            let upper = raw.to_ascii_uppercase();
            tokens.push(SqlToken::Word { raw, upper });
            continue;
        }
        // Numeric literal (consume cleanly as Other('0') so it doesn't interfere)
        if b.is_ascii_digit() {
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'.') {
                i += 1;
            }
            tokens.push(SqlToken::Other('0'));
            continue;
        }
        // Punctuation
        let ch = sql[i..].chars().next().unwrap();
        i += ch.len_utf8();
        match ch {
            '(' => tokens.push(SqlToken::LParen),
            ')' => tokens.push(SqlToken::RParen),
            ',' => tokens.push(SqlToken::Comma),
            ';' => tokens.push(SqlToken::Semicolon),
            '=' => tokens.push(SqlToken::Equals),
            '.' => tokens.push(SqlToken::Dot),
            other => tokens.push(SqlToken::Other(other)),
        }
    }

    Ok(tokens)
}

fn word_upper(tok: Option<&SqlToken>) -> Option<&str> {
    match tok {
        Some(SqlToken::Word { upper, .. }) => Some(upper.as_str()),
        _ => None,
    }
}

fn ident_name(tok: Option<&SqlToken>) -> Option<&str> {
    match tok {
        Some(SqlToken::Word { raw, .. }) => Some(raw.as_str()),
        Some(SqlToken::QuotedIdent(name)) => Some(name.as_str()),
        _ => None,
    }
}

/// Strip a single optional trailing semicolon and reject multi-statement batches.
fn ensure_single_statement(tokens: &[SqlToken]) -> Result<&[SqlToken], String> {
    let mut end = tokens.len();
    while end > 0 && matches!(tokens[end - 1], SqlToken::Semicolon) {
        end -= 1;
    }
    let slice = &tokens[..end];
    if slice.is_empty() {
        return Err("SQL statement must not be empty.".into());
    }
    if slice.iter().any(|t| matches!(t, SqlToken::Semicolon)) {
        return Err(
            "Only a single SQL statement is allowed per call (multiple statements separated by ';' are rejected)."
                .into(),
        );
    }
    for tok in slice {
        if let SqlToken::Word { upper, .. } = tok
            && FORBIDDEN_FUNCTIONS.contains(&upper.as_str())
        {
            return Err(format!("SQL function `{upper}` is forbidden in diagnostic queries."));
        }
    }
    Ok(slice)
}

/// Skip a balanced `(...)` group starting at `tokens[idx] == LParen`.
/// Returns the index immediately after the matching `RParen`.
fn skip_parens(tokens: &[SqlToken], start: usize) -> Result<usize, String> {
    if !matches!(tokens.get(start), Some(SqlToken::LParen)) {
        return Err("Expected '(' in SQL expression.".into());
    }
    let mut depth = 0usize;
    let mut i = start;
    while i < tokens.len() {
        match tokens[i] {
            SqlToken::LParen => depth += 1,
            SqlToken::RParen => {
                depth -= 1;
                if depth == 0 {
                    return Ok(i + 1);
                }
            }
            _ => {}
        }
        i += 1;
    }
    Err("SQL contains unbalanced parentheses.".into())
}

/// Walk past `WITH [RECURSIVE] cte1 [(cols)] AS [NOT] [MATERIALIZED] (...) [, ...]`
/// and return the index of the main statement verb token.
fn main_verb_after_with(tokens: &[SqlToken], start: usize) -> Result<usize, String> {
    let mut i = start + 1; // past WITH
    if word_upper(tokens.get(i)) == Some("RECURSIVE") {
        i += 1;
    }
    loop {
        if ident_name(tokens.get(i)).is_none() {
            return Err("Malformed WITH clause: expected CTE name.".into());
        }
        i += 1;
        // Optional CTE column list: cte(a, b)
        if matches!(tokens.get(i), Some(SqlToken::LParen)) {
            i = skip_parens(tokens, i)?;
        }
        if word_upper(tokens.get(i)) != Some("AS") {
            return Err("Malformed WITH clause: expected AS after CTE name.".into());
        }
        i += 1;
        if word_upper(tokens.get(i)) == Some("NOT") {
            i += 1;
        }
        if word_upper(tokens.get(i)) == Some("MATERIALIZED") {
            i += 1;
        }
        i = skip_parens(tokens, i)?;
        if matches!(tokens.get(i), Some(SqlToken::Comma)) {
            i += 1;
            continue;
        }
        if i >= tokens.len() {
            return Err("Malformed WITH clause: missing main statement after CTEs.".into());
        }
        return Ok(i);
    }
}

/// Validates a read-only diagnostic SQL statement for `inspect_app_db`.
pub(crate) fn validate_read_sql(sql: &str) -> Result<String, String> {
    let tokens = tokenize_sql(sql)?;
    let slice = ensure_single_statement(&tokens)?;
    validate_read_tokens(slice)?;
    Ok(sql.trim().trim_end_matches(';').trim().to_string())
}

fn validate_read_tokens(slice: &[SqlToken]) -> Result<(), String> {
    let Some(first) = word_upper(slice.first()) else {
        return Err("Read-only query must start with SELECT, WITH, EXPLAIN, or an allowlisted PRAGMA.".into());
    };

    match first {
        "SELECT" | "VALUES" => Ok(()),
        "WITH" => {
            let verb_idx = main_verb_after_with(slice, 0)?;
            match word_upper(slice.get(verb_idx)) {
                Some("SELECT" | "VALUES") => Ok(()),
                other => Err(format!(
                    "WITH clause in `inspect_app_db` must end with SELECT, got `{}`.",
                    other.unwrap_or("<non-keyword>")
                )),
            }
        }
        "EXPLAIN" => {
            let mut inner = 1usize;
            if word_upper(slice.get(inner)) == Some("QUERY") && word_upper(slice.get(inner + 1)) == Some("PLAN") {
                inner += 2;
            }
            let rest = slice.get(inner..).unwrap_or(&[]);
            if rest.is_empty() {
                return Err("EXPLAIN must wrap a read-only SELECT statement.".into());
            }
            match word_upper(rest.first()) {
                Some("SELECT" | "WITH" | "VALUES") => validate_read_tokens(rest),
                other => Err(format!(
                    "EXPLAIN in `inspect_app_db` only supports SELECT/WITH queries, got `{}`.",
                    other.unwrap_or("<non-keyword>")
                )),
            }
        }
        "PRAGMA" => validate_read_pragma(&slice[1..]),
        other => Err(format!(
            "`inspect_app_db` only allows read-only queries (SELECT, WITH ... SELECT, EXPLAIN, or allowlisted read-only PRAGMA), got `{other}`."
        )),
    }
}

fn validate_read_pragma(rest: &[SqlToken]) -> Result<(), String> {
    if rest.is_empty() {
        return Err("PRAGMA statement is missing a pragma name.".into());
    }
    if rest.iter().any(|t| matches!(t, SqlToken::Equals)) {
        return Err("Assigning PRAGMA values with '=' is forbidden in `inspect_app_db`.".into());
    }

    let (pragma_name, after_name) = if matches!(rest.get(1), Some(SqlToken::Dot)) {
        let schema = ident_name(rest.first()).ok_or("Malformed schema-qualified PRAGMA.")?;
        if !schema.eq_ignore_ascii_case("main") {
            return Err(format!(
                "PRAGMA schema `{schema}` is not allowed; only `main` is permitted."
            ));
        }
        let name = ident_name(rest.get(2)).ok_or("Missing PRAGMA name after schema prefix.")?;
        (name, 3usize)
    } else {
        let name = ident_name(rest.first()).ok_or("Malformed PRAGMA name.")?;
        (name, 1usize)
    };

    let lower = pragma_name.to_ascii_lowercase();
    if !ALLOWED_READ_PRAGMAS.contains(&lower.as_str()) {
        return Err(format!(
            "PRAGMA `{pragma_name}` is not in the read-only diagnostic allowlist."
        ));
    }

    // Permit either bare `PRAGMA foo` or `PRAGMA foo(arg)` (e.g. `table_info(conversations)`),
    // rejecting any other syntax (such as setting values without `=`).
    if after_name == rest.len() {
        return Ok(());
    }
    if matches!(rest.get(after_name), Some(SqlToken::LParen)) {
        let after_paren = skip_parens(rest, after_name)?;
        if after_paren == rest.len() {
            // Only allow argumented form for metadata-inspection pragmas that take a table/index name.
            const ARG_PRAGMAS: &[&str] = &[
                "table_info",
                "table_xinfo",
                "index_list",
                "index_info",
                "index_xinfo",
                "foreign_key_list",
                "foreign_key_check",
            ];
            if ARG_PRAGMAS.contains(&lower.as_str()) {
                return Ok(());
            }
            return Err(format!(
                "PRAGMA `{pragma_name}` must be called without arguments in `inspect_app_db`."
            ));
        }
    }

    Err(format!("Unsupported PRAGMA syntax for `{pragma_name}`."))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ValidatedWrite {
    pub sql: String,
    pub operation: &'static str,
    pub target_table: String,
}

/// Validates a single transactional DML repair statement for `mutate_app_db`.
pub(crate) fn validate_write_sql(sql: &str) -> Result<ValidatedWrite, String> {
    let tokens = tokenize_sql(sql)?;
    let slice = ensure_single_statement(&tokens)?;

    let verb_idx = match word_upper(slice.first()) {
        Some("WITH") => main_verb_after_with(slice, 0)?,
        Some(_) => 0,
        None => {
            return Err("`mutate_app_db` requires a single INSERT, UPDATE, or DELETE statement.".into());
        }
    };

    // Reject transaction-control, DDL, ATTACH/DETACH, PRAGMA anywhere at depth 0.
    let mut depth = 0usize;
    let mut has_top_level_where = false;
    for (idx, tok) in slice.iter().enumerate() {
        match tok {
            SqlToken::LParen => depth += 1,
            SqlToken::RParen => depth = depth.saturating_sub(1),
            SqlToken::Word { upper, .. } if depth == 0 => {
                if matches!(
                    upper.as_str(),
                    "ATTACH"
                        | "DETACH"
                        | "PRAGMA"
                        | "DROP"
                        | "ALTER"
                        | "CREATE"
                        | "VACUUM"
                        | "REINDEX"
                        | "BEGIN"
                        | "COMMIT"
                        | "ROLLBACK"
                        | "SAVEPOINT"
                        | "RELEASE"
                ) {
                    return Err(format!(
                        "Keyword `{upper}` is forbidden in `mutate_app_db`; only transactional INSERT, UPDATE, and DELETE are allowed."
                    ));
                }
                if idx > verb_idx && upper == "WHERE" {
                    has_top_level_where = true;
                }
            }
            _ => {}
        }
    }

    let verb = word_upper(slice.get(verb_idx)).ok_or("Missing DML verb.")?;
    let (operation, target_table) = match verb {
        "INSERT" => ("INSERT", parse_insert_target(slice, verb_idx)?),
        "UPDATE" => {
            if !has_top_level_where {
                return Err(
                    "UPDATE in `mutate_app_db` must include a WHERE clause (add `WHERE 1=1` explicitly if you truly intend to update every row)."
                        .into(),
                );
            }
            ("UPDATE", parse_update_target(slice, verb_idx)?)
        }
        "DELETE" => {
            if !has_top_level_where {
                return Err(
                    "DELETE in `mutate_app_db` must include a WHERE clause (add `WHERE 1=1` explicitly if you truly intend to delete every row)."
                        .into(),
                );
            }
            ("DELETE", parse_delete_target(slice, verb_idx)?)
        }
        other => {
            return Err(format!(
                "`mutate_app_db` only allows INSERT, UPDATE, or DELETE statements, got `{other}`."
            ));
        }
    };

    if target_table.eq_ignore_ascii_case("seaql_migrations") || target_table.to_ascii_lowercase().starts_with("sqlite_")
    {
        return Err(format!(
            "Refusing to modify protected system/migration table `{target_table}`."
        ));
    }

    Ok(ValidatedWrite {
        sql: sql.trim().trim_end_matches(';').trim().to_string(),
        operation,
        target_table,
    })
}

fn parse_optional_schema_table(slice: &[SqlToken], idx: usize) -> Result<String, String> {
    let first = ident_name(slice.get(idx)).ok_or("Could not identify target table name in DML statement.")?;
    if matches!(slice.get(idx + 1), Some(SqlToken::Dot)) {
        if !first.eq_ignore_ascii_case("main") {
            return Err(format!(
                "Schema `{first}` is not allowed; only the `main` application database may be modified."
            ));
        }
        let table = ident_name(slice.get(idx + 2)).ok_or("Missing table name after `main.`.")?;
        Ok(table.to_string())
    } else {
        Ok(first.to_string())
    }
}

fn parse_insert_target(slice: &[SqlToken], verb_idx: usize) -> Result<String, String> {
    let mut i = verb_idx + 1;
    // INSERT [OR ABORT|FAIL|IGNORE|REPLACE|ROLLBACK] INTO <table>
    if word_upper(slice.get(i)) == Some("OR") {
        i += 2;
    }
    if word_upper(slice.get(i)) != Some("INTO") {
        return Err("Malformed INSERT statement: expected INTO.".into());
    }
    parse_optional_schema_table(slice, i + 1)
}

fn parse_update_target(slice: &[SqlToken], verb_idx: usize) -> Result<String, String> {
    let mut i = verb_idx + 1;
    // UPDATE [OR ABORT|FAIL|IGNORE|REPLACE|ROLLBACK] <table>
    if word_upper(slice.get(i)) == Some("OR") {
        i += 2;
    }
    parse_optional_schema_table(slice, i)
}

fn parse_delete_target(slice: &[SqlToken], verb_idx: usize) -> Result<String, String> {
    let i = verb_idx + 1;
    if word_upper(slice.get(i)) != Some("FROM") {
        return Err("Malformed DELETE statement: expected FROM.".into());
    }
    parse_optional_schema_table(slice, i + 1)
}

fn validate_identifier(name: &str) -> Result<&str, String> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.len() > 128 {
        return Err("`table` must be a non-empty identifier (<= 128 chars).".into());
    }
    if !trimmed.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return Err(format!("Invalid table identifier `{trimmed}`."));
    }
    Ok(trimmed)
}

fn format_diagnostic_table(table: &DiagnosticTable) -> String {
    let mut out = String::new();
    let shown = table.rows.len();
    out.push_str(&format!(
        "columns: {}\nrows: {}",
        serde_json::to_string(&table.columns).unwrap_or_else(|_| "[]".into()),
        shown
    ));
    if table.truncated_rows || table.truncated_bytes {
        let reason = if table.truncated_bytes {
            "output byte budget reached"
        } else {
            "row limit reached"
        };
        out.push_str(&format!(" (truncated from {}; {reason})", table.total_rows_seen));
    }
    out.push('\n');

    if table.rows.is_empty() {
        out.push_str("(0 rows)");
        return out;
    }

    for (idx, row) in table.rows.iter().enumerate() {
        let mut obj = serde_json::Map::with_capacity(table.columns.len());
        for (col, val) in table.columns.iter().zip(row.iter()) {
            obj.insert(col.clone(), val.clone());
        }
        let line = serde_json::to_string(&Value::Object(obj)).unwrap_or_else(|_| "{}".into());
        if out.len() + line.len() + 2 > MAX_OUTPUT_BYTES {
            out.push_str(&format!(
                "... [truncated after {idx} rows to stay within {} byte limit]",
                MAX_OUTPUT_BYTES
            ));
            break;
        }
        out.push_str(&line);
        out.push('\n');
    }

    take_bytes_at_char_boundary(out.trim_end(), MAX_OUTPUT_BYTES).to_string()
}

async fn run_schema_action(db: &crate::db::sea::cap::Db, table: Option<&str>) -> Result<String, String> {
    if let Some(raw_table) = table {
        let table_name = validate_identifier(raw_table)?;
        let ddl = diagnostic_read_query(
            db,
            &format!("SELECT type, name, sql FROM sqlite_master WHERE type = 'table' AND name = '{table_name}'"),
            5,
            MAX_OUTPUT_BYTES / 2,
            2000,
        )
        .await
        .map_err(|e| format!("Failed to inspect table `{table_name}`: {e}"))?;
        if ddl.rows.is_empty() {
            return Err(format!("Table `{table_name}` does not exist."));
        }
        let cols = diagnostic_read_query(
            db,
            &format!("PRAGMA table_info(\"{table_name}\")"),
            MAX_ROW_LIMIT,
            MAX_OUTPUT_BYTES / 2,
            MAX_CELL_CHARS,
        )
        .await
        .map_err(|e| format!("Failed to read columns for `{table_name}`: {e}"))?;
        let indexes = diagnostic_read_query(
            db,
            &format!("PRAGMA index_list(\"{table_name}\")"),
            MAX_ROW_LIMIT,
            MAX_OUTPUT_BYTES / 4,
            MAX_CELL_CHARS,
        )
        .await
        .map_err(|e| format!("Failed to read indexes for `{table_name}`: {e}"))?;
        let fks = diagnostic_read_query(
            db,
            &format!("PRAGMA foreign_key_list(\"{table_name}\")"),
            MAX_ROW_LIMIT,
            MAX_OUTPUT_BYTES / 4,
            MAX_CELL_CHARS,
        )
        .await
        .map_err(|e| format!("Failed to read foreign keys for `{table_name}`: {e}"))?;

        let summary = format!(
            "=== Table `{table_name}` ===\n\n[DDL]\n{}\n\n[Columns]\n{}\n\n[Indexes]\n{}\n\n[Foreign Keys]\n{}",
            format_diagnostic_table(&ddl),
            format_diagnostic_table(&cols),
            format_diagnostic_table(&indexes),
            format_diagnostic_table(&fks),
        );
        return Ok(take_bytes_at_char_boundary(&summary, MAX_OUTPUT_BYTES).to_string());
    }

    let objects = diagnostic_read_query(
        db,
        "SELECT type, name, tbl_name FROM sqlite_master WHERE name NOT LIKE 'sqlite_%' ORDER BY type, name",
        MAX_ROW_LIMIT,
        MAX_OUTPUT_BYTES / 2,
        MAX_CELL_CHARS,
    )
    .await
    .map_err(|e| format!("Failed to list schema objects: {e}"))?;

    let migrations = diagnostic_read_query(
        db,
        "SELECT version, applied_at FROM seaql_migrations ORDER BY version DESC LIMIT 10",
        10,
        2048,
        MAX_CELL_CHARS,
    )
    .await
    .ok();

    let mut out = format!("=== Schema Objects ===\n{}", format_diagnostic_table(&objects));
    if let Some(migs) = migrations {
        out.push_str(&format!(
            "\n\n=== Recent Migrations ===\n{}",
            format_diagnostic_table(&migs)
        ));
    }
    Ok(take_bytes_at_char_boundary(&out, MAX_OUTPUT_BYTES).to_string())
}

async fn run_integrity_action(db: &crate::db::sea::cap::Db) -> Result<String, String> {
    let pragmas = [
        ("integrity_check", "PRAGMA integrity_check"),
        ("cipher_version", "PRAGMA cipher_version"),
        ("journal_mode", "PRAGMA journal_mode"),
        ("foreign_keys", "PRAGMA foreign_keys"),
        ("page_count", "PRAGMA page_count"),
        ("page_size", "PRAGMA page_size"),
        ("freelist_count", "PRAGMA freelist_count"),
        ("user_version", "PRAGMA user_version"),
    ];
    let mut lines = vec!["=== Database Health & Integrity ===".to_string()];
    for (label, sql) in pragmas {
        match diagnostic_read_query(db, sql, 20, 4096, MAX_CELL_CHARS).await {
            Ok(table) => {
                if table.rows.is_empty() {
                    lines.push(format!("{label}: (none)"));
                } else if table.rows.len() == 1 && table.rows[0].len() == 1 {
                    lines.push(format!("{label}: {}", table.rows[0][0]));
                } else {
                    lines.push(format!("{label}:\n{}", format_diagnostic_table(&table)));
                }
            }
            Err(err) => {
                lines.push(format!("{label}: <error: {err}>"));
            }
        }
    }
    Ok(take_bytes_at_char_boundary(&lines.join("\n"), MAX_OUTPUT_BYTES).to_string())
}

#[async_trait]
impl Tool for InspectAppDbTool {
    fn spec(&self) -> crate::tools::spec::ToolSpec {
        crate::tools::spec::ToolSpec {
            effect: crate::tools::spec::Effect::Read,
            loop_handled: false,
            plan_mode: false,
            explore: false,
            reviewer: false,
            parallel: true,
        }
    }

    fn name(&self) -> &str {
        INSPECT_APP_DB_TOOL
    }

    fn description(&self) -> &str {
        "Inspect Meridian's own application database (read-only) for troubleshooting. Works even \
         when `meridian.db` is SQLCipher-encrypted — never try to open `meridian.db` with an \
         external `sqlite3` CLI. Supports `action='schema'` (list tables/migrations or inspect one \
         table), `action='integrity_check'` (PRAGMA integrity_check and SQLCipher/SQLite stats), \
         and `action='query'` (single read-only SELECT, WITH ... SELECT, EXPLAIN, or allowlisted \
         read-only PRAGMA). Output is capped in rows and bytes."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["schema", "integrity_check", "query"],
                    "description": "Diagnostic operation to run: 'schema' inspects tables and migrations, \
                                    'integrity_check' verifies database integrity and encryption status, \
                                    'query' executes a single read-only SQL statement."
                },
                "sql": {
                    "type": "string",
                    "description": "Required when action is 'query'. A single read-only SQL statement \
                                    (SELECT, WITH ... SELECT, EXPLAIN, or an allowlisted read-only PRAGMA)."
                },
                "table": {
                    "type": "string",
                    "description": "Optional table name when action is 'schema' to inspect its DDL, \
                                    columns, indexes, and foreign keys."
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": MAX_ROW_LIMIT,
                    "description": "Maximum rows to return for action='query'. Defaults to 50, capped at 200."
                }
            },
            "required": ["action"]
        })
    }

    fn default_permission(&self) -> Permission {
        Permission::Ask
    }

    async fn execute(&self, args: Value, context: &ToolContext) -> Result<String, String> {
        let Some(db) = context.db.as_ref() else {
            return Err("Application database is unavailable in this tool context.".into());
        };

        let action = args
            .get("action")
            .and_then(Value::as_str)
            .ok_or("`action` is required ('schema', 'integrity_check', or 'query').")?;

        match action {
            "schema" => {
                let table = args.get("table").and_then(Value::as_str);
                let result = run_schema_action(db, table).await?;
                tracing::info!(
                    action = "schema",
                    has_table_filter = table.is_some(),
                    output_bytes = result.len(),
                    "inspect_app_db executed"
                );
                Ok(result)
            }
            "integrity_check" => {
                let result = run_integrity_action(db).await?;
                tracing::info!(
                    action = "integrity_check",
                    output_bytes = result.len(),
                    "inspect_app_db executed"
                );
                Ok(result)
            }
            "query" => {
                let raw_sql = args
                    .get("sql")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or("`sql` is required when `action` is 'query'.")?;
                let validated_sql = validate_read_sql(raw_sql)?;
                // domain-default: bounded diagnostic page size when the caller omits limit
                let limit = args
                    .get("limit")
                    .and_then(Value::as_u64)
                    .map(|n| (n as usize).clamp(1, MAX_ROW_LIMIT))
                    .unwrap_or(DEFAULT_ROW_LIMIT);

                let table = diagnostic_read_query(db, &validated_sql, limit, MAX_OUTPUT_BYTES, MAX_CELL_CHARS)
                    .await
                    .map_err(|e| format!("Read query failed: {e}"))?;
                let formatted = format_diagnostic_table(&table);
                tracing::info!(
                    action = "query",
                    sql_bytes = validated_sql.len(),
                    rows_returned = table.rows.len(),
                    truncated = table.truncated_rows || table.truncated_bytes,
                    "inspect_app_db executed"
                );
                Ok(formatted)
            }
            other => Err(format!(
                "Unknown `action` '{other}': expected 'schema', 'integrity_check', or 'query'."
            )),
        }
    }
}

#[async_trait]
impl Tool for MutateAppDbTool {
    fn spec(&self) -> crate::tools::spec::ToolSpec {
        crate::tools::spec::ToolSpec {
            effect: crate::tools::spec::Effect::AppState,
            loop_handled: false,
            plan_mode: false,
            explore: false,
            reviewer: false,
            parallel: false,
        }
    }

    fn name(&self) -> &str {
        MUTATE_APP_DB_TOOL
    }

    fn description(&self) -> &str {
        "Execute a single transactional DML statement (INSERT, UPDATE, or DELETE) against \
         Meridian's own application database to repair corrupted or stale rows. Always requires \
         explicit interactive approval from the user (never auto-approved). UPDATE and DELETE \
         must include a WHERE clause; DDL (DROP/ALTER/CREATE), PRAGMA, ATTACH/DETACH, multi-statement \
         SQL, and writes to `seaql_migrations` are rejected."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "sql": {
                    "type": "string",
                    "description": "Single transactional INSERT, UPDATE, or DELETE statement (with WHERE for UPDATE/DELETE)."
                },
                "description": super::description_property()
            },
            "required": ["sql"]
        })
    }

    fn default_permission(&self) -> Permission {
        Permission::Ask
    }

    async fn execute(&self, args: Value, context: &ToolContext) -> Result<String, String> {
        let Some(db) = context.db.as_ref() else {
            return Err("Application database is unavailable in this tool context.".into());
        };

        let raw_sql = args
            .get("sql")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .ok_or("`sql` is required and must be a non-empty SQL statement.")?;

        let validated = validate_write_sql(raw_sql)?;
        let exec = diagnostic_write_statement(db, &validated.sql)
            .await
            .map_err(|e| format!("Database mutation failed and was rolled back: {e}"))?;

        tracing::info!(
            operation = validated.operation,
            target_table = %validated.target_table,
            rows_affected = exec.rows_affected,
            sql_bytes = validated.sql.len(),
            "mutate_app_db executed"
        );

        let mut summary = format!(
            "{} on `{}` committed ({} row(s) affected).",
            validated.operation, validated.target_table, exec.rows_affected
        );
        if validated.operation == "INSERT" && exec.last_insert_id > 0 {
            summary.push_str(&format!(" last_insert_id={}", exec.last_insert_id));
        }
        Ok(summary)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::sea::{cap::Db, cipher::DbKey, open_encrypted, sea_test_db};
    use crate::tools::{FileAccess, ShellType};
    use std::collections::HashMap;
    use tokio_util::sync::CancellationToken;

    fn ctx_with_db(db: Option<Db>) -> ToolContext {
        ToolContext {
            working_directory: None,
            shell: ShellType::Bash,
            file_access: FileAccess::Roots(Vec::new()),
            project_id: None,
            conversation_id: Some("c-test".into()),
            turn_id: Some("t-test".into()),
            assistant_id: None,
            db,
            #[cfg(not(target_os = "android"))]
            sandbox_policy: crate::sandbox::CommandSandbox::UNCONFINED,
            #[cfg(not(target_os = "android"))]
            background: None,
            tool_secrets: HashMap::new(),
            cancel: CancellationToken::new(),
            journal: None,
        }
    }

    #[test]
    fn read_validator_allows_safe_queries_and_rejects_writes_and_dangerous_pragmas() {
        assert!(validate_read_sql("SELECT id, title FROM conversations LIMIT 5;").is_ok());
        assert!(
            validate_read_sql("WITH recent AS (SELECT id FROM conversations LIMIT 3) SELECT id FROM recent").is_ok()
        );
        assert!(validate_read_sql("EXPLAIN QUERY PLAN SELECT id FROM conversations").is_ok());
        assert!(validate_read_sql("PRAGMA table_info(conversations)").is_ok());
        assert!(validate_read_sql("PRAGMA integrity_check").is_ok());
        assert!(validate_read_sql("PRAGMA cipher_version").is_ok());
        assert!(validate_read_sql("-- comment\n/* block */ SELECT 1").is_ok());

        for bad in [
            "",
            "   ",
            "SELECT 1; SELECT 2",
            "SELECT 1; DELETE FROM conversations",
            "INSERT INTO conversations (id, created_at, updated_at) VALUES ('x', 1, 1)",
            "UPDATE conversations SET title = 'x' WHERE id = '1'",
            "DELETE FROM conversations WHERE id = '1'",
            "DROP TABLE conversations",
            "ATTACH DATABASE '/tmp/x.db' AS x",
            "DETACH DATABASE x",
            "WITH cte AS (SELECT 1) DELETE FROM conversations WHERE id = '1'",
            "WITH cte(a) AS MATERIALIZED (SELECT 1) UPDATE conversations SET title = 'x'",
            "PRAGMA key = 'secret'",
            "PRAGMA rekey = 'secret'",
            "PRAGMA cipher_export",
            "PRAGMA writable_schema = ON",
            "PRAGMA journal_mode = DELETE",
            "PRAGMA temp.table_info(conversations)",
            "SELECT sqlcipher_export('plaintext')",
            "SELECT load_extension('evil.so')",
            "EXPLAIN DELETE FROM conversations",
        ] {
            assert!(
                validate_read_sql(bad).is_err(),
                "read validator should have rejected: {bad}"
            );
        }
    }

    #[test]
    fn write_validator_enforces_single_dml_where_clause_and_protected_tables() {
        let ok_update = validate_write_sql("UPDATE conversations SET title = 'fixed' WHERE id = 'c1';").unwrap();
        assert_eq!(ok_update.operation, "UPDATE");
        assert_eq!(ok_update.target_table, "conversations");

        let ok_delete = validate_write_sql("DELETE FROM preferences WHERE key = 'stale'").unwrap();
        assert_eq!(ok_delete.operation, "DELETE");
        assert_eq!(ok_delete.target_table, "preferences");

        let ok_insert = validate_write_sql("INSERT OR IGNORE INTO preferences (key, value) VALUES ('k', 'v')").unwrap();
        assert_eq!(ok_insert.operation, "INSERT");
        assert_eq!(ok_insert.target_table, "preferences");

        let ok_cte = validate_write_sql(
            "WITH stale(k) AS (SELECT key FROM preferences WHERE key = 'old') DELETE FROM preferences WHERE key IN (SELECT k FROM stale)",
        )
        .unwrap();
        assert_eq!(ok_cte.operation, "DELETE");
        assert_eq!(ok_cte.target_table, "preferences");

        for bad in [
            "",
            "SELECT 1",
            "UPDATE conversations SET title = 'all'",
            "DELETE FROM conversations",
            "DELETE FROM conversations WHERE id = '1'; DELETE FROM messages WHERE id = '2'",
            "DROP TABLE conversations",
            "ALTER TABLE conversations ADD COLUMN foo TEXT",
            "CREATE TABLE evil (id INT)",
            "PRAGMA key = 'x'",
            "ATTACH DATABASE '/tmp/a.db' AS a",
            "BEGIN IMMEDIATE",
            "DELETE FROM seaql_migrations WHERE version = 'm0001'",
            "UPDATE sqlite_master SET sql = '' WHERE name = 'x'",
            "UPDATE other.conversations SET title = 'x' WHERE id = '1'",
        ] {
            assert!(
                validate_write_sql(bad).is_err(),
                "write validator should have rejected: {bad}"
            );
        }
    }

    #[tokio::test]
    async fn inspect_app_db_reads_schema_integrity_and_all_sqlite_types() {
        let db = sea_test_db().await;
        let ctx = ctx_with_db(Some(db));
        let tool = InspectAppDbTool;

        let schema = tool.execute(json!({ "action": "schema" }), &ctx).await.unwrap();
        assert!(schema.contains("conversations"), "{schema}");
        assert!(schema.contains("Recent Migrations"), "{schema}");

        let table_schema = tool
            .execute(json!({ "action": "schema", "table": "conversations" }), &ctx)
            .await
            .unwrap();
        assert!(table_schema.contains("head_message_id"), "{table_schema}");

        let health = tool
            .execute(json!({ "action": "integrity_check" }), &ctx)
            .await
            .unwrap();
        assert!(health.contains("integrity_check: \"ok\""), "{health}");
        assert!(health.contains("cipher_version:"), "{health}");

        let typed = tool
            .execute(
                json!({
                    "action": "query",
                    "sql": "SELECT 42 AS i, 3.5 AS f, 'hello' AS t, NULL AS n, X'DEADBEEF' AS b"
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(typed.contains("\"i\":42"), "{typed}");
        assert!(typed.contains("\"f\":3.5"), "{typed}");
        assert!(typed.contains("\"t\":\"hello\""), "{typed}");
        assert!(typed.contains("\"n\":null"), "{typed}");
        assert!(typed.contains("<blob 4 bytes>"), "{typed}");
    }

    #[tokio::test]
    async fn inspect_app_db_enforces_row_cap_and_query_only_reset() {
        let db = sea_test_db().await;
        let ctx = ctx_with_db(Some(db));
        let inspect = InspectAppDbTool;
        let mutate = MutateAppDbTool;

        let out = inspect
            .execute(
                json!({
                    "action": "query",
                    "sql": "WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM cnt WHERE x < 20) SELECT x FROM cnt",
                    "limit": 5
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(out.contains("rows: 5 (truncated from 20"), "{out}");

        // A failing read query must still restore `PRAGMA query_only = OFF` on the
        // pooled connection so subsequent writes succeed cleanly.
        assert!(
            inspect
                .execute(
                    json!({ "action": "query", "sql": "SELECT no_such_col FROM conversations" }),
                    &ctx
                )
                .await
                .is_err()
        );
        let inserted = mutate
            .execute(
                json!({
                    "sql": "INSERT INTO preferences (key, value, updated_at) VALUES ('diag_test', 'ok', 1)",
                    "description": "Insert diagnostic test preference"
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(inserted.contains("1 row(s) affected"), "{inserted}");
    }

    #[tokio::test]
    async fn mutate_app_db_commits_valid_dml_and_rolls_back_errors() {
        let db = sea_test_db().await;
        let ctx = ctx_with_db(Some(db));
        let inspect = InspectAppDbTool;
        let mutate = MutateAppDbTool;

        mutate
            .execute(
                json!({ "sql": "INSERT INTO preferences (key, value, updated_at) VALUES ('repair_key', 'before', 1)" }),
                &ctx,
            )
            .await
            .unwrap();
        let upd = mutate
            .execute(
                json!({ "sql": "UPDATE preferences SET value = 'after' WHERE key = 'repair_key'" }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(
            upd.contains("UPDATE on `preferences` committed (1 row(s) affected)"),
            "{upd}"
        );

        let check = inspect
            .execute(
                json!({ "action": "query", "sql": "SELECT value FROM preferences WHERE key = 'repair_key'" }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(check.contains("\"value\":\"after\""), "{check}");

        // Duplicate primary key must fail and roll back cleanly.
        assert!(
            mutate
                .execute(
                    json!({ "sql": "INSERT INTO preferences (key, value, updated_at) VALUES ('repair_key', 'dup', 2)" }),
                    &ctx,
                )
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn tools_work_in_process_against_sqlcipher_encrypted_db() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("encrypted.db");
        let key = DbKey::from_master_dek(&[0x5Au8; 32]).unwrap();

        crate::db::sea::bridge::migrate_file_with_key(&path, Some(&key))
            .await
            .unwrap();
        let db = open_encrypted(&path, &key).await.unwrap();
        let ctx = ctx_with_db(Some(db));

        let inspect = InspectAppDbTool;
        let mutate = MutateAppDbTool;

        let health = inspect
            .execute(json!({ "action": "integrity_check" }), &ctx)
            .await
            .unwrap();
        assert!(health.contains("integrity_check: \"ok\""), "{health}");
        assert!(health.contains("cipher_version: \"4."), "{health}");

        mutate
            .execute(
                json!({ "sql": "INSERT INTO preferences (key, value, updated_at) VALUES ('enc_diag', 'verified', 1)" }),
                &ctx,
            )
            .await
            .unwrap();
        let read = inspect
            .execute(
                json!({ "action": "query", "sql": "SELECT value FROM preferences WHERE key = 'enc_diag'" }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(read.contains("\"value\":\"verified\""), "{read}");

        // Confirm on-disk file is genuinely encrypted (no SQLite plaintext header).
        let header = std::fs::read(&path).unwrap();
        assert!(!header.starts_with(b"SQLite format 3\0"));
    }
}
