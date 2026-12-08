//! Database coordination for the one-time system initialization flow.

use crate::config::definitions::AUTH_ALLOW_USER_REGISTRATION_KEY;
use crate::errors::{AsterError, Result};
use aster_forge_config::{
    SystemConfigEntry, SystemConfigStore, SystemConfigStoreError, SystemConfigUpsert,
};
use aster_forge_db::lock::Locked;
use aster_forge_db::transaction::InTransaction;

async fn acquire_system_config_lock<'t>(
    store: &SystemConfigStore,
    txn: &'t impl InTransaction,
    purpose: &str,
    ensure_missing: bool,
) -> Result<Locked<'t, SystemConfigEntry>> {
    // `lock_key_in` locks the row (PostgreSQL/MySQL) or holds the SQLite write lock until the
    // surrounding transaction completes, and reads the row under that lock.
    match store
        .lock_key_in(txn, AUTH_ALLOW_USER_REGISTRATION_KEY)
        .await
    {
        Ok(locked) => Ok(locked),
        Err(SystemConfigStoreError::KeyNotFound { .. }) if ensure_missing => {
            // Seed the registry default in this transaction; the insert holds the row's lock,
            // and the read under it returns the witness.
            store
                .upsert_in(
                    txn,
                    SystemConfigUpsert {
                        key: AUTH_ALLOW_USER_REGISTRATION_KEY,
                        value: "true",
                        visibility: None,
                        sensitivity: None,
                        updated_by: None,
                    },
                )
                .await?;
            Ok(store
                .lock_key_in(txn, AUTH_ALLOW_USER_REGISTRATION_KEY)
                .await?)
        }
        Err(SystemConfigStoreError::KeyNotFound { .. }) => Err(AsterError::internal_error(
            format!("{purpose} lock config '{AUTH_ALLOW_USER_REGISTRATION_KEY}' is missing"),
        )),
        Err(error) => Err(error.into()),
    }
}

/// Serializes setup attempts using an existing, non-deletable system configuration row.
///
/// The lock holds until the surrounding transaction completes. After this returns, the caller can
/// safely re-check the user table and create the initial administrator in the same transaction.
pub async fn acquire_setup_lock<'t>(
    store: &SystemConfigStore,
    txn: &'t impl InTransaction,
) -> Result<Locked<'t, SystemConfigEntry>> {
    acquire_system_config_lock(store, txn, "setup", false).await
}

/// Serializes storage topology mutations using the same non-deletable system configuration row.
pub async fn acquire_storage_topology_lock<'t>(
    store: &SystemConfigStore,
    txn: &'t impl InTransaction,
) -> Result<Locked<'t, SystemConfigEntry>> {
    acquire_system_config_lock(store, txn, "storage topology", true).await
}
