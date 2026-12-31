//! Drive's rule for administrative changes that remove an administrator: the
//! instance always keeps at least one active administrator, whatever the
//! account's id. Shared by `may_administer_in` and the administrator update's
//! role write.

use aster_drive_model::types::UserRole;
use aster_forge_auth::AccountId;
use aster_forge_auth::accounts::{Account, AccountStatus, AccountStore};
use aster_forge_config::system::SystemConfigStore;
use aster_forge_db::transaction::InTransaction;

use crate::db::repository::{account_profile_repo, system_initialization_repo};
use crate::errors::{AsterError, Result};

/// The role of the live account `account_id`, read in the transaction that holds its lock.
///
/// # Errors
///
/// An internal error when the live account has no profile row (an inconsistent database), and
/// the database error.
pub(crate) async fn role_in<C: InTransaction>(txn: &C, account_id: i64) -> Result<UserRole> {
    account_profile_repo::find_by_id(txn, account_id)
        .await?
        .map(|profile| profile.role)
        .ok_or_else(|| {
            AsterError::internal_error(format!("live account #{account_id} has no profile row"))
        })
}

/// An account is an active administrator when its product profile carries the
/// administrator role and its Forge account is active and live.
pub(crate) fn is_active_administrator(account: &Account, role: UserRole) -> bool {
    role.is_admin() && account.status() == AccountStatus::Active
}

/// Serializes an administrator-set mutation behind the product's administrator
/// guard row, then counts the live active administrators in the same
/// transaction.
pub(crate) async fn lock_and_count_active_administrators<C: InTransaction>(
    txn: &C,
    system_config: &SystemConfigStore,
) -> Result<u64> {
    system_initialization_repo::acquire_administrator_lock(system_config, txn).await?;
    account_profile_repo::count_active_by_role(txn, UserRole::Admin).await
}

/// Writes a role change only while an active administrator remains.
///
/// Demoting the last active administrator is refused; demoting a disabled or
/// non-administrator account is allowed. Callers hold the account's Forge lock
/// and run this in the same transaction as the role write.
pub(crate) async fn ensure_role_change_keeps_active_administrator<C: InTransaction>(
    txn: &C,
    accounts: &AccountStore,
    system_config: &SystemConfigStore,
    target_id: i64,
    new_role: UserRole,
) -> Result<()> {
    if new_role.is_admin() {
        return Ok(());
    }
    let Some(profile) = account_profile_repo::lock_by_id(txn, target_id).await? else {
        return Ok(());
    };
    if !profile.role.is_admin() {
        return Ok(());
    }
    let Some(account) = accounts
        .find_in(txn, AccountId::new(target_id))
        .await
        .map_err(AsterError::from)?
    else {
        return Ok(());
    };
    if !is_active_administrator(&account, profile.role) {
        return Ok(());
    }
    if lock_and_count_active_administrators(txn, system_config).await? <= 1 {
        return Err(AsterError::validation_error(
            "cannot demote the last active administrator",
        ));
    }
    Ok(())
}
