//! 仓储模块：`passkey_repo`。

use chrono::{DateTime, Utc};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseConnection, EntityTrait, QueryFilter, QueryOrder,
    QuerySelect, sea_query::Expr,
};

use crate::errors::{AsterError, Result};
use aster_drive_model::entities::passkey::{self, Entity as Passkey};
use aster_drive_model::types::StoredPasskeyCredential;
use aster_forge_db::lock::KeyOrdered;
use aster_forge_db::transaction::InTransaction;

/// Lists the user's registered passkeys, most recently used first, then newest
/// created for never-used credentials.
pub async fn list_for_user(db: &DatabaseConnection, user_id: i64) -> Result<Vec<passkey::Model>> {
    Passkey::find()
        .filter(passkey::Column::UserId.eq(user_id))
        .order_by_desc(passkey::Column::LastUsedAt)
        .order_by_desc(passkey::Column::CreatedAt)
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// Loads a passkey only when it belongs to the given user. Returns `None` for
/// other users' passkeys or unknown ids.
pub async fn find_by_id_for_user<C: ConnectionTrait>(
    db: &C,
    id: i64,
    user_id: i64,
) -> Result<Option<passkey::Model>> {
    Passkey::find()
        .filter(passkey::Column::Id.eq(id))
        .filter(passkey::Column::UserId.eq(user_id))
        .one(db)
        .await
        .map_err(AsterError::from)
}

/// Resolves a passkey by its WebAuthn credential id during authentication.
/// Returns `None` when no credential matches.
pub async fn find_by_credential_id<C: ConnectionTrait>(
    db: &C,
    credential_id: &str,
) -> Result<Option<passkey::Model>> {
    Passkey::find()
        .filter(passkey::Column::CredentialId.eq(credential_id))
        .one(db)
        .await
        .map_err(AsterError::from)
}

/// Resolves a passkey by the WebAuthn user handle plus credential id pair,
/// binding the assertion to the claimed account. Returns `None` when the pair
/// does not match a stored credential.
pub async fn find_by_user_handle_and_credential_id(
    db: &DatabaseConnection,
    user_handle: &str,
    credential_id: &str,
) -> Result<Option<passkey::Model>> {
    Passkey::find()
        .filter(passkey::Column::UserHandle.eq(user_handle))
        .filter(passkey::Column::CredentialId.eq(credential_id))
        .one(db)
        .await
        .map_err(AsterError::from)
}

/// Whether the user has at least one registered passkey (lock-free hint read).
pub async fn exists_for_user(db: &DatabaseConnection, user_id: i64) -> Result<bool> {
    let found = Passkey::find()
        .select_only()
        .column(passkey::Column::Id)
        .filter(passkey::Column::UserId.eq(user_id))
        .into_tuple::<i64>()
        .one(db)
        .await
        .map_err(AsterError::from)?;
    Ok(found.is_some())
}

/// Returns `true` when at least one passkey already uses the WebAuthn user
/// handle; handles must be globally unique across accounts.
pub async fn user_handle_exists(db: &DatabaseConnection, user_handle: &str) -> Result<bool> {
    let found = Passkey::find()
        .select_only()
        .column(passkey::Column::Id)
        .filter(passkey::Column::UserHandle.eq(user_handle))
        .into_tuple::<i64>()
        .one(db)
        .await
        .map_err(AsterError::from)?;
    Ok(found.is_some())
}

/// Renames the user's passkey. Returns `false` when the id does not belong to
/// the user or does not exist.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy bulk entity update (`sea_orm::EntityTrait::update_many`) predates the AsterForge KeyOrdered adoption; migrate in the owning flow"
)]
pub async fn update_name_for_user(
    db: &DatabaseConnection,
    id: i64,
    user_id: i64,
    name: &str,
    now: DateTime<Utc>,
) -> Result<bool> {
    let result = Passkey::update_many()
        .col_expr(passkey::Column::Name, Expr::value(name.to_string()))
        .col_expr(passkey::Column::UpdatedAt, Expr::value(now))
        .filter(passkey::Column::Id.eq(id))
        .filter(passkey::Column::UserId.eq(user_id))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(result.rows_affected == 1)
}

/// Persists the credential state observed after a successful assertion:
/// updated credential data, backup flags, signature counter, and last-used time
/// (also written to `updated_at`). A negative sign count is rejected before any
/// write. Returns `false` when the passkey no longer exists.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy bulk entity update (`sea_orm::EntityTrait::update_many`) predates the AsterForge KeyOrdered adoption; migrate in the owning flow"
)]
pub async fn update_credential_after_auth(
    db: &DatabaseConnection,
    id: i64,
    credential: StoredPasskeyCredential,
    backup_eligible: bool,
    backed_up: bool,
    sign_count: i64,
    last_used_at: chrono::DateTime<Utc>,
) -> Result<bool> {
    if sign_count < 0 {
        return Err(AsterError::validation_error(
            "passkey sign count cannot be negative",
        ));
    }

    let result = Passkey::update_many()
        .col_expr(passkey::Column::Credential, Expr::value(credential))
        .col_expr(
            passkey::Column::BackupEligible,
            Expr::value(backup_eligible),
        )
        .col_expr(passkey::Column::BackedUp, Expr::value(backed_up))
        .col_expr(passkey::Column::SignCount, Expr::value(sign_count))
        .col_expr(passkey::Column::LastUsedAt, Expr::value(Some(last_used_at)))
        .col_expr(passkey::Column::UpdatedAt, Expr::value(last_used_at))
        .filter(passkey::Column::Id.eq(id))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(result.rows_affected == 1)
}

/// Advances a passkey's `last_used_at` (and `updated_at`) without touching
/// credential data. Returns `false` when the id does not exist.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy bulk entity update (`sea_orm::EntityTrait::update_many`) predates the AsterForge KeyOrdered adoption; migrate in the owning flow"
)]
pub async fn touch_last_used(
    db: &DatabaseConnection,
    id: i64,
    last_used_at: chrono::DateTime<Utc>,
) -> Result<bool> {
    let result = Passkey::update_many()
        .col_expr(passkey::Column::LastUsedAt, Expr::value(Some(last_used_at)))
        .col_expr(passkey::Column::UpdatedAt, Expr::value(last_used_at))
        .filter(passkey::Column::Id.eq(id))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(result.rows_affected == 1)
}

/// Removes the user's passkey. Returns `false` when the id does not belong to
/// the user or does not exist.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy bulk entity delete (`sea_orm::EntityTrait::delete_many`) predates the AsterForge KeyOrdered adoption; migrate in the owning flow"
)]
pub async fn delete_for_user(db: &DatabaseConnection, id: i64, user_id: i64) -> Result<bool> {
    let result = Passkey::delete_many()
        .filter(passkey::Column::Id.eq(id))
        .filter(passkey::Column::UserId.eq(user_id))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(result.rows_affected == 1)
}

/// Removes every passkey of one account inside the caller's transaction (an account reset or
/// deletion removes the ways in that sign in without a password).
pub async fn delete_all_for_user_in<C: InTransaction>(db: &C, user_id: i64) -> Result<u64> {
    let removed = KeyOrdered::rows(Passkey::find().filter(passkey::Column::UserId.eq(user_id)))
        .delete(db)
        .await
        .map_err(AsterError::from)?;
    Ok(removed)
}
