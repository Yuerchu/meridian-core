//! What the shared-pool tests ask PostgreSQL directly. The statements are here
//! because native SQL stays under `db/sql.rs` and `db/sea/migration/`.

use sqlx::{AssertSqlSafe, PgPool};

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

/// A host that sets the session's `search_path` and gives the connection back.
pub async fn leave_search_path(pool: &SharedPgPool, schema: &str) {
    sqlx::query("SELECT pg_catalog.set_config('search_path', $1, false)")
        .bind(schema)
        .execute(pool.sqlx())
        .await
        .unwrap();
}

/// A host that makes a temporary `preferences` and gives the connection back.
pub async fn leave_temporary_preferences(pool: &SharedPgPool) {
    sqlx::query("CREATE TEMPORARY TABLE preferences (key text, value text, updated_at bigint)")
        .execute(pool.sqlx())
        .await
        .unwrap();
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
