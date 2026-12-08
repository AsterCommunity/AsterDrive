//! Audit rows for tests: Forge's audit store dates rows from its own clock, so a test that needs
//! a row at a given time stores it through a store whose clock reads that time.

use std::sync::Arc;

use chrono::{DateTime, Utc};

/// Stores `requests` in one transaction, dated `at`, through an audit store over `db` whose clock
/// reads `at`.
///
/// # Errors
///
/// The store's error for the batch.
pub async fn seed_audit_at(
    db: &sea_orm::DatabaseConnection,
    at: DateTime<Utc>,
    requests: Vec<aster_forge_audit::AuditLogCreate>,
) -> Result<aster_forge_audit::AuditLogBatchOutcome, aster_forge_audit::AuditLogStoreError> {
    use aster_forge_db::schema::ForgeStore as _;
    let ready = aster_forge_db::schema::SchemaPreflight::new(db)
        .require::<aster_forge_audit::AuditLogStore>()
        .run()
        .await
        .expect("the audit schema should be migrated")
        .with_clock(aster_forge_db::clock::Clock::new(Arc::new(
            aster_forge_utils::time::ManualClock::new(at),
        )));
    let store =
        aster_forge_audit::AuditLogStore::connect(&ready).expect("the audit store should connect");
    let txn = aster_forge_db::transaction::begin(db)
        .await
        .expect("the audit fixture transaction should begin");
    let outcome = store.create_many_in(&txn, requests).await?;
    aster_forge_db::transaction::commit(txn)
        .await
        .expect("the audit fixture transaction should commit");
    Ok(outcome)
}
