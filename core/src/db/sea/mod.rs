//! The SeaORM side of the persistence layer, alongside Diesel while modules
//! move over one transaction root at a time.
//!
//! `schema_drift` holds every registered entity (`db::entity`) against the
//! live schema and pins the DDL the migrations build to `schema.snapshot.sql`.

pub mod bridge;
pub mod cap;
pub mod cipher;
/// Public for `examples/gen_baseline.rs`, which replays it; nothing outside this
/// crate should otherwise need the legacy SQL.
pub mod legacy;
pub mod migration;
pub mod ops;
#[cfg(feature = "postgres")]
pub mod pg_pool;

#[cfg(any(test, feature = "test-support"))]
pub mod baseline_gen;
#[cfg(any(test, feature = "test-support"))]
pub mod introspect;

#[cfg(test)]
mod bridge_tests;
#[cfg(test)]
pub(super) mod equivalence_tests;
#[cfg(test)]
mod legacy_tests;
#[cfg(test)]
mod poc;
#[cfg(test)]
mod schema_drift;

use std::path::Path;
use std::time::Duration;

use sea_orm::SqlxSqliteConnector;
/// The error every op answers with, re-exported so a caller that does not
/// depend on sea-orm itself (the shell) can name it — as the return type of a
/// function it runs inside `Db::read` or `Db::write`.
pub use sea_orm::{DbErr, SqlErr};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::{ConnectOptions, Connection};

use self::cap::Db;
use super::{BUSY_TIMEOUT_MS, POOL_ACQUIRE_TIMEOUT};

/// Five connections: a capacity figure with no measurement behind it yet, and
/// the acquire timeout is what turns exhaustion into a visible, logged failure.
/// Built by hand rather than through `Database::connect`, which caps an SQLite
/// pool at one connection unless told otherwise.
const MAX_CONNECTIONS: u32 = 5;

/// 32 MiB page cache per connection (`PRAGMA cache_size = -32000`).
///
/// SQLite defaults to ~2 MiB (`-2000`). Under SQLCipher every cache miss
/// re-decrypts and HMAC-verifies 4 KiB pages; a larger cache keeps hot B-trees
/// and cascades out of repeated cipher work.
pub(super) const SQLITE_CACHE_SIZE_KIB: i64 = -32_000;

/// Pragmas sqlx applies to every connection it opens: `busy_timeout` first, so a connection
/// meeting a held lock waits instead of failing on the spot, `synchronous = NORMAL`
/// (SQLite's recommended WAL setting, avoiding an OS fsync on every single commit),
/// foreign keys on (SQLite leaves them off per connection), and a 32 MiB page cache.
///
/// Statement logging is off: a slow-statement warning would carry the SQL into
/// the log file, and what leaves the machine is lengths, not text.
fn options(filename: impl AsRef<Path>, key: Option<&cipher::DbKey>) -> SqliteConnectOptions {
    let mut opts = SqliteConnectOptions::new()
        .filename(filename)
        .create_if_missing(true)
        .busy_timeout(Duration::from_millis(u64::from(BUSY_TIMEOUT_MS)))
        .synchronous(SqliteSynchronous::Normal)
        .foreign_keys(true)
        .pragma("cache_size", SQLITE_CACHE_SIZE_KIB.to_string())
        .disable_statement_logging();
    if let Some(key) = key {
        opts = opts.pragma("key", key.pragma_key_value().as_str().to_owned());
    }
    opts
}

fn connection_error(error: sqlx::Error) -> DbErr {
    DbErr::Conn(sea_orm::RuntimeErr::SqlxError(error.into()))
}

/// Opens the database file as the SeaORM pool. Migrations are not run here:
/// `bridge::migrate_file` does that first, on a connection of its own.
///
/// WAL is set once, on a connection of its own, and the
/// pool's connections do not ask for it. The mode is stored in the file and
/// every later connection inherits it. Asking again on each new connection is
/// a no-op while the file is WAL, and the file cannot leave WAL while any
/// connection has it open (both measured, SQLite 3.51) — so with the pool
/// holding one connection this placement changes nothing observable. It only
/// keeps a new connection from trying to switch the mode back, which takes a
/// lock `busy_timeout` does not wait for, should something outside ever switch
/// the file while the pool happened to hold no connection at all.
pub async fn open(path: &Path) -> Result<Db, DbErr> {
    open_with_key(path, None).await
}

/// Opens an encrypted SQLCipher database file as the SeaORM pool.
pub async fn open_encrypted(path: &Path, key: &cipher::DbKey) -> Result<Db, DbErr> {
    open_with_key(path, Some(key)).await
}

/// Flush and truncate the SQLite WAL on an open SeaORM connection.
pub(super) async fn checkpoint_wal(conn: &sea_orm::DatabaseConnection) -> Result<(), DbErr> {
    use sea_orm::ConnectionTrait;
    conn.execute_unprepared("PRAGMA wal_checkpoint(TRUNCATE)").await?;
    Ok(())
}

/// Opens the database file as the SeaORM pool, optionally keyed with SQLCipher.
pub async fn open_with_key(path: &Path, key: Option<&cipher::DbKey>) -> Result<Db, DbErr> {
    let setup = options(path, key)
        .journal_mode(SqliteJournalMode::Wal)
        .connect()
        .await
        .map_err(connection_error)?;
    setup.close().await.map_err(connection_error)?;

    let pool = SqlitePoolOptions::new()
        .max_connections(MAX_CONNECTIONS)
        .min_connections(1)
        .acquire_timeout(POOL_ACQUIRE_TIMEOUT)
        .connect_with(options(path, key))
        .await
        .map_err(connection_error)?;
    Ok(Db::new(SqlxSqliteConnector::from_sqlx_sqlite_pool(pool)))
}

/// Captures the full SQLite schema + `seaql_migrations` rows produced by a
/// real `bridge::migrate` run once per test process, so hundreds of unit tests
/// calling `sea_test_db` can replay one DDL script instead of re-running all
/// 30+ SeaORM migrations from scratch.
#[cfg(any(test, feature = "test-support"))]
async fn sqlite_test_schema_sql() -> &'static str {
    static SCHEMA_SQL: tokio::sync::OnceCell<String> = tokio::sync::OnceCell::const_new();
    SCHEMA_SQL
        .get_or_init(|| async {
            use sea_orm::{ConnectionTrait, DbBackend, Statement};

            let conn = memory_connection().await;
            conn.execute_unprepared("PRAGMA foreign_keys = OFF").await.unwrap();
            bridge::migrate(&conn)
                .await
                .expect("failed to migrate the template test database");

            let ddl_rows = conn
                .query_all_raw(Statement::from_string(
                    DbBackend::Sqlite,
                    "SELECT type, name, sql FROM sqlite_master \
                     WHERE sql IS NOT NULL AND name NOT LIKE 'sqlite_%' \
                     ORDER BY rowid",
                ))
                .await
                .expect("failed to read template sqlite_master");

            let mut script = String::with_capacity(32 * 1024);
            let mut tables: Vec<String> = Vec::new();
            for row in &ddl_rows {
                let kind: String = row.try_get("", "type").unwrap();
                let name: String = row.try_get("", "name").unwrap();
                let sql: String = row.try_get("", "sql").unwrap();

                if kind == "table" {
                    tables.push(name);
                }

                script.push_str(&sql);
                script.push_str(";\n");
            }

            // Replay any rows seeded by migrations (including `seaql_migrations`
            // and e.g. built-in `acp_agents`) using SQLite's `quote()` so every
            // storage class (NULL, integer, real, text, blob) round-trips verbatim.
            for table in tables {
                let quoted_table = table.replace('"', "\"\"");
                let count_row = conn
                    .query_one_raw(Statement::from_string(
                        DbBackend::Sqlite,
                        format!("SELECT count(*) AS n FROM \"{quoted_table}\""),
                    ))
                    .await
                    .expect("failed to check template table row count")
                    .expect("count(*) always yields a row");
                let n: i64 = count_row.try_get("", "n").unwrap();
                if n == 0 {
                    continue;
                }

                let cols: Vec<String> = conn
                    .query_all_raw(Statement::from_string(
                        DbBackend::Sqlite,
                        format!("PRAGMA table_info(\"{quoted_table}\")"),
                    ))
                    .await
                    .expect("failed to read template table_info")
                    .into_iter()
                    .map(|r| r.try_get::<String>("", "name").unwrap())
                    .collect();

                let col_list = cols
                    .iter()
                    .map(|c| format!("\"{}\"", c.replace('"', "\"\"")))
                    .collect::<Vec<_>>()
                    .join(", ");
                let value_expr = cols
                    .iter()
                    .map(|c| format!("quote(\"{}\")", c.replace('"', "\"\"")))
                    .collect::<Vec<_>>()
                    .join(" || ', ' || ");

                let insert_rows = conn
                    .query_all_raw(Statement::from_string(
                        DbBackend::Sqlite,
                        format!("SELECT {value_expr} AS vals FROM \"{quoted_table}\" ORDER BY rowid"),
                    ))
                    .await
                    .expect("failed to dump seeded template rows");

                for row in insert_rows {
                    let vals: String = row.try_get("", "vals").unwrap();
                    script.push_str(&format!(
                        "INSERT INTO \"{quoted_table}\" ({col_list}) VALUES ({vals});\n"
                    ));
                }
            }

            script
        })
        .await
        .as_str()
}

/// A private, fully migrated in-memory database, for tests.
///
/// An in-memory database lives exactly as long as its connection, so the pool
/// holds one connection and never lets it go: no idle timeout, no lifetime cap.
/// The first call runs the real `bridge::migrate` path and caches the resulting
/// DDL + `seaql_migrations` ledger in-process; subsequent calls replay that
/// exact script in one shot.
#[cfg(any(test, feature = "test-support"))]
pub async fn sea_test_db() -> Db {
    use sea_orm::ConnectionTrait;
    #[cfg(feature = "postgres")]
    if migration::pg::url().is_some() {
        return migration::pg::fresh(2).await;
    }

    let sql = sqlite_test_schema_sql().await;
    let conn = memory_connection().await;
    // As in production: the migration connection has foreign keys off.
    conn.execute_unprepared("PRAGMA foreign_keys = OFF").await.unwrap();
    conn.execute_unprepared(sql)
        .await
        .expect("failed to initialize test database from cached schema");
    conn.execute_unprepared("PRAGMA foreign_keys = ON").await.unwrap();
    Db::new(conn)
}

/// A private in-memory database with nothing in it, on a single connection
/// that is never recycled. What `sea_test_db` starts from; the bridge and
/// equivalence tests build their own fixtures on it.
#[cfg(any(test, feature = "test-support"))]
pub async fn memory_connection() -> sea_orm::DatabaseConnection {
    let pool = SqlitePoolOptions::new()
        .min_connections(1)
        .max_connections(1)
        .idle_timeout(None)
        .max_lifetime(None)
        .connect_with(options(":memory:", None))
        .await
        .expect("failed to open the in-memory test database");
    SqlxSqliteConnector::from_sqlx_sqlite_pool(pool)
}

/// One migrated file in `dir`, opened through the production pool: for tests
/// that need several connections at once (races, locks), which the
/// single-connection `sea_test_db` cannot give.
#[cfg(any(test, feature = "test-support"))]
pub async fn file_test_db(dir: &Path) -> Db {
    #[cfg(feature = "postgres")]
    if migration::pg::url().is_some() {
        return migration::pg::fresh(8).await;
    }
    let path = dir.join("shared.sqlite");
    bridge::migrate_file(&path)
        .await
        .expect("failed to migrate the test database file");
    open(&path).await.expect("failed to open the test database file")
}

/// Runs one raw statement on the pool, for tests that need to break the
/// schema under a loader (`DROP TABLE preferences`) and nothing else. The
/// sealed connection is reachable only from inside `crate::db`, which is why
/// this lives here rather than beside the test that wants it.
#[cfg(any(test, feature = "test-support"))]
pub async fn execute_for_tests(db: &Db, sql: &str) -> Result<(), DbErr> {
    use sea_orm::ConnectionTrait;

    use self::cap::sealed::Access;

    db.conn()?.execute_unprepared(sql).await?;
    Ok(())
}

/// Makes writes to `messages` fail, for tests of what a refused write does to
/// a turn. SQLite has `PRAGMA query_only` and no `ADD CONSTRAINT`; PostgreSQL
/// has the constraint and no pragma. Both spellings live here so the test only
/// states intent. `NOT VALID` avoids rejecting rows already written.
#[cfg(any(test, feature = "test-support"))]
pub async fn refuse_message_writes_for_tests(db: &Db, refuse: bool) -> Result<(), DbErr> {
    use sea_orm::{ConnectionTrait, DbBackend};

    use self::cap::sealed::Access;

    let conn = db.conn()?;
    let sql = match (conn.get_database_backend(), refuse) {
        (DbBackend::Postgres, true) => {
            "ALTER TABLE messages ADD CONSTRAINT refuse_writes_for_tests CHECK (false) NOT VALID"
        }
        (DbBackend::Postgres, false) => "ALTER TABLE messages DROP CONSTRAINT refuse_writes_for_tests",
        (_, true) => "PRAGMA query_only=ON",
        (_, false) => "PRAGMA query_only=OFF",
    };
    conn.execute_unprepared(sql).await?;
    Ok(())
}

/// Makes an insert of a `tool` row into `messages` fail and leaves every other
/// role alone, for the test of what a lost tool result does to a turn.
#[cfg(any(test, feature = "test-support"))]
pub async fn refuse_tool_message_rows_for_tests(db: &Db) -> Result<(), DbErr> {
    use sea_orm::{ConnectionTrait, DbBackend};

    use self::cap::sealed::Access;

    let conn = db.conn()?;
    let sql = match conn.get_database_backend() {
        DbBackend::Postgres => {
            "ALTER TABLE messages ADD CONSTRAINT refuse_tool_rows_for_tests CHECK (role <> 'tool') NOT VALID"
        }
        _ => {
            "CREATE TRIGGER refuse_tool_rows_for_tests BEFORE INSERT ON messages \
             WHEN NEW.role = 'tool' \
             BEGIN SELECT RAISE(ABORT, 'refused'); END"
        }
    };
    conn.execute_unprepared(sql).await?;
    Ok(())
}

#[cfg(test)]
mod tests;
