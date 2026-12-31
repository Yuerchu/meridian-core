use std::sync::Arc;

use sea_orm::{ConnectionTrait, DbBackend, DbErr, Statement};

use super::cap::sealed::Access;
use super::legacy::LEGACY;
use super::{SQLITE_CACHE_SIZE_KIB, open, sea_test_db};
use crate::db::BUSY_TIMEOUT_MS;
use crate::db::types::SqlBool;

fn raw(sql: &str) -> Statement {
    Statement::from_string(DbBackend::Sqlite, sql)
}

#[test]
fn every_migration_directory_is_embedded() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("migrations")
        .join("legacy");
    let mut on_disk: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    on_disk.sort();
    let embedded: Vec<&str> = LEGACY.iter().map(|(name, _)| *name).collect();
    assert_eq!(embedded, on_disk, "embedded list and migrations/ disagree");
    for (name, sql) in LEGACY {
        let file = std::fs::read_to_string(dir.join(name).join("up.sql")).unwrap();
        assert_eq!(*sql, file, "{name} embeds a different file");
    }
}

/// Every connection the production pool hands out carries the pragmas, not
/// only the first one: five held at once are five distinct connections.
#[tokio::test(flavor = "multi_thread", worker_threads = 5)]
async fn every_pooled_connection_waits_for_locks_and_enforces_foreign_keys() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(&dir.path().join("pool.sqlite")).await.unwrap();
    let all_held = Arc::new(tokio::sync::Barrier::new(5));

    let readers: Vec<_> = (0..5)
        .map(|_| {
            let db = db.clone();
            let all_held = all_held.clone();
            tokio::spawn(async move {
                db.read(async |tx| {
                    let conn = tx.conn()?;
                    let pragma_int = async |name: &str| -> Result<i64, DbErr> {
                        conn.query_one_raw(raw(&format!("PRAGMA {name}")))
                            .await?
                            .unwrap()
                            .try_get_by_index(0)
                    };
                    let journal: String = conn
                        .query_one_raw(raw("PRAGMA journal_mode"))
                        .await?
                        .unwrap()
                        .try_get_by_index(0)?;
                    let seen = (
                        pragma_int("busy_timeout").await?,
                        pragma_int("foreign_keys").await?,
                        pragma_int("synchronous").await?,
                        pragma_int("cache_size").await?,
                        journal,
                    );
                    all_held.wait().await;
                    Ok::<_, DbErr>(seen)
                })
                .await
                .unwrap()
            })
        })
        .collect();

    for reader in readers {
        let (busy, fk, synchronous, cache_size, journal) = reader.await.unwrap();
        assert_eq!(
            (busy, fk, synchronous, cache_size, journal.as_str()),
            (i64::from(BUSY_TIMEOUT_MS), 1, 1, SQLITE_CACHE_SIZE_KIB, "wal")
        );
    }
}

/// Waiting SQLite writers queue in-process before borrowing a pooled
/// connection: even when more writers than `MAX_CONNECTIONS` line up behind an
/// active writer, concurrent WAL readers still acquire a free connection right
/// away and every queued write completes without `database is locked`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn queued_sqlite_writers_do_not_starve_concurrent_readers() {
    let dir = tempfile::tempdir().unwrap();
    let db = super::file_test_db(dir.path()).await;
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());

    let holder = tokio::spawn({
        let db = db.clone();
        let entered = entered.clone();
        let release = release.clone();
        async move {
            db.write(async |tx| {
                super::ops::preference::set(tx, "holder", "1", 1).await?;
                entered.notify_one();
                release.notified().await;
                Ok::<_, DbErr>(())
            })
            .await
        }
    });
    entered.notified().await;

    // Queue 8 concurrent writers (> MAX_CONNECTIONS = 5).
    let writers: Vec<_> = (0..8)
        .map(|i| {
            let db = db.clone();
            tokio::spawn(async move {
                let key = format!("w-{i}");
                db.write(async |tx| super::ops::preference::set(tx, &key, "ok", i + 2).await)
                    .await
            })
        })
        .collect();

    // Give the queued writers a moment to park on the writer mutex.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    // Readers must not be starved by the 8 queued writers.
    let read_result = tokio::time::timeout(std::time::Duration::from_secs(1), async {
        db.read(async |tx| {
            let row = tx.conn()?.query_one_raw(raw("SELECT 1 AS ok")).await?.unwrap();
            row.try_get::<i64>("", "ok")
        })
        .await
    })
    .await
    .expect("reader must not be starved by queued writers")
    .unwrap();
    assert_eq!(read_result, 1);

    release.notify_one();
    holder.await.unwrap().unwrap();
    for writer in writers {
        writer.await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn a_flag_column_holding_anything_but_0_or_1_fails_the_row() {
    let db = sea_test_db().await;
    let conn = db.conn().unwrap();
    conn.execute_unprepared("CREATE TABLE flags (id TEXT PRIMARY KEY NOT NULL, f INTEGER NOT NULL)")
        .await
        .unwrap();
    for (id, flag) in [("off", SqlBool::FALSE), ("on", SqlBool::TRUE)] {
        conn.execute_raw(Statement::from_sql_and_values(
            DbBackend::Sqlite,
            "INSERT INTO flags (id, f) VALUES (?, ?)",
            [id.into(), flag.into()],
        ))
        .await
        .unwrap();
    }
    conn.execute_unprepared("INSERT INTO flags (id, f) VALUES ('two', 2)")
        .await
        .unwrap();

    let read = async |id: &str| {
        let row = conn
            .query_one_raw(Statement::from_sql_and_values(
                DbBackend::Sqlite,
                "SELECT f FROM flags WHERE id = ?",
                [id.into()],
            ))
            .await
            .unwrap()
            .unwrap();
        row.try_get::<SqlBool>("", "f")
    };
    assert_eq!(read("off").await.unwrap(), SqlBool::FALSE);
    assert!(read("on").await.unwrap().get());
    let error = read("two").await.unwrap_err();
    assert!(error.to_string().contains("holds 2"), "{error}");
}

/// Each call is its own database: an in-memory database belongs to its
/// connection, and the factory never shares one.
#[tokio::test]
async fn each_sea_test_db_is_private() {
    let first = sea_test_db().await;
    let second = sea_test_db().await;
    first
        .conn()
        .unwrap()
        .execute_unprepared("INSERT INTO preferences (key, value, updated_at) VALUES ('k', 'v', 1)")
        .await
        .unwrap();
    let count = |db: super::cap::Db| async move {
        let row = db
            .conn()
            .unwrap()
            .query_one_raw(raw("SELECT count(*) AS n FROM preferences WHERE key = 'k'"))
            .await
            .unwrap()
            .unwrap();
        row.try_get::<i64>("", "n").unwrap()
    };
    assert_eq!((count(first).await, count(second).await), (1, 0));
}

/// The cached DDL replay in `sea_test_db` produces the exact same schema and
/// migration ledger as running `bridge::migrate` directly.
#[tokio::test]
async fn sea_test_db_matches_fresh_migration() {
    let fresh = super::memory_connection().await;
    fresh.execute_unprepared("PRAGMA foreign_keys = OFF").await.unwrap();
    super::bridge::migrate(&fresh).await.unwrap();
    fresh.execute_unprepared("PRAGMA foreign_keys = ON").await.unwrap();

    let cached = sea_test_db().await;
    let cached_conn = cached.conn().unwrap();

    let fresh_schema = super::introspect::Schema::read(&fresh).await.unwrap();
    let cached_schema = super::introspect::Schema::read(cached_conn).await.unwrap();
    assert_eq!(cached_schema, fresh_schema);

    async fn ledger(conn: &impl ConnectionTrait) -> Vec<String> {
        conn.query_all_raw(raw("SELECT version FROM seaql_migrations ORDER BY version"))
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.try_get::<String>("", "version").unwrap())
            .collect()
    }
    assert_eq!(ledger(cached_conn).await, ledger(&fresh).await);
}
