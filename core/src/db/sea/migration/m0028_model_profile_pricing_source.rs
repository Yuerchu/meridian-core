//! Track who last wrote the four base token prices on `model_profiles`.
//!
//! `pricing_source` is nullable:
//! - `NULL`: unpriced (all four base prices are `NULL`), or a pre-m0028 priced
//!   row whose origin is conservatively inferred during batch preview.
//! - `'manual'`: edited or saved manually by the user.
//! - `'models_dev'`: written by `models.dev` sync or explicit batch apply.

/// The statements SQLite runs for this migration, in order.
pub fn sqlite_statements() -> Vec<String> {
    vec![
        "ALTER TABLE \"model_profiles\" ADD COLUMN \"pricing_source\" text CHECK (pricing_source IN ('manual', 'models_dev'))"
            .into(),
    ]
}

#[cfg(test)]
mod tests {
    use sea_orm::{ConnectionTrait, Database, DbBackend, Statement};

    #[tokio::test]
    async fn adds_nullable_pricing_source_with_check_constraint() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.execute_unprepared("PRAGMA foreign_keys = OFF").await.unwrap();
        for sql in super::super::m0001_baseline::sqlite_statements() {
            db.execute_unprepared(&sql).await.unwrap();
        }
        for sql in super::super::m0012_many_to_many_models::sqlite_statements() {
            db.execute_unprepared(&sql).await.unwrap();
        }
        for sql in super::super::m0015_cache_ttl_and_lifecycle::sqlite_statements() {
            db.execute_unprepared(&sql).await.unwrap();
        }

        db.execute_unprepared(
            "INSERT INTO model_profiles (id, name, context_window, compact_threshold, created_at, updated_at) \
             VALUES ('p1', 'Claude', 200000, 150000, 1, 1)",
        )
        .await
        .unwrap();

        for sql in super::sqlite_statements() {
            db.execute_unprepared(&sql).await.unwrap();
        }

        // Legacy row gets NULL.
        let row = db
            .query_one_raw(Statement::from_string(
                DbBackend::Sqlite,
                "SELECT pricing_source FROM model_profiles WHERE id = 'p1'",
            ))
            .await
            .unwrap()
            .unwrap();
        let source: Option<String> = row.try_get_by_index(0).unwrap();
        assert_eq!(source, None);

        // Allowed values succeed.
        db.execute_unprepared("UPDATE model_profiles SET pricing_source = 'models_dev' WHERE id = 'p1'")
            .await
            .unwrap();
        db.execute_unprepared("UPDATE model_profiles SET pricing_source = 'manual' WHERE id = 'p1'")
            .await
            .unwrap();

        // Unknown values are rejected by CHECK.
        let bad = db
            .execute_unprepared("UPDATE model_profiles SET pricing_source = 'bogus' WHERE id = 'p1'")
            .await;
        assert!(bad.is_err());
    }
}
