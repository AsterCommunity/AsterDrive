//! Database coordination for the one-time system initialization flow.

use crate::config::definitions::AUTH_ALLOW_USER_REGISTRATION_KEY;
use crate::db::repository::config_repo;
use crate::errors::{AsterError, Result};
use aster_forge_config::system::SystemConfigStore;
use aster_forge_db::transaction::InTransaction;

async fn acquire_system_config_lock<C: InTransaction>(
    store: &SystemConfigStore,
    db: &C,
    purpose: &str,
    ensure_missing: bool,
) -> Result<()> {
    if ensure_missing
        && config_repo::find_by_key_in(store, db, AUTH_ALLOW_USER_REGISTRATION_KEY)
            .await?
            .is_none()
    {
        // `SystemConfigStore::ensure_system_value_if_missing` opens its own transaction and would
        // wait on the caller's connection; the `_in` form is tracked in AsterForge#1012. Seeding
        // inside `db` keeps the guard row and the topology lock in one transaction.
        config_repo::upsert_in(
            store,
            db,
            AUTH_ALLOW_USER_REGISTRATION_KEY,
            "true",
            None,
            None,
            None,
        )
        .await?;
    }
    // The locking read takes a row lock on PostgreSQL/MySQL and a write lock on SQLite until the
    // surrounding transaction completes.
    config_repo::lock_by_key(store, db, AUTH_ALLOW_USER_REGISTRATION_KEY).await?;

    // Check after the write-locking statement. Reading first would create a SQLite read snapshot
    // that cannot always be upgraded after another connection commits, yielding SQLITE_BUSY.
    let guard_exists = config_repo::find_by_key_in(store, db, AUTH_ALLOW_USER_REGISTRATION_KEY)
        .await?
        .is_some();
    if !guard_exists {
        return Err(AsterError::internal_error(format!(
            "{purpose} lock config '{AUTH_ALLOW_USER_REGISTRATION_KEY}' is missing"
        )));
    }
    Ok(())
}

/// Serializes setup attempts using an existing, non-deletable system configuration row.
///
/// The no-op update acquires a row lock on PostgreSQL/MySQL and a write lock on SQLite until the
/// surrounding transaction completes. After this returns, the caller can safely re-check the user
/// table and create the initial administrator in the same transaction.
pub async fn acquire_setup_lock<C: InTransaction>(store: &SystemConfigStore, db: &C) -> Result<()> {
    acquire_system_config_lock(store, db, "setup", false).await
}

/// Serializes storage topology mutations using the same non-deletable system configuration row.
pub async fn acquire_storage_topology_lock<C: InTransaction>(
    store: &SystemConfigStore,
    db: &C,
) -> Result<()> {
    acquire_system_config_lock(store, db, "storage topology", true).await
}

/// Serializes administrative account mutations that may change the set of
/// active administrators, using the same non-deletable system configuration row.
pub async fn acquire_administrator_lock<C: InTransaction>(
    store: &SystemConfigStore,
    db: &C,
) -> Result<()> {
    acquire_system_config_lock(store, db, "administrator", true).await
}
