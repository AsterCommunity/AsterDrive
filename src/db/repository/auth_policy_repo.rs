//! Database coordination for login-method policy mutations.

use crate::config::auth_runtime::{
    DEFAULT_AUTH_PASSKEY_LOGIN_ENABLED, DEFAULT_AUTH_PASSWORD_LOGIN_ENABLED, parse_bool_str,
};
use crate::config::definitions::{AUTH_PASSKEY_LOGIN_ENABLED_KEY, AUTH_PASSWORD_LOGIN_ENABLED_KEY};
use crate::db::repository::config_repo;
use crate::errors::{AsterError, Result};
use aster_forge_config::{SystemConfigStore, SystemConfigStoreError};
use aster_forge_db::transaction::InTransaction;

/// Serializes mutations that can remove the last usable login method.
pub async fn acquire_login_method_lock(
    store: &SystemConfigStore,
    txn: &impl InTransaction,
) -> Result<()> {
    match store
        .lock_key_in(txn, AUTH_PASSWORD_LOGIN_ENABLED_KEY)
        .await
    {
        Ok(_) => Ok(()),
        Err(SystemConfigStoreError::KeyNotFound { .. }) => Err(AsterError::internal_error(
            format!("login policy lock config '{AUTH_PASSWORD_LOGIN_ENABLED_KEY}' is missing"),
        )),
        Err(error) => Err(error.into()),
    }
}

/// Returns `true` when at least one built-in login method (password or
/// passkey) is enabled in the stored configuration, applying each key's
/// default when unset. Callers use this to refuse policy changes that would
/// leave no way to log in. Reads under row locks in `txn`.
pub async fn any_builtin_login_method_enabled(
    store: &SystemConfigStore,
    txn: &impl InTransaction,
) -> Result<bool> {
    let password_enabled = read_bool(
        store,
        txn,
        AUTH_PASSWORD_LOGIN_ENABLED_KEY,
        DEFAULT_AUTH_PASSWORD_LOGIN_ENABLED,
    )
    .await?;
    let passkey_enabled = read_bool(
        store,
        txn,
        AUTH_PASSKEY_LOGIN_ENABLED_KEY,
        DEFAULT_AUTH_PASSKEY_LOGIN_ENABLED,
    )
    .await?;
    Ok(password_enabled || passkey_enabled)
}

async fn read_bool(
    store: &SystemConfigStore,
    txn: &impl InTransaction,
    key: &str,
    default: bool,
) -> Result<bool> {
    Ok(config_repo::find_locked_in(store, txn, key)
        .await?
        .and_then(|entry| parse_bool_str(&entry.value))
        .unwrap_or(default))
}
