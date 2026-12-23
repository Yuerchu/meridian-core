//! What the shared-pool tests ask PostgreSQL directly. The statements are here
//! because native SQL stays under `db/sql.rs` and `db/sea/migration/`.

use sqlx::{AssertSqlSafe, Connection, PgPool, Row};

use crate::db::sea::pg_pool::SharedPgPool;
use crate::db::sql::POSTGRES_WRITER_LOCK;

/// The key as [`POSTGRES_WRITER_LOCK`] computes it, for the statements below;
/// `the_writer_lock_key_is_fixed_by_the_schema_name` holds the constant itself
/// to a value.
const KEY: &str = "pg_catalog.hashtextextended('meridian_writer:' || $1, 0)";

/// A 64-bit advisory key as `pg_locks` shows it, split over two columns.
const HELD_KEY: &str = "((classid::bigint << 32) | objid::bigint)";

fn code(error: sqlx::Error) -> String {
    error
        .as_database_error()
        .and_then(|e| e.code())
        .map(|c| c.into_owned())
        .unwrap_or_else(|| panic!("not a database error: {error}"))
}

pub async fn search_path(pool: &SharedPgPool) -> String {
    sqlx::query_scalar("SELECT pg_catalog.current_setting('search_path')")
        .fetch_one(pool.sqlx())
        .await
        .unwrap()
}

pub async fn backend_pid(pool: &SharedPgPool) -> i32 {
    sqlx::query_scalar("SELECT pg_catalog.pg_backend_pid()")
        .fetch_one(pool.sqlx())
        .await
        .unwrap()
}

/// Reads `preferences` without naming a schema; the SQLSTATE when refused.
pub async fn unscoped_read(pool: &SharedPgPool) -> Result<i64, String> {
    sqlx::query_scalar("SELECT count(*) FROM preferences")
        .fetch_one(pool.sqlx())
        .await
        .map_err(code)
}

/// Creates a table without naming a schema; the SQLSTATE when refused.
pub async fn unscoped_create(pool: &SharedPgPool) -> Result<(), String> {
    sqlx::query("CREATE TABLE probe_unscoped (id int)")
        .execute(pool.sqlx())
        .await
        .map(|_| ())
        .map_err(code)
}

/// What PostgreSQL sends along with its answers, as sqlx logs it.
#[derive(Clone, Default)]
pub struct Notices(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl Notices {
    pub fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

impl std::io::Write for Notices {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Collects this thread's notices until the guard is dropped.
pub fn capture_notices() -> (Notices, tracing::subscriber::DefaultGuard) {
    let notices = Notices::default();
    let writer = notices.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_env_filter("sqlx::postgres::notice=info")
        .with_writer(move || writer.clone())
        .finish();
    (notices, tracing::subscriber::set_default(subscriber))
}

/// A transaction sqlx does not know of.
pub async fn begin_behind_sqlx(conn: &mut sqlx::PgConnection) {
    sqlx::raw_sql("BEGIN").execute(conn).await.unwrap();
}

/// The session state one borrower could leave for the next, as it is now.
#[derive(Debug, PartialEq, Eq)]
pub struct Session {
    pub search_path: String,
    pub statement_timeout: String,
    pub session_replication_role: String,
    pub session_user: String,
    pub current_user: String,
    pub has_temp_tables: bool,
    pub advisory_locks: i64,
    pub named_statements: i64,
}

pub async fn session(pool: &SharedPgPool) -> Session {
    session_of(pool.sqlx()).await
}

pub async fn session_of(pool: &PgPool) -> Session {
    let row = sqlx::query(
        "SELECT pg_catalog.current_setting('search_path') AS search_path, \
                pg_catalog.current_setting('statement_timeout') AS statement_timeout, \
                pg_catalog.current_setting('session_replication_role') AS session_replication_role, \
                session_user::text AS session_user, \
                current_user::text AS current_user, \
                EXISTS (SELECT 1 FROM pg_catalog.pg_class \
                        WHERE relnamespace = pg_catalog.pg_my_temp_schema()) AS has_temp_tables, \
                (SELECT count(*) FROM pg_catalog.pg_locks \
                 WHERE locktype = 'advisory' AND pid = pg_catalog.pg_backend_pid()) AS advisory_locks, \
                (SELECT count(*) FROM pg_catalog.pg_prepared_statements WHERE from_sql) AS named_statements",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    Session {
        search_path: row.get("search_path"),
        statement_timeout: row.get("statement_timeout"),
        session_replication_role: row.get("session_replication_role"),
        session_user: row.get("session_user"),
        current_user: row.get("current_user"),
        has_temp_tables: row.get("has_temp_tables"),
        advisory_locks: row.get("advisory_locks"),
        named_statements: row.get("named_statements"),
    }
}

/// What a host's own query can leave on a connection it gives back.
#[derive(Clone, Copy, Debug)]
pub enum Leftover {
    SearchPath,
    ReplicationRole,
    Role,
    SessionAuthorization,
    TemporaryTable,
    WriterLock,
    NamedStatement,
    OpenTransaction,
    FailedTransaction,
}

impl Leftover {
    pub const ALL: [Self; 9] = [
        Self::SearchPath,
        Self::ReplicationRole,
        Self::Role,
        Self::SessionAuthorization,
        Self::TemporaryTable,
        Self::WriterLock,
        Self::NamedStatement,
        Self::OpenTransaction,
        Self::FailedTransaction,
    ];
}

/// Borrows a connection, leaves `left` on it and gives it back. `mine` is a
/// schema the leftover points at, `theirs` the one it could harm.
pub async fn leave(pool: &SharedPgPool, left: Leftover, mine: &str, theirs: &str) {
    let sql = match left {
        Leftover::SearchPath => format!("SET search_path = {mine}"),
        Leftover::ReplicationRole => "SET session_replication_role = replica".into(),
        Leftover::Role => "SET ROLE pg_monitor".into(),
        Leftover::SessionAuthorization => "SET SESSION AUTHORIZATION pg_monitor".into(),
        Leftover::TemporaryTable => {
            "CREATE TEMPORARY TABLE preferences (key text, value text, updated_at bigint)".into()
        }
        Leftover::WriterLock => {
            format!(
                "SELECT pg_catalog.pg_advisory_lock({})",
                KEY.replace("$1", &format!("'{theirs}'"))
            )
        }
        Leftover::NamedStatement => format!("PREPARE whose AS SELECT value FROM {mine}.preferences"),
        Leftover::OpenTransaction => format!("BEGIN; {}", leftover_row(theirs)),
        Leftover::FailedTransaction => format!("BEGIN; {}; SELECT 1 / 0", leftover_row(theirs)),
    };
    let mut conn = pool.sqlx().acquire().await.unwrap();
    let ran = sqlx::raw_sql(AssertSqlSafe(sql)).execute(&mut *conn).await;
    assert_eq!(ran.is_err(), matches!(left, Leftover::FailedTransaction), "{ran:?}");
    // Round trip, so that what follows is the state after `sql` and not a race.
    conn.ping().await.unwrap();
}

fn leftover_row(schema: &str) -> String {
    format!("INSERT INTO {schema}.preferences (key, value, updated_at) VALUES ('leftover', 'x', 1)")
}

/// Whether the row an abandoned transaction wrote was committed by anybody.
pub async fn leftover_row_exists(pool: &SharedPgPool, schema: &str) -> bool {
    sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT EXISTS (SELECT 1 FROM {schema}.preferences WHERE key = 'leftover')"
    )))
    .fetch_one(pool.sqlx())
    .await
    .unwrap()
}

/// Takes a schema's writer lock as another process would, until the returned
/// transaction ends.
pub async fn hold_writer_lock(pool: &SharedPgPool, schema: &str) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let mut tx = pool.sqlx().begin().await.unwrap();
    sqlx::query(POSTGRES_WRITER_LOCK)
        .bind(schema)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx
}

/// Runs the lock statement `Db::write` runs and reads back which advisory keys
/// this backend holds, so the pin covers the statement and not a copy of it.
pub async fn keys_taken_by_the_writer_lock(pool: &SharedPgPool, schema: &str) -> Vec<i64> {
    let mut tx = pool.sqlx().begin().await.unwrap();
    sqlx::query(POSTGRES_WRITER_LOCK)
        .bind(schema)
        .execute(&mut *tx)
        .await
        .unwrap();
    let keys = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {HELD_KEY} FROM pg_catalog.pg_locks \
         WHERE locktype = 'advisory' AND granted AND pid = pg_catalog.pg_backend_pid()"
    )))
    .fetch_all(&mut *tx)
    .await
    .unwrap();
    tx.rollback().await.unwrap();
    keys
}

/// Whether another session could take this schema's writer lock now.
pub async fn writer_lock_is_free(pool: &SharedPgPool, schema: &str) -> bool {
    sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT pg_catalog.pg_try_advisory_xact_lock({KEY})"
    )))
    .bind(schema)
    .fetch_one(pool.sqlx())
    .await
    .unwrap()
}

/// Returns once PostgreSQL shows `count` sessions queued on this schema's
/// writer lock.
pub async fn until_writers_wait(pool: &SharedPgPool, schema: &str, count: i64) {
    for _ in 0..200 {
        let waiting: i64 = sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT count(*) FROM pg_catalog.pg_locks \
             WHERE locktype = 'advisory' AND NOT granted AND {HELD_KEY} = {KEY}"
        )))
        .bind(schema)
        .fetch_one(pool.sqlx())
        .await
        .unwrap();
        if waiting >= count {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("fewer than {count} writers queued on {schema}");
}
