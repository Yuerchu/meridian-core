//! One PostgreSQL pool for a whole instance, and a [`Db`] per user schema on it.
//!
//! A pool per user schema made backend processes and their memory grow with
//! the number of active users: about fifty of them reached PostgreSQL's
//! default `max_connections` (the 2026-12-19 measurement in the server plan).
//! Here every user borrows from one pool and the schema travels with the
//! transaction instead of the connection.
//!
//! What keeps that safe is the default. A connection from this pool starts
//! with `search_path = pg_catalog` and nothing else, so a statement that runs
//! without a scope finds no core table at all (`42P01`), and an unqualified
//! `CREATE` has nowhere to go (`3F000`). A scope is set only with
//! `SET LOCAL` semantics (`db::sql::scope_postgres`), which the transaction's
//! end undoes whether it committed or not. There is no state on a connection
//! that one user could leave behind for the next.
//!
//! Migrations do not run here. They create objects, and the migrator expects a
//! connection whose session `search_path` already names the target schema:
//! [`SharedPgPool::migration_connection`] opens one for that and nothing else.

use std::sync::Arc;

use sea_orm::{DatabaseConnection, DbErr, SqlxPostgresConnector};
use sqlx::PgPool;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};

use super::cap::Db;
use crate::db::POOL_ACQUIRE_TIMEOUT;

/// What a connection's `search_path` is outside any scope.
const UNSCOPED_SEARCH_PATH: &str = "pg_catalog";

/// The instance-wide pool. Cheap to clone.
#[derive(Clone, Debug)]
pub struct SharedPgPool {
    sea: DatabaseConnection,
    sqlx: PgPool,
}

impl SharedPgPool {
    /// Opens the pool with at most `max` connections.
    ///
    /// `options` may carry anything else the host wants on every session
    /// (`statement_timeout`, an application name); `search_path` is set last
    /// and so wins over one the host passed.
    pub async fn connect(options: PgConnectOptions, max: u32) -> Result<Self, DbErr> {
        let options = options.options([("search_path", UNSCOPED_SEARCH_PATH)]);
        let sqlx = PgPoolOptions::new()
            .max_connections(max.max(1))
            .acquire_timeout(POOL_ACQUIRE_TIMEOUT)
            .connect_with(options)
            .await
            .map_err(connection_error)?;
        let sea = SqlxPostgresConnector::from_sqlx_postgres_pool(sqlx.clone());
        Ok(Self { sea, sqlx })
    }

    /// The same pool, for a host's own queries. Every one of them has to name
    /// its schema: unqualified, it sees only `pg_catalog`.
    pub fn sqlx(&self) -> &PgPool {
        &self.sqlx
    }

    /// A [`Db`] for one user schema on this pool.
    ///
    /// Only the name is checked here, not that the schema exists: the first
    /// statement says so if it does not.
    pub fn scoped(&self, schema: &str) -> Result<Db, DbErr> {
        let schema = checked_schema_name(schema)?;
        Ok(Db::scoped_postgres(self.sea.clone(), Arc::from(schema)))
    }

    /// A one-connection pool whose session `search_path` is `schema`, for
    /// running `migration::pg::migrate` on it. The caller closes it when the
    /// migration is done; it is not part of this pool and not counted in it.
    pub async fn migration_connection(&self, schema: &str) -> Result<DatabaseConnection, DbErr> {
        let schema = checked_schema_name(schema)?;
        let options = (*self.sqlx.connect_options())
            .clone()
            .options([("search_path", schema)]);
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(POOL_ACQUIRE_TIMEOUT)
            .connect_with(options)
            .await
            .map_err(connection_error)?;
        Ok(SqlxPostgresConnector::from_sqlx_postgres_pool(pool))
    }
}

/// A schema name this module will put on a `search_path`: what PostgreSQL
/// accepts unquoted, lower case, within its 63-byte identifier limit. The
/// value is bound and quoted where it is used; this keeps a name that would
/// need quoting from being a name at all.
fn checked_schema_name(schema: &str) -> Result<&str, DbErr> {
    let mut chars = schema.chars();
    let first_ok = chars.next().is_some_and(|c| c.is_ascii_lowercase() || c == '_');
    let rest_ok = chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if first_ok && rest_ok && schema.len() <= 63 && schema != UNSCOPED_SEARCH_PATH && schema != "public" {
        Ok(schema)
    } else {
        Err(DbErr::Custom(format!("not a user schema name: {schema:?}")))
    }
}

fn connection_error(error: sqlx::Error) -> DbErr {
    DbErr::Conn(sea_orm::RuntimeErr::SqlxError(error.into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::sea::migration::pg::{TableSet, fresh_schema, shared, url};
    use crate::db::sea::ops::preference;

    async fn search_path(pool: &SharedPgPool) -> String {
        sqlx::query_scalar::<_, String>("SELECT pg_catalog.current_setting('search_path')")
            .fetch_one(pool.sqlx())
            .await
            .unwrap()
    }

    /// The whole point of the shared pool, on its narrowest case: one
    /// connection, two users, the same statements alternating on it, through
    /// a transaction and straight off the pool. Each sees only its own row.
    /// PostgreSQL re-plans a prepared statement when `search_path` changes, so
    /// the statement cache sqlx keeps on the connection cannot carry one
    /// user's table into the other's query; this is where that is checked.
    #[tokio::test]
    async fn two_users_on_one_connection_each_see_only_their_own_rows() {
        if url().is_none() {
            return;
        }
        let pool = shared(1).await;
        let a = pool.scoped(&fresh_schema(TableSet::Server).await).unwrap();
        let b = pool.scoped(&fresh_schema(TableSet::Server).await).unwrap();

        for round in 0..3 {
            let (va, vb) = (format!("a{round}"), format!("b{round}"));
            a.write(async |tx| preference::set(tx, "who", &va, 1).await)
                .await
                .unwrap();
            b.write(async |tx| preference::set(tx, "who", &vb, 1).await)
                .await
                .unwrap();
            // Off the pool: one statement, its own scoped transaction.
            assert_eq!(preference::get(&a, "who").await.unwrap().as_deref(), Some(va.as_str()));
            assert_eq!(preference::get(&b, "who").await.unwrap().as_deref(), Some(vb.as_str()));
            // Inside a read transaction.
            let seen = a.read(async |tx| preference::get(tx, "who").await).await.unwrap();
            assert_eq!(seen.as_deref(), Some(va.as_str()));
            let seen = b.read(async |tx| preference::get(tx, "who").await).await.unwrap();
            assert_eq!(seen.as_deref(), Some(vb.as_str()));
        }
    }

    /// Outside a scope a connection sees no core table, so a statement that
    /// escapes it fails rather than finding somebody's data.
    #[tokio::test]
    async fn an_unscoped_statement_finds_no_table() {
        if url().is_none() {
            return;
        }
        let pool = shared(1).await;
        pool.scoped(&fresh_schema(TableSet::Server).await).unwrap();
        let error = sqlx::query("SELECT count(*) FROM preferences")
            .fetch_one(pool.sqlx())
            .await
            .expect_err("an unscoped query found a preferences table");
        let code = error.as_database_error().and_then(|e| e.code()).map(|c| c.into_owned());
        assert_eq!(code.as_deref(), Some("42P01"), "{error}");
        assert_eq!(search_path(&pool).await, "pg_catalog");
    }

    /// The scope ends with the transaction, whichever way it ends, and with
    /// the one-statement transaction a pool read opens.
    #[tokio::test]
    async fn the_scope_ends_with_the_transaction() {
        if url().is_none() {
            return;
        }
        let pool = shared(1).await;
        let db = pool.scoped(&fresh_schema(TableSet::Server).await).unwrap();

        db.write(async |tx| preference::set(tx, "k", "v", 1).await)
            .await
            .unwrap();
        assert_eq!(search_path(&pool).await, "pg_catalog", "after a commit");

        let refused: Result<(), DbErr> = db
            .write(async |tx| {
                preference::set(tx, "k", "w", 2).await?;
                Err(DbErr::Custom("roll back".into()))
            })
            .await;
        assert!(refused.is_err());
        assert_eq!(search_path(&pool).await, "pg_catalog", "after a rollback");
        assert_eq!(preference::get(&db, "k").await.unwrap().as_deref(), Some("v"));

        db.read(async |tx| preference::get(tx, "k").await).await.unwrap();
        assert_eq!(search_path(&pool).await, "pg_catalog", "after a read");
        preference::get(&db, "k").await.unwrap();
        assert_eq!(search_path(&pool).await, "pg_catalog", "after a pool read");
    }

    /// The writer lock's key is computed by PostgreSQL from the schema name,
    /// so it is the same in every process and every build. Pinned, so a
    /// change to the text it hashes is a decision and not an accident: two
    /// builds that disagree here would both write at once during an upgrade.
    #[tokio::test]
    async fn the_writer_lock_key_is_fixed_by_the_schema_name() {
        if url().is_none() {
            return;
        }
        let pool = shared(1).await;
        let key: i64 = sqlx::query_scalar("SELECT pg_catalog.hashtextextended('meridian_writer:' || $1, 0)")
            .bind("u_x")
            .fetch_one(pool.sqlx())
            .await
            .unwrap();
        assert_eq!(key, PINNED_WRITER_KEY_FOR_U_X);
        assert!(crate::db::sql::POSTGRES_WRITER_LOCK.contains("hashtextextended('meridian_writer:' || $1, 0)"));
    }

    const PINNED_WRITER_KEY_FOR_U_X: i64 = -4_583_310_453_849_312_568;

    /// Two `Db`s for one schema on two separate pools — two processes, in
    /// effect — still write one at a time.
    #[tokio::test]
    async fn writers_on_separate_pools_serialize_on_the_schema() {
        if url().is_none() {
            return;
        }
        let schema = fresh_schema(TableSet::Server).await;
        let first = shared(1).await.scoped(&schema).unwrap();
        let second = shared(1).await.scoped(&schema).unwrap();

        let (held_tx, held_rx) = tokio::sync::oneshot::channel::<()>();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let holder = tokio::spawn(async move {
            first
                .write(async |tx| {
                    preference::set(tx, "order", "first", 1).await?;
                    held_tx.send(()).unwrap();
                    release_rx.await.unwrap();
                    Ok::<_, DbErr>(())
                })
                .await
        });
        held_rx.await.unwrap();
        let waiting = tokio::spawn({
            let second = second.clone();
            async move {
                second
                    .write(async |tx| {
                        let before = preference::get(tx, "order").await?;
                        preference::set(tx, "order", "second", 2).await?;
                        Ok::<_, DbErr>(before)
                    })
                    .await
            }
        });
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(
            !waiting.is_finished(),
            "a second writer ran while the first held the schema"
        );
        release_tx.send(()).unwrap();
        holder.await.unwrap().unwrap();
        let before = waiting.await.unwrap().unwrap();
        assert_eq!(
            before.as_deref(),
            Some("first"),
            "the second writer did not see the first commit"
        );
    }

    #[test]
    fn only_plain_lower_case_names_are_schemas() {
        for good in ["u_abc", "t_0123", "_x"] {
            assert!(checked_schema_name(good).is_ok(), "{good}");
        }
        let long = "u".repeat(64);
        for bad in [
            "",
            "U_abc",
            "1abc",
            "u-abc",
            "u abc",
            "u\"abc",
            "u_abc,public",
            "pg_catalog",
            "public",
            long.as_str(),
        ] {
            assert!(checked_schema_name(bad).is_err(), "{bad:?}");
        }
    }
}
