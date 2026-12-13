//! Separate L2 `models.dev` derived capabilities from L3 user-authored
//! `capability_overrides` on `model_profiles`.
//!
//! - `derived_capabilities`: JSON object following `ProviderCapabilityOverrides`
//!   derived from `models.dev` (Layer 2). May be refreshed on explicit fetch,
//!   batch apply, or opt-in sync without ever touching `capability_overrides`.
//! - `capability_source`: nullable `'manual' | 'models_dev'` tracking whether
//!   L2 derived capabilities are managed by `models.dev` or explicitly cleared
//!   / taken over manually by the user.

/// The statements SQLite runs for this migration, in order.
pub fn sqlite_statements() -> Vec<String> {
    vec![
        "ALTER TABLE \"model_profiles\" ADD COLUMN \"derived_capabilities\" text".into(),
        "ALTER TABLE \"model_profiles\" ADD COLUMN \"capability_source\" text CHECK (capability_source IN ('manual', 'models_dev'))"
            .into(),
    ]
}

#[cfg(test)]
mod tests {
    use sea_orm::{ConnectionTrait, Database, DbBackend, Statement};

    #[tokio::test]
    async fn adds_nullable_derived_capabilities_and_capability_source_with_check() {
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
        for sql in super::super::m0028_model_profile_pricing_source::sqlite_statements() {
            db.execute_unprepared(&sql).await.unwrap();
        }

        db.execute_unprepared(
            "INSERT INTO model_profiles (id, name, context_window, compact_threshold, created_at, updated_at) \
             VALUES ('p1', 'Claude Opus 5.5', 1000000, 900000, 1, 1)",
        )
        .await
        .unwrap();

        for sql in super::sqlite_statements() {
            db.execute_unprepared(&sql).await.unwrap();
        }

        let row = db
            .query_one_raw(Statement::from_string(
                DbBackend::Sqlite,
                "SELECT derived_capabilities, capability_source FROM model_profiles WHERE id = 'p1'",
            ))
            .await
            .unwrap()
            .unwrap();
        let derived: Option<String> = row.try_get_by_index(0).unwrap();
        let source: Option<String> = row.try_get_by_index(1).unwrap();
        assert_eq!(derived, None);
        assert_eq!(source, None);

        db.execute_unprepared(
            "UPDATE model_profiles \
             SET derived_capabilities = '{\"supports_thinking\":true,\"thinking_style\":\"always_on\"}', \
                 capability_source = 'models_dev' \
             WHERE id = 'p1'",
        )
        .await
        .unwrap();

        db.execute_unprepared("UPDATE model_profiles SET capability_source = 'manual' WHERE id = 'p1'")
            .await
            .unwrap();

        let bad = db
            .execute_unprepared("UPDATE model_profiles SET capability_source = 'bogus' WHERE id = 'p1'")
            .await;
        assert!(bad.is_err());
    }
}
