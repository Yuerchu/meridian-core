//! PostgreSQL schema read-back for migration equivalence tests.
//!
//! PostgreSQL cannot spell the SQLite CHECKs literally, so equivalence has two
//! parts: this module compares structure and constraint counts, while the
//! migration tests execute the same accepted/refused rows on both backends.

use std::collections::BTreeMap;

use sea_orm::{ConnectionTrait, DatabaseConnection, DbErr, Statement};

use super::super::introspect::{Column, ForeignKey, Index, IndexColumn, Schema, Table, Trigger, affinity};

async fn rows(conn: &DatabaseConnection, sql: &str) -> Result<Vec<sea_orm::QueryResult>, DbErr> {
    conn.query_all_raw(Statement::from_string(sea_orm::DbBackend::Postgres, sql))
        .await
}

fn identifiers(definition: &str) -> Vec<String> {
    let open = definition.find('(').expect("constraint columns");
    let close = definition[open + 1..].find(')').expect("constraint columns end") + open + 1;
    definition[open + 1..close]
        .split(',')
        .map(|name| name.trim().trim_matches('"').to_owned())
        .collect()
}

fn action(definition: &str, key: &str) -> String {
    let upper = definition.to_ascii_uppercase();
    let Some(at) = upper.find(key) else {
        return "NO ACTION".into();
    };
    let rest = upper[at + key.len()..].trim_start();
    for action in ["SET NULL", "SET DEFAULT", "NO ACTION", "RESTRICT", "CASCADE"] {
        if rest.starts_with(action) {
            return action.into();
        }
    }
    "NO ACTION".into()
}

fn foreign_key(definition: &str) -> Result<ForeignKey, DbErr> {
    let clean = definition.replace('"', "");
    let columns = identifiers(&clean);
    let marker = " REFERENCES ";
    let at = clean
        .to_ascii_uppercase()
        .find(marker)
        .ok_or_else(|| DbErr::Custom(format!("foreign key has no REFERENCES: {definition}")))?;
    let references = &clean[at + marker.len()..];
    let open = references
        .find('(')
        .ok_or_else(|| DbErr::Custom(format!("foreign key has no target columns: {definition}")))?;
    let table = references[..open].trim().rsplit('.').next().unwrap().to_owned();
    let close = references[open + 1..]
        .find(')')
        .ok_or_else(|| DbErr::Custom(format!("unterminated foreign key: {definition}")))?
        + open
        + 1;
    let references_columns = references[open + 1..close]
        .split(',')
        .map(|name| name.trim().to_owned())
        .collect();
    Ok(ForeignKey {
        columns,
        references_table: table,
        references_columns,
        on_delete: action(definition, "ON DELETE"),
        on_update: action(definition, "ON UPDATE"),
    })
}

fn outer_parens(mut text: &str) -> &str {
    loop {
        let trimmed = text.trim();
        if !trimmed.starts_with('(') || !trimmed.ends_with(')') {
            return trimmed;
        }
        let mut depth = 0i32;
        let mut wraps_all = true;
        for (i, ch) in trimmed.char_indices() {
            match ch {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 && i + ch.len_utf8() != trimmed.len() {
                        wraps_all = false;
                        break;
                    }
                }
                _ => {}
            }
        }
        if !wraps_all {
            return trimmed;
        }
        text = &trimmed[1..trimmed.len() - 1];
    }
}

fn predicate(text: &str) -> String {
    let normalized = outer_parens(text)
        .replace("::text", "")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    // PostgreSQL renders IN lists as = ANY (ARRAY[...]) in index definitions.
    let any = regex::Regex::new(r"^([a-z_][a-z0-9_]*) = any \(array\[(.*)\]\)$").unwrap();
    let normalized = any.replace(&normalized, "$1 in ($2)").into_owned();
    let null_test = regex::Regex::new(r"\(([a-z_][a-z0-9_]* is (?:not )?null)\)").unwrap();
    null_test.replace_all(&normalized, "$1").into_owned()
}

/// Reads the current PostgreSQL schema into the same vocabulary as SQLite's
/// introspector. Constraint-backed indexes are excluded, like sqlite_autoindex.
pub async fn read(conn: &DatabaseConnection) -> Result<Schema, DbErr> {
    let mut tables = BTreeMap::<String, Table>::new();
    for row in rows(
        conn,
        "SELECT table_name FROM information_schema.tables \
         WHERE table_schema = current_schema() AND table_type = 'BASE TABLE' \
         AND table_name <> 'seaql_migrations' ORDER BY table_name",
    )
    .await?
    {
        let name: String = row.try_get("", "table_name")?;
        tables.insert(
            name.clone(),
            Table {
                name,
                columns: Vec::new(),
                primary_key: Vec::new(),
                foreign_keys: Vec::new(),
                uniques: Vec::new(),
                checks: Vec::new(),
                autoincrement: false,
            },
        );
    }

    for row in rows(
        conn,
        "SELECT table_name, column_name, data_type, is_nullable, column_default, is_identity \
         FROM information_schema.columns WHERE table_schema = current_schema() \
         ORDER BY table_name, ordinal_position",
    )
    .await?
    {
        let table: String = row.try_get("", "table_name")?;
        let Some(table) = tables.get_mut(&table) else { continue };
        let default: Option<String> = row.try_get("", "column_default")?;
        let identity: String = row.try_get("", "is_identity")?;
        let data_type: String = row.try_get("", "data_type")?;
        let declared_type = match data_type.as_str() {
            "text" | "character varying" | "character" => "TEXT",
            "integer" | "smallint" => "INTEGER",
            "bigint" => "BIGINT",
            "real" | "double precision" => "REAL",
            "bytea" => "BLOB",
            other => return Err(DbErr::Custom(format!("unhandled PostgreSQL type {other}"))),
        };
        if identity == "YES" || default.as_deref().is_some_and(|d| d.starts_with("nextval(")) {
            table.autoincrement = true;
        }
        table.columns.push(Column {
            name: row.try_get("", "column_name")?,
            declared_type: declared_type.into(),
            not_null: row.try_get::<String>("", "is_nullable")? == "NO",
            default,
            in_primary_key: false,
        });
    }

    for row in rows(
        conn,
        "SELECT c.conname, c.contype::text AS contype, c.conrelid::regclass::text AS table_name, \
         pg_get_constraintdef(c.oid, true) AS definition \
         FROM pg_constraint c JOIN pg_namespace n ON n.oid = c.connamespace \
         WHERE n.nspname = current_schema() ORDER BY c.conrelid::regclass::text, c.conname",
    )
    .await?
    {
        let table: String = row.try_get("", "table_name")?;
        let Some(table) = tables.get_mut(&table) else { continue };
        let kind: String = row.try_get("", "contype")?;
        let definition: String = row.try_get("", "definition")?;
        match kind.as_str() {
            "p" => {
                table.primary_key = identifiers(&definition);
                for column in &mut table.columns {
                    column.in_primary_key = table.primary_key.contains(&column.name);
                }
            }
            "u" => table.uniques.push(identifiers(&definition)),
            "f" => table.foreign_keys.push(foreign_key(&definition)?),
            "c" => table.checks.push(definition),
            other => return Err(DbErr::Custom(format!("unhandled constraint kind {other}"))),
        }
    }

    let mut indexes = Vec::new();
    for row in rows(
        conn,
        "SELECT i.relname AS name, t.relname AS table_name, x.indisunique AS is_unique, \
         pg_get_indexdef(x.indexrelid) AS definition \
         FROM pg_index x JOIN pg_class i ON i.oid = x.indexrelid \
         JOIN pg_class t ON t.oid = x.indrelid JOIN pg_namespace n ON n.oid = t.relnamespace \
         WHERE n.nspname = current_schema() \
         AND NOT EXISTS (SELECT 1 FROM pg_constraint c WHERE c.conindid = x.indexrelid) \
         ORDER BY i.relname",
    )
    .await?
    {
        let definition: String = row.try_get("", "definition")?;
        let open = definition.find('(').expect("index columns");
        let close = definition[open + 1..].find(')').expect("index columns end") + open + 1;
        let columns = definition[open + 1..close]
            .split(',')
            .map(|part| {
                let descending = part.to_ascii_uppercase().contains(" DESC");
                let name = part
                    .trim()
                    .trim_matches('"')
                    .split(|c: char| !(c == '_' || c.is_ascii_alphanumeric()))
                    .next()
                    .unwrap()
                    .to_owned();
                IndexColumn { name, descending }
            })
            .collect();
        let upper = definition.to_ascii_uppercase();
        let where_clause = upper.rfind(" WHERE ").map(|at| predicate(&definition[at + 7..]));
        indexes.push(Index {
            name: row.try_get("", "name")?,
            table: row.try_get("", "table_name")?,
            unique: row.try_get("", "is_unique")?,
            columns,
            where_clause,
        });
    }

    let mut triggers = Vec::new();
    for row in rows(
        conn,
        "SELECT t.relname AS table_name, g.tgname AS name, pg_get_triggerdef(g.oid) AS definition \
         FROM pg_trigger g JOIN pg_class t ON t.oid = g.tgrelid \
         JOIN pg_namespace n ON n.oid = t.relnamespace \
         WHERE n.nspname = current_schema() AND NOT g.tgisinternal ORDER BY g.tgname",
    )
    .await?
    {
        triggers.push(Trigger {
            name: row.try_get("", "name")?,
            table: row.try_get("", "table_name")?,
            sql: row.try_get("", "definition")?,
        });
    }

    Ok(Schema {
        tables: tables.into_values().collect(),
        indexes,
        triggers,
    })
}

fn default(value: &Option<String>) -> Option<String> {
    let value = value.as_deref()?.trim();
    if value.starts_with("nextval(") || value.eq_ignore_ascii_case("null") {
        return None;
    }
    let mut value = value.to_owned();
    for cast in ["::text", "::integer", "::bigint", "::real", "::double precision"] {
        value = value.replace(cast, "");
    }
    Some(outer_parens(&value).trim().to_owned())
}

fn fail(message: impl Into<String>) -> ! {
    panic!("PostgreSQL/SQLite schema mismatch: {}", message.into())
}

/// Asserts structural equivalence. CHECK definitions intentionally differ in
/// spelling, so their counts are compared here and their behavior separately.
pub fn assert_equivalent(sqlite: &Schema, postgres: &Schema) {
    let sqlite_tables = sqlite.tables.iter().map(|t| (&t.name, t)).collect::<BTreeMap<_, _>>();
    let postgres_tables = postgres.tables.iter().map(|t| (&t.name, t)).collect::<BTreeMap<_, _>>();
    if sqlite_tables.keys().collect::<Vec<_>>() != postgres_tables.keys().collect::<Vec<_>>() {
        fail(format!(
            "tables differ: SQLite {:?}, PostgreSQL {:?}",
            sqlite_tables.keys(),
            postgres_tables.keys()
        ));
    }
    for (name, expected) in sqlite_tables {
        let actual = postgres_tables[name];
        // A server schema may carry additional `x_` extension columns on top of
        // every core table. They cannot affect a core operation — the rule that
        // makes that true is a DEFAULT, tested behaviorally in pg.rs — and they
        // are the only columns this comparison may ignore. Anything else that
        // appears in PostgreSQL and not in SQLite is a drift bug.
        let actual_columns = actual
            .columns
            .iter()
            .filter(|column| !column.name.starts_with("x_"))
            .collect::<Vec<_>>();
        let expected_names = expected
            .columns
            .iter()
            .map(|column| column.name.as_str())
            .collect::<Vec<_>>();
        let actual_names = actual_columns
            .iter()
            .map(|column| column.name.as_str())
            .collect::<Vec<_>>();
        if expected_names != actual_names {
            fail(format!(
                "{name}: columns differ (x_ extension columns ignored): SQLite {expected_names:?}, PostgreSQL {actual_names:?}"
            ));
        }
        for (left, right) in expected.columns.iter().zip(&actual_columns) {
            if left.name != right.name
                || affinity(&left.declared_type) != affinity(&right.declared_type)
                || (left.not_null || left.in_primary_key) != (right.not_null || right.in_primary_key)
                || default(&left.default) != default(&right.default)
            {
                fail(format!("{name}.{}: SQLite {left:?}, PostgreSQL {right:?}", left.name));
            }
        }
        if expected.primary_key != actual.primary_key
            || expected.autoincrement != actual.autoincrement
            || expected.checks.len() != actual.checks.len()
        {
            fail(format!("{name}: key/check shape differs"));
        }
        let mut left_uniques = expected.uniques.clone();
        let mut right_uniques = actual.uniques.clone();
        left_uniques.sort();
        right_uniques.sort();
        if left_uniques != right_uniques {
            fail(format!("{name}: unique constraints differ"));
        }
        let mut left_fks = expected.foreign_keys.clone();
        let mut right_fks = actual.foreign_keys.clone();
        left_fks.sort();
        right_fks.sort();
        if left_fks != right_fks {
            fail(format!("{name}: foreign keys differ\n{left_fks:#?}\n{right_fks:#?}"));
        }
    }

    let mut left_indexes = sqlite.indexes.clone();
    let mut right_indexes = postgres.indexes.clone();
    left_indexes.sort_by(|a, b| a.name.cmp(&b.name));
    right_indexes.sort_by(|a, b| a.name.cmp(&b.name));
    if left_indexes.len() != right_indexes.len() {
        fail(format!(
            "index counts differ: {} vs {}",
            left_indexes.len(),
            right_indexes.len()
        ));
    }
    for (left, right) in left_indexes.iter().zip(&right_indexes) {
        let left_predicate = left.where_clause.as_deref().map(predicate);
        if left.name != right.name
            || left.table != right.table
            || left.unique != right.unique
            || left.columns != right.columns
            || left_predicate != right.where_clause
        {
            fail(format!("index {} differs\n{left:?}\n{right:?}", left.name));
        }
    }

    let mut left_triggers = sqlite.triggers.iter().map(|t| (&t.name, &t.table)).collect::<Vec<_>>();
    let mut right_triggers = postgres
        .triggers
        .iter()
        .map(|t| (&t.name, &t.table))
        .collect::<Vec<_>>();
    left_triggers.sort();
    right_triggers.sort();
    if left_triggers != right_triggers {
        fail(format!("triggers differ: {left_triggers:?} vs {right_triggers:?}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(name: &str) -> Column {
        Column {
            name: name.into(),
            declared_type: "TEXT".into(),
            not_null: false,
            default: None,
            in_primary_key: false,
        }
    }

    fn schema(columns: Vec<Column>) -> Schema {
        Schema {
            tables: vec![Table {
                name: "skills".into(),
                columns,
                primary_key: Vec::new(),
                foreign_keys: Vec::new(),
                uniques: Vec::new(),
                checks: Vec::new(),
                autoincrement: false,
            }],
            indexes: Vec::new(),
            triggers: Vec::new(),
        }
    }

    /// The server adds `x_` columns to core tables; equivalence ignores exactly
    /// those. A column with any other name is still a drift bug, so removing the
    /// prefix from the filter must turn this test red.
    #[test]
    fn extension_columns_are_ignored_but_other_extras_fail() {
        let sqlite = schema(vec![column("name"), column("created_at")]);
        let extended = schema(vec![
            column("name"),
            column("created_at"),
            column("x_note"),
            column("x_tier"),
        ]);
        assert_equivalent(&sqlite, &extended);

        let drifted = schema(vec![column("name"), column("created_at"), column("surprise")]);
        let outcome = std::panic::catch_unwind(|| assert_equivalent(&sqlite, &drifted));
        assert!(outcome.is_err(), "a non-x_ extra column passed equivalence");
    }
}
