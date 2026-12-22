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
    pub in_a_transaction: bool,
}

pub async fn session(pool: &SharedPgPool) -> Session {
    session_of(pool.sqlx()).await
}

pub async fn session_of(pool: &PgPool) -> Session {
    // The simple protocol, as in `reset_postgres_session`. A prepared statement
    // is parsed in one message and run in a later one, so its transaction is
    // always older than the statement and `in_a_transaction` would always hold.
    let row = sqlx::raw_sql(
        "SELECT pg_catalog.current_setting('search_path') AS search_path, \
                pg_catalog.current_setting('statement_timeout') AS statement_timeout, \
                pg_catalog.current_setting('session_replication_role') AS session_replication_role, \
                session_user::text AS session_user, \
                current_user::text AS current_user, \
                EXISTS (SELECT 1 FROM pg_catalog.pg_class \
                        WHERE relnamespace = pg_catalog.pg_my_temp_schema()) AS has_temp_tables, \
                (SELECT count(*) FROM pg_catalog.pg_locks \
                 WHERE locktype = 'advisory' AND pid = pg_catalog.pg_backend_pid()) AS advisory_locks, \
                pg_catalog.transaction_timestamp() <> pg_catalog.statement_timestamp() AS in_a_transaction",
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
        in_a_transaction: row.get("in_a_transaction"),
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
    OpenTransaction,
}

impl Leftover {
    pub const ALL: [Self; 7] = [
        Self::SearchPath,
        Self::ReplicationRole,
        Self::Role,
        Self::SessionAuthorization,
        Self::TemporaryTable,
        Self::WriterLock,
        Self::OpenTransaction,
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
        Leftover::OpenTransaction => format!("BEGIN; SET LOCAL search_path = {mine}"),
    };
    let mut conn = pool.sqlx().acquire().await.unwrap();
    sqlx::raw_sql(AssertSqlSafe(sql)).execute(&mut *conn).await.unwrap();
    // Round trip, so that what follows is the state after `sql` and not a race.
    conn.ping().await.unwrap();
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

/// Returns once PostgreSQL shows a session queued on this schema's writer lock.
pub async fn until_a_writer_waits(pool: &SharedPgPool, schema: &str) {
    let waits = async |pool: &PgPool| -> bool {
        sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_locks \
             WHERE locktype = 'advisory' AND NOT granted AND {HELD_KEY} = {KEY})"
        )))
        .bind(schema)
        .fetch_one(pool)
        .await
        .unwrap()
    };
    for _ in 0..200 {
        if waits(pool.sqlx()).await {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("no writer queued on {schema}");
}
