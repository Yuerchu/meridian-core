//! What a piece of code is allowed to do to the database is written in its
//! argument type.
//!
//! SeaORM's `ConnectionTrait` carries `execute_unprepared` and friends, so any
//! value that hands one out can write. These wrappers hand one out only to code
//! inside `crate::db`, and only through [`sealed::Access`]:
//!
//! - [`Db`] — the pool. Reads on autocommit, and is where transactions start.
//! - [`ReadTx`] — `BEGIN DEFERRED`. Reads only; there is no way to write from it.
//! - [`WriteTx`] — `BEGIN IMMEDIATE`, or a SAVEPOINT inside one. The only thing
//!   a write op accepts.
//!
//! Why `IMMEDIATE` for every write, even a single statement: a deferred
//! transaction that has read takes the write lock only when it first writes,
//! and if another connection committed in between SQLite answers
//! `SQLITE_BUSY_SNAPSHOT` at once — `busy_timeout` does not apply. And a
//! SAVEPOINT cannot fix that from inside, because SeaORM drops the mode for a
//! nested begin (`transaction.rs`, depth ≠ 0). So a write can only start at the
//! top, as `IMMEDIATE`, or inside something that already holds the lock.
//!
//! The types stop one mistake at compile time: passing [`Db`] or [`ReadTx`] to a
//! write op. They cannot stop a closure from capturing the [`Db`] it was
//! started from and going back to the pool — which takes a second connection,
//! reads a snapshot the transaction cannot see, or waits on its own lock. In
//! test and debug builds every way back into the pool checks a task-local for an
//! open transaction and fails at once; the transaction-graph checker rejects the
//! capture statically.

use std::sync::Arc;
use std::time::{Duration, Instant};

use sea_orm::{
    ConnectionTrait, DatabaseConnection, DatabaseTransaction, DbBackend, DbErr, ExecResult, QueryResult,
    SqliteTransactionMode, Statement, TransactionOptions, TransactionTrait,
};

/// Warn when acquiring or holding a write transaction exceeds these durations,
/// so slow write paths surface with their own tracing span instead of only
/// showing up as `database is locked` in an unrelated caller.
const SLOW_WRITE_WAIT_MS: u128 = 500;
const SLOW_WRITE_HOLD_MS: u128 = 500;

/// Which kind of transaction the current task is inside, for the guard and its
/// message. Set for the duration of a [`Db::read`]/[`Db::write`] closure; a task
/// spawned from inside one does not inherit it, on purpose — a spawned task
/// that touches the database opens its own transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxMode {
    Read,
    Write,
}

tokio::task_local! {
    static ACTIVE_TX: TxMode;
}

/// Refuses a way back into the pool while this task has a transaction open.
fn refuse_inside_transaction(entry: &str) -> Result<(), DbErr> {
    if !cfg!(any(test, debug_assertions)) {
        return Ok(());
    }
    match ACTIVE_TX.try_with(|mode| *mode) {
        Ok(mode) => Err(DbErr::Custom(format!(
            "{entry} went through Db while a {mode:?} transaction is open on this task; \
             use the transaction instead"
        ))),
        Err(_) => Ok(()),
    }
}

/// The connection behind a capability, for ops inside `crate::db` only.
///
/// The module is private to `crate::db`, so nothing outside can name the trait
/// and so nothing outside can call `conn`.
pub(in crate::db) mod sealed {
    use sea_orm::{ConnectionTrait, DbErr};

    pub trait Access {
        type Conn: ConnectionTrait;
        fn conn(&self) -> Result<&Self::Conn, DbErr>;
    }
}

/// Anything a read op accepts.
pub trait Read: sealed::Access + Sync {}

/// A read that sees one moment of the database: a [`ReadTx`] or a [`WriteTx`],
/// never the pool.
///
/// An op that issues more than one statement and joins their answers needs
/// this. On the pool each statement autocommits on its own snapshot, so a
/// write that lands between the first and the second is half-visible — a clip
/// in the second read whose blob was not in the first. Inside a transaction
/// SQLite (WAL) fixes the snapshot at the first read and keeps it until the
/// end, so the two answers agree. A one-statement read stays on [`Read`].
pub trait Snapshot: Read {}

/// The pool.
///
/// The field is named `pool` rather than `conn`: a field with the sealed
/// accessor's name would change the compile-fail contract from "method not
/// found" to "private field".
#[derive(Clone, Debug)]
pub struct Db {
    pool: PoolConn,
}

/// What [`Db`] hands to an op that reads straight from the pool.
///
/// On SQLite it is the pool. On PostgreSQL it is a pool shared by every user
/// of the instance, whose connections have no user schema on their
/// `search_path` (see `pg_pool`); `schema` names the one this `Db` is for.
/// Each statement then runs in a transaction of its own that sets the path
/// first, so a statement that escapes the scope finds no table instead of
/// another user's, and nothing about the scope outlives the transaction.
/// That is still one snapshot per statement, as autocommit was.
#[derive(Clone, Debug)]
pub struct PoolConn {
    inner: DatabaseConnection,
    /// In-process FIFO queue for SQLite writers, taken *before* borrowing a
    /// connection from the pool. Without this, concurrent writers each check
    /// out a pooled connection and spin in SQLite's non-fair `busy_timeout`
    /// loop — starving WAL readers when all `MAX_CONNECTIONS` slots are pinned
    /// by waiting writers.
    sqlite_writers: Arc<tokio::sync::Mutex<()>>,
    #[cfg(feature = "postgres")]
    scope: Option<PgScope>,
}

impl PoolConn {
    async fn sqlite_writer_turn(&self) -> Result<tokio::sync::MutexGuard<'_, ()>, DbErr> {
        let timeout = Duration::from_millis(u64::from(crate::db::BUSY_TIMEOUT_MS));
        tokio::time::timeout(timeout, self.sqlite_writers.lock())
            .await
            .map_err(|_| DbErr::ConnectionAcquire(sea_orm::ConnAcquireErr::Timeout))
    }
}

/// Which user schema a PostgreSQL [`Db`] is for.
#[cfg(feature = "postgres")]
#[derive(Clone, Debug)]
struct PgScope {
    schema: std::sync::Arc<str>,
    /// Writers of this `Db` and its clones line up here before they borrow a
    /// connection. The database lock is what makes them exclusive; without
    /// this each would wait for it holding a connection of the shared pool,
    /// and one user's backlog would leave none for the others.
    writers: std::sync::Arc<tokio::sync::Mutex<()>>,
}

#[cfg(feature = "postgres")]
impl PgScope {
    /// A turn to write, or a pool timeout. The limit is this wait's own: the
    /// connection and the database lock that follow have theirs.
    async fn writer_turn(&self) -> Result<tokio::sync::MutexGuard<'_, ()>, DbErr> {
        tokio::time::timeout(crate::db::POOL_ACQUIRE_TIMEOUT, self.writers.lock())
            .await
            .map_err(|_| DbErr::ConnectionAcquire(sea_orm::ConnAcquireErr::Timeout))
    }
}

/// A deferred transaction. Reads only.
#[derive(Debug)]
pub struct ReadTx(DatabaseTransaction);

/// An immediate transaction, or a savepoint inside one.
#[derive(Debug)]
pub struct WriteTx(DatabaseTransaction);

impl Db {
    /// SQLite only. The check does not depend on the `postgres` feature: sea-orm
    /// can hand over a PostgreSQL connection without it, when another crate in
    /// the build turns its driver on, and that connection would have neither a
    /// schema nor a writer lock.
    pub fn new(conn: DatabaseConnection) -> Self {
        assert_ne!(
            conn.get_database_backend(),
            DbBackend::Postgres,
            "PostgreSQL needs a user schema: construct it with SharedPgPool::scoped"
        );
        Self {
            pool: PoolConn {
                inner: conn,
                sqlite_writers: Arc::default(),
                #[cfg(feature = "postgres")]
                scope: None,
            },
        }
    }

    /// A PostgreSQL `Db` for one user schema on the shared pool. Every
    /// transaction it begins sets `search_path` to `schema` first, and its
    /// writes serialize on a lock derived from the schema name, so writers of
    /// different users do not block each other. `pg_pool::SharedPgPool::scoped`
    /// is the only caller, and it has checked the name.
    #[cfg(feature = "postgres")]
    pub(in crate::db) fn scoped_postgres(conn: DatabaseConnection, schema: std::sync::Arc<str>) -> Self {
        Self {
            pool: PoolConn {
                inner: conn,
                sqlite_writers: Arc::default(),
                scope: Some(PgScope {
                    schema,
                    writers: std::sync::Arc::default(),
                }),
            },
        }
    }

    /// The user schema this `Db` is scoped to; `None` on SQLite.
    #[cfg(feature = "postgres")]
    pub fn schema(&self) -> Option<&str> {
        self.pool.scope.as_ref().map(|scope| &*scope.schema)
    }

    /// Runs `f` inside `BEGIN IMMEDIATE`: committed on `Ok`, rolled back on `Err`.
    pub async fn write<T, E>(&self, f: impl AsyncFnOnce(&WriteTx) -> Result<T, E>) -> Result<T, E>
    where
        E: From<DbErr>,
    {
        refuse_inside_transaction("Db::write")?;
        let started_wait = Instant::now();
        #[cfg(feature = "postgres")]
        let _turn = match &self.pool.scope {
            Some(scope) => scope.writer_turn().await?,
            None => self.pool.sqlite_writer_turn().await?,
        };
        #[cfg(not(feature = "postgres"))]
        let _turn = self.pool.sqlite_writer_turn().await?;
        let options = TransactionOptions {
            sqlite_transaction_mode: Some(SqliteTransactionMode::Immediate),
            // Named rather than left to the server: under a database whose
            // `default_transaction_isolation` is REPEATABLE READ the snapshot
            // is fixed by the first statement, which is the wait for the
            // writer lock. The writer would then hold the lock and still not
            // see what the previous holder committed.
            #[cfg(feature = "postgres")]
            isolation_level: self.pool.scope.as_ref().map(|_| sea_orm::IsolationLevel::ReadCommitted),
            ..Default::default()
        };
        let tx = WriteTx(self.pool.inner.begin_with_options(options).await?);
        let wait_ms = started_wait.elapsed().as_millis();
        let started_hold = Instant::now();
        #[cfg(feature = "postgres")]
        if let Some(scope) = &self.pool.scope {
            crate::db::sql::lock_postgres_writer(&tx, &scope.schema).await?;
            crate::db::sql::scope_postgres(&tx.0, &scope.schema).await?;
        }
        let out = ACTIVE_TX.scope(TxMode::Write, f(&tx)).await;
        let result = settle(tx.0, out).await;
        let hold_ms = started_hold.elapsed().as_millis();
        if wait_ms >= SLOW_WRITE_WAIT_MS || hold_ms >= SLOW_WRITE_HOLD_MS {
            tracing::warn!(
                wait_ms = wait_ms as u64,
                hold_ms = hold_ms as u64,
                committed = result.is_ok(),
                "slow database write transaction",
            );
        }
        result
    }

    /// Runs `f` inside `BEGIN DEFERRED`, for reads that must see one snapshot.
    pub async fn read<T, E>(&self, f: impl AsyncFnOnce(&ReadTx) -> Result<T, E>) -> Result<T, E>
    where
        E: From<DbErr>,
    {
        refuse_inside_transaction("Db::read")?;
        let options = TransactionOptions {
            sqlite_transaction_mode: Some(SqliteTransactionMode::Deferred),
            #[cfg(feature = "postgres")]
            isolation_level: self
                .pool
                .scope
                .as_ref()
                .map(|_| sea_orm::IsolationLevel::RepeatableRead),
            ..Default::default()
        };
        let tx = ReadTx(self.pool.inner.begin_with_options(options).await?);
        #[cfg(feature = "postgres")]
        if let Some(scope) = &self.pool.scope {
            crate::db::sql::scope_postgres(&tx.0, &scope.schema).await?;
        }
        let out = ACTIVE_TX.scope(TxMode::Read, f(&tx)).await;
        settle(tx.0, out).await
    }
    /// Flush the SQLite WAL (`PRAGMA wal_checkpoint(TRUNCATE)`) and close the
    /// underlying connection pool across all clones. Used during safe locking,
    /// shutdown, and encryption/rekey transitions.
    pub async fn checkpoint_and_close(&self) -> Result<(), DbErr> {
        if self.pool.inner.get_database_backend() == DbBackend::Sqlite {
            let _ = super::checkpoint_wal(&self.pool.inner).await;
        }
        self.pool.inner.clone().close().await
    }
}

impl WriteTx {
    /// Runs `f` inside a SAVEPOINT of this transaction: released on `Ok`,
    /// rolled back to on `Err`, leaving the outer transaction open either way.
    pub async fn nested<T, E>(&self, f: impl AsyncFnOnce(&WriteTx) -> Result<T, E>) -> Result<T, E>
    where
        E: From<DbErr>,
    {
        let tx = WriteTx(self.0.begin().await?);
        let out = f(&tx).await;
        settle(tx.0, out).await
    }
}

async fn settle<T, E: From<DbErr>>(tx: DatabaseTransaction, out: Result<T, E>) -> Result<T, E> {
    match out {
        Ok(value) => {
            tx.commit().await?;
            Ok(value)
        }
        Err(error) => {
            tx.rollback().await?;
            Err(error)
        }
    }
}

impl sealed::Access for Db {
    type Conn = PoolConn;
    fn conn(&self) -> Result<&PoolConn, DbErr> {
        refuse_inside_transaction("a pool connection")?;
        Ok(&self.pool)
    }
}

#[cfg(feature = "postgres")]
impl PoolConn {
    /// A transaction on the pool with this `Db`'s schema set, or `None` on
    /// SQLite, where the statement goes to the pool as it is.
    async fn scope(&self) -> Result<Option<DatabaseTransaction>, DbErr> {
        let Some(scope) = &self.scope else {
            return Ok(None);
        };
        let tx = self.inner.begin().await?;
        crate::db::sql::scope_postgres(&tx, &scope.schema).await?;
        Ok(Some(tx))
    }
}

/// One statement on the pool. On PostgreSQL it runs in a transaction of its
/// own with the schema set; see [`PoolConn`].
macro_rules! on_pool {
    ($self:ident, $method:ident($arg:expr)) => {{
        #[cfg(feature = "postgres")]
        if let Some(tx) = $self.scope().await? {
            let out = tx.$method($arg).await;
            return settle(tx, out).await;
        }
        $self.inner.$method($arg).await
    }};
}

#[async_trait::async_trait]
impl ConnectionTrait for PoolConn {
    fn get_database_backend(&self) -> DbBackend {
        self.inner.get_database_backend()
    }

    async fn execute_raw(&self, stmt: Statement) -> Result<ExecResult, DbErr> {
        on_pool!(self, execute_raw(stmt))
    }

    async fn execute_unprepared(&self, sql: &str) -> Result<ExecResult, DbErr> {
        on_pool!(self, execute_unprepared(sql))
    }

    async fn query_one_raw(&self, stmt: Statement) -> Result<Option<QueryResult>, DbErr> {
        on_pool!(self, query_one_raw(stmt))
    }

    async fn query_all_raw(&self, stmt: Statement) -> Result<Vec<QueryResult>, DbErr> {
        on_pool!(self, query_all_raw(stmt))
    }

    fn support_returning(&self) -> bool {
        self.inner.support_returning()
    }
}

impl sealed::Access for ReadTx {
    type Conn = DatabaseTransaction;
    fn conn(&self) -> Result<&DatabaseTransaction, DbErr> {
        Ok(&self.0)
    }
}

impl sealed::Access for WriteTx {
    type Conn = DatabaseTransaction;
    fn conn(&self) -> Result<&DatabaseTransaction, DbErr> {
        Ok(&self.0)
    }
}

// `ConnectionTrait` is deliberately implemented for none of the three: that
// trait is how SeaORM writes, and implementing it would hand writing back to
// whoever holds a `Db` or a `ReadTx`. `PoolConn` has it, as the pool did, and
// is reachable only through the sealed accessor.
impl Read for Db {}
impl Read for ReadTx {}
impl Read for WriteTx {}
impl Snapshot for ReadTx {}
impl Snapshot for WriteTx {}
