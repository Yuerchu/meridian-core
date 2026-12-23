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
//! `CREATE` aims at `pg_catalog`, which PostgreSQL refuses (`42501`). A scope is
//! set only with `SET LOCAL` semantics (`db::sql::scope_postgres`), which the
//! transaction's end undoes whether it committed or not.
//!
//! A host's own queries go through [`SharedPgPool::sqlx`] and are not held to
//! that: a session-level `SET`, a role, a temporary table or an advisory lock
//! would outlive the borrower. So every connection has its session reset as it
//! comes back (`db::sql::reset_postgres_session`), and is closed if that fails
//! or takes too long.
//!
//! One pool also means one user could take all of it. Writers of one schema
//! run one at a time, and each would wait for its turn holding a connection, so
//! `Db::write` queues them before they borrow one.
//!
//! Migrations do not run here. They create objects, and the migrator expects a
//! connection whose session `search_path` already names the target schema:
//! [`SharedPgPool::migration_connection`] opens one for that and nothing else.

use std::sync::Arc;
use std::time::Duration;

use sea_orm::{DatabaseConnection, DbErr, SqlxPostgresConnector};
use sqlx::PgPool;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};

use super::cap::Db;
use crate::db::POOL_ACQUIRE_TIMEOUT;
use crate::db::sql::reset_postgres_session;

/// How long a returned connection may take to become clean.
///
/// A borrower that was cancelled in the middle of a query leaves it running, and
/// the reset cannot start before it ends. Until then the connection counts
/// against the pool, so a few cancelled waits for a lock would take it all.
/// Closing it frees the place at once; the server ends the query by its own
/// `lock_timeout` or `statement_timeout`.
const RESET_TIMEOUT: Duration = Duration::from_secs(1);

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
    ///
    /// Do set a `statement_timeout`. Closing a connection whose query was
    /// cancelled frees its place here and not on the server, and for a read
    /// that setting is all that ends the query there. A `lock_timeout` is
    /// replaced inside `Db::write` by its own.
    pub async fn connect(options: PgConnectOptions, max: u32) -> Result<Self, DbErr> {
        let options = options.options([("search_path", UNSCOPED_SEARCH_PATH)]);
        let sqlx = PgPoolOptions::new()
            .max_connections(max.max(1))
            .acquire_timeout(POOL_ACQUIRE_TIMEOUT)
            // `Ok(false)` and an error both close the connection.
            .after_release(|conn, _| {
                Box::pin(async move {
                    tokio::time::timeout(RESET_TIMEOUT, reset_postgres_session(conn))
                        .await
                        .map_err(|_| sqlx::Error::PoolTimedOut)?
                })
            })
            .connect_with(options)
            .await
            .map_err(connection_error)?;
        let sea = SqlxPostgresConnector::from_sqlx_postgres_pool(sqlx.clone());
        Ok(Self { sea, sqlx })
    }

    /// The same pool, for a host's own queries. Every one of them has to name
    /// its schema: unqualified, it sees only `pg_catalog`. Session state set on
    /// a connection lasts until it is returned, and no longer.
    ///
    /// Not for `DISCARD ALL` or `DEALLOCATE ALL`: they drop the prepared
    /// statements sqlx still has cached, and each of those then fails once
    /// (`26000`) before sqlx prepares it again.
    pub fn sqlx(&self) -> &PgPool {
        &self.sqlx
    }

    /// A [`Db`] for one user schema on this pool.
    ///
    /// Only the name is checked here, not that the schema exists: the first
    /// statement says so if it does not.
    ///
    /// Keep one per schema and clone it. Clones share the queue their writers
    /// wait in; two `Db`s made here for the same schema still write one at a
    /// time, but the second waits holding a connection.
    pub fn scoped(&self, schema: &str) -> Result<Db, DbErr> {
        let schema = checked_schema_name(schema)?;
        Ok(Db::scoped_postgres(self.sea.clone(), Arc::from(schema)))
    }

    /// A one-connection pool whose session `search_path` is `schema`, for
    /// running `migration::pg::migrate` on it. The caller closes it when the
    /// migration is done; it is not part of this pool and not counted in it.
    ///
    /// A `statement_timeout` the host set for its queries does not apply here:
    /// it bounds what one request may cost, and DDL that rewrites a large table
    /// or waits for a lock would be cut off half way through an upgrade.
    pub async fn migration_connection(&self, schema: &str) -> Result<DatabaseConnection, DbErr> {
        let schema = checked_schema_name(schema)?;
        let options = (*self.sqlx.connect_options())
            .clone()
            .options([("search_path", schema), ("statement_timeout", "0")]);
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
/// need quoting from being a name at all. The schemas every session can reach
/// are refused too: `pg_…` (PostgreSQL reserves the prefix, and `pg_temp` is
/// the session's own), `information_schema` and `public`.
fn checked_schema_name(schema: &str) -> Result<&str, DbErr> {
    let mut chars = schema.chars();
    let first_ok = chars.next().is_some_and(|c| c.is_ascii_lowercase() || c == '_');
    let rest_ok = chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    let system = schema.starts_with("pg_") || matches!(schema, "information_schema" | "public");
    if first_ok && rest_ok && schema.len() <= 63 && !system {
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
    use crate::db::sea::migration::pg::{TableSet, fresh_schema, shared, shared_with_defaults, url};
    use crate::db::sea::migration::pg_probe as probe;
    use crate::db::sea::ops::preference;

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
        assert_eq!(probe::unscoped_read(&pool).await, Err("42P01".into()));
        // The module's claim about an unqualified CREATE, as a superuser too.
        assert_eq!(probe::unscoped_create(&pool).await, Err("42501".into()));
        assert_eq!(probe::search_path(&pool).await, "pg_catalog");
    }

    /// Nothing a host's own query leaves on the session reaches the next
    /// borrower. One connection, so the next borrower would get exactly it.
    #[tokio::test]
    async fn session_state_does_not_reach_the_next_borrower() {
        if url().is_none() {
            return;
        }
        let pool = shared_with_defaults(1, &[("statement_timeout", "54321")]).await;
        let schema_a = fresh_schema(TableSet::Server).await;
        let schema_b = fresh_schema(TableSet::Server).await;
        let b = pool.scoped(&schema_b).unwrap();
        b.write(async |tx| preference::set(tx, "who", "b", 1).await)
            .await
            .unwrap();
        let observer = shared(1).await;
        let clean = probe::session(&pool).await;
        assert_eq!(clean.search_path, "pg_catalog");
        assert_eq!(clean.statement_timeout, "54321ms");

        for left in probe::Leftover::ALL {
            probe::leave(&pool, left, &schema_a, &schema_b).await;
            // First of all, before a refused statement could abort what is left:
            // the next borrower's commit commits nothing of the last one's.
            b.write(async |tx| preference::set(tx, "after", "b", 1).await)
                .await
                .unwrap();
            assert!(!probe::leftover_row_exists(&observer, &schema_b).await, "{left:?}");
            assert_eq!(probe::session(&pool).await, clean, "{left:?}");
            assert_eq!(probe::unscoped_read(&pool).await, Err("42P01".into()), "{left:?}");
            assert!(probe::writer_lock_is_free(&observer, &schema_b).await, "{left:?}");
            assert_eq!(
                preference::get(&b, "who").await.unwrap().as_deref(),
                Some("b"),
                "{left:?}"
            );
        }
    }

    /// An ordinary release gives PostgreSQL nothing to warn about. Its warnings
    /// go to the server's log, and one per release would fill the disk.
    #[tokio::test]
    async fn an_ordinary_release_leaves_nothing_in_the_server_log() {
        if url().is_none() {
            return;
        }
        // Named, so that a server which keeps warnings from clients by default
        // does not hide them from this test.
        let pool = shared_with_defaults(1, &[("client_min_messages", "warning")]).await;
        let mut conn = pool.sqlx().acquire().await.unwrap();
        let (warnings, _capture) = probe::capture_notices();

        assert!(reset_postgres_session(&mut conn).await.unwrap());
        assert_eq!(warnings.text(), "");

        // The capture does see them: this one is worth its line in the log.
        probe::begin_behind_sqlx(&mut conn).await;
        assert_eq!(warnings.text(), "");
        assert!(reset_postgres_session(&mut conn).await.unwrap());
        assert!(warnings.text().contains("WARN"), "{}", warnings.text());
    }

    /// The reset keeps the connection: closing one per release would make the
    /// pool a queue for new connections.
    #[tokio::test]
    async fn an_ordinary_release_keeps_the_connection() {
        if url().is_none() {
            return;
        }
        let pool = shared(1).await;
        let db = pool.scoped(&fresh_schema(TableSet::Server).await).unwrap();
        let backend = probe::backend_pid(&pool).await;
        db.write(async |tx| preference::set(tx, "k", "v", 1).await)
            .await
            .unwrap();
        preference::get(&db, "k").await.unwrap();
        assert_eq!(probe::backend_pid(&pool).await, backend);
    }

    /// Writers of one schema wait for each other before they borrow, so a user
    /// whose writes pile up cannot take the connections others need.
    #[tokio::test]
    async fn queued_writers_do_not_hold_connections() {
        if url().is_none() {
            return;
        }
        let pool = shared(2).await;
        let busy = pool.scoped(&fresh_schema(TableSet::Server).await).unwrap();
        let other = pool.scoped(&fresh_schema(TableSet::Server).await).unwrap();

        let (held_tx, held_rx) = tokio::sync::oneshot::channel::<()>();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let holder = tokio::spawn({
            let busy = busy.clone();
            async move {
                busy.write(async |tx| {
                    preference::set(tx, "n", "0", 1).await?;
                    held_tx.send(()).unwrap();
                    release_rx.await.unwrap();
                    Ok::<_, DbErr>(())
                })
                .await
            }
        });
        held_rx.await.unwrap();
        let queued = (0..4)
            .map(|n| {
                let busy = busy.clone();
                tokio::spawn(async move {
                    busy.write(async |tx| preference::set(tx, "n", &n.to_string(), 2).await)
                        .await
                })
            })
            .collect::<Vec<_>>();
        // One connection is held and one is left. Every round has to get it; a
        // queued writer that took it would keep it until the release below.
        for round in 0..20 {
            other
                .write(async |tx| preference::set(tx, "r", &round.to_string(), 1).await)
                .await
                .unwrap_or_else(|error| panic!("round {round}: {error}"));
        }
        assert!(queued.iter().all(|writer| !writer.is_finished()));
        release_tx.send(()).unwrap();
        holder.await.unwrap().unwrap();
        for writer in queued {
            writer.await.unwrap().unwrap();
        }
    }

    /// A writer that waits for another process gives up, as on SQLite.
    #[tokio::test]
    async fn a_writer_does_not_wait_for_the_lock_forever() {
        if url().is_none() {
            return;
        }
        let schema = fresh_schema(TableSet::Server).await;
        let elsewhere = shared(1).await;
        let held = probe::hold_writer_lock(&elsewhere, &schema).await;
        let db = shared(1).await.scoped(&schema).unwrap();
        let limit = Duration::from_millis(u64::from(crate::db::BUSY_TIMEOUT_MS)) + Duration::from_secs(3);
        let refused = tokio::time::timeout(limit, db.write(async |tx| preference::set(tx, "k", "v", 1).await))
            .await
            .expect("still waiting for the lock");
        let error = refused.expect_err("wrote without the lock").to_string();
        assert!(error.contains("lock timeout"), "{error}");
        held.rollback().await.unwrap();
        db.write(async |tx| preference::set(tx, "k", "v", 1).await)
            .await
            .unwrap();
    }

    /// Writers cancelled while they wait on another process give their
    /// connections back long before the server stops waiting for them.
    #[tokio::test]
    async fn cancelled_writers_do_not_keep_the_pool() {
        if url().is_none() {
            return;
        }
        let busy_schema = fresh_schema(TableSet::Server).await;
        let elsewhere = shared(1).await;
        let held = probe::hold_writer_lock(&elsewhere, &busy_schema).await;
        let observer = shared(1).await;
        let pool = shared(2).await;
        let busy = pool.scoped(&busy_schema).unwrap();
        let other = pool.scoped(&fresh_schema(TableSet::Server).await).unwrap();

        for queued in 1..=2 {
            let writer = tokio::spawn({
                let busy = busy.clone();
                async move { busy.write(async |tx| preference::set(tx, "k", "v", 1).await).await }
            });
            probe::until_writers_wait(&observer, &busy_schema, queued).await;
            writer.abort();
            assert!(writer.await.unwrap_err().is_cancelled());
        }
        let limit = RESET_TIMEOUT + Duration::from_secs(2);
        assert!(limit < Duration::from_millis(u64::from(crate::db::BUSY_TIMEOUT_MS)));
        tokio::time::timeout(limit, other.write(async |tx| preference::set(tx, "k", "v", 1).await))
            .await
            .expect("cancelled writers still hold every connection")
            .unwrap();
        held.rollback().await.unwrap();
    }

    /// The host's `statement_timeout` is for its queries, not for migrations.
    #[tokio::test]
    async fn a_migration_connection_has_no_statement_timeout() {
        if url().is_none() {
            return;
        }
        let pool = shared_with_defaults(1, &[("statement_timeout", "54321")]).await;
        let schema = fresh_schema(TableSet::Server).await;
        let conn = pool.migration_connection(&schema).await.unwrap();
        let session = probe::session_of(conn.get_postgres_connection_pool()).await;
        assert_eq!(session.search_path, schema);
        assert_eq!(session.statement_timeout, "0");
        conn.close().await.unwrap();
    }

    /// `scope_postgres` on its own, where no reset on release can undo a
    /// setting that outlived the transaction.
    #[tokio::test]
    async fn a_scope_is_local_to_its_transaction() {
        use sea_orm::TransactionTrait;

        if url().is_none() {
            return;
        }
        let home = fresh_schema(TableSet::Server).await;
        let conn = shared(1).await.migration_connection(&home).await.unwrap();
        for commit in [true, false] {
            let tx = conn.begin().await.unwrap();
            crate::db::sql::scope_postgres(&tx, "u_elsewhere").await.unwrap();
            if commit {
                tx.commit().await.unwrap();
            } else {
                tx.rollback().await.unwrap();
            }
            let session = probe::session_of(conn.get_postgres_connection_pool()).await;
            assert_eq!(session.search_path, home, "commit: {commit}");
        }
        conn.close().await.unwrap();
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
        assert_eq!(probe::search_path(&pool).await, "pg_catalog", "after a commit");

        let refused: Result<(), DbErr> = db
            .write(async |tx| {
                preference::set(tx, "k", "w", 2).await?;
                Err(DbErr::Custom("roll back".into()))
            })
            .await;
        assert!(refused.is_err());
        assert_eq!(probe::search_path(&pool).await, "pg_catalog", "after a rollback");
        assert_eq!(preference::get(&db, "k").await.unwrap().as_deref(), Some("v"));

        db.read(async |tx| preference::get(tx, "k").await).await.unwrap();
        assert_eq!(probe::search_path(&pool).await, "pg_catalog", "after a read");
        preference::get(&db, "k").await.unwrap();
        assert_eq!(probe::search_path(&pool).await, "pg_catalog", "after a pool read");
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
        assert_eq!(
            probe::keys_taken_by_the_writer_lock(&pool, "u_x").await,
            [PINNED_WRITER_KEY_FOR_U_X]
        );
    }

    const PINNED_WRITER_KEY_FOR_U_X: i64 = -4_583_310_453_849_312_568;

    /// Two `Db`s for one schema on two separate pools — two processes, in
    /// effect — still write one at a time, and the second sees what the first
    /// committed. Once more on connections whose sessions default to
    /// REPEATABLE READ, where the second part only holds because `Db::write`
    /// names its isolation level.
    #[tokio::test]
    async fn writers_on_separate_pools_serialize_on_the_schema() {
        if url().is_none() {
            return;
        }
        for isolation in ["read committed", "repeatable read"] {
            let schema = fresh_schema(TableSet::Server).await;
            let other = fresh_schema(TableSet::Server).await;
            let observer = shared(1).await;
            let defaults = [("default_transaction_isolation", isolation)];
            let first = shared_with_defaults(1, &defaults).await.scoped(&schema).unwrap();
            let second = shared_with_defaults(1, &defaults).await.scoped(&schema).unwrap();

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
            assert!(!probe::writer_lock_is_free(&observer, &schema).await, "{isolation}");
            assert!(probe::writer_lock_is_free(&observer, &other).await, "{isolation}");

            let waiting = tokio::spawn(async move {
                second
                    .write(async |tx| {
                        let before = preference::get(tx, "order").await?;
                        preference::set(tx, "order", "second", 2).await?;
                        Ok::<_, DbErr>(before)
                    })
                    .await
            });
            // Not a sleep: PostgreSQL itself reports the second writer queued
            // on this schema's key.
            probe::until_writers_wait(&observer, &schema, 1).await;
            assert!(!waiting.is_finished(), "{isolation}");
            release_tx.send(()).unwrap();
            holder.await.unwrap().unwrap();
            let before = waiting.await.unwrap().unwrap();
            assert_eq!(
                before.as_deref(),
                Some("first"),
                "{isolation}: the second writer did not see the first commit"
            );
        }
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
            "pg_temp",
            "pg_toast",
            "information_schema",
            "public",
            long.as_str(),
        ] {
            assert!(checked_schema_name(bad).is_err(), "{bad:?}");
        }
    }
}
