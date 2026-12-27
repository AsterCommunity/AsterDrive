//! 仓储模块：`user_email_claim_repo`。
//!
//! Atomic SQL for email-address claims. Callers run these inside the transaction that writes the
//! matching `users.email` / `users.pending_email` value.

use crate::errors::{AsterError, Result};
use aster_drive_model::entities::user_email_claim::{self, Entity as UserEmailClaim};
use aster_drive_model::types::user::UserEmailClaimKind;
use sea_orm::{
    ColumnTrait, ConnectionTrait, EntityTrait, Iterable, QueryFilter, Set, TryInsertResult,
    sea_query::{Expr, OnConflict},
};

/// Claims `email` for the account; returns `false` when any account (this one included) already
/// claims the address.
///
/// The insert does nothing on a unique conflict instead of failing, so losing the address never
/// aborts the caller's transaction. On PostgreSQL and MySQL a concurrent uncommitted claim of the
/// same address makes this wait for that transaction, then report the conflict if it committed.
pub async fn insert_if_unclaimed<C: ConnectionTrait>(
    db: &C,
    user_id: i64,
    email: &str,
    kind: UserEmailClaimKind,
) -> Result<bool> {
    let mut on_conflict = OnConflict::new();
    on_conflict.do_nothing_on(user_email_claim::PrimaryKey::iter());
    let result = UserEmailClaim::insert(user_email_claim::ActiveModel {
        user_id: Set(user_id),
        email: Set(email.to_string()),
        kind: Set(kind),
        ..Default::default()
    })
    .on_conflict(on_conflict)
    .try_insert()
    .exec(db)
    .await
    .map_err(AsterError::from)?;
    match result {
        TryInsertResult::Inserted(_) => Ok(true),
        TryInsertResult::Conflicted => Ok(false),
        TryInsertResult::Empty => Err(AsterError::database_operation(
            "email claim insert produced no row",
        )),
    }
}

/// Releases the account's claim of the given kind, if any.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy bulk entity delete (`sea_orm::EntityTrait::delete_many`) predates the AsterForge KeyOrdered adoption; migrate in the owning flow"
)]
pub async fn release<C: ConnectionTrait>(
    db: &C,
    user_id: i64,
    kind: UserEmailClaimKind,
) -> Result<()> {
    UserEmailClaim::delete_many()
        .filter(user_email_claim::Column::UserId.eq(user_id))
        .filter(user_email_claim::Column::Kind.eq(kind))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(())
}

/// Turns the account's pending claim on `email` into its email claim; returns `false` when the
/// account holds no such pending claim. The update locks the claim row, so the answer holds until
/// the transaction ends. Release the account's email claim first: one claim per account and kind.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy bulk entity update (`sea_orm::EntityTrait::update_many`) predates the AsterForge KeyOrdered adoption; migrate in the owning flow"
)]
pub async fn promote_pending<C: ConnectionTrait>(
    db: &C,
    user_id: i64,
    email: &str,
) -> Result<bool> {
    let result = UserEmailClaim::update_many()
        .col_expr(
            user_email_claim::Column::Kind,
            Expr::value(UserEmailClaimKind::Email),
        )
        .filter(user_email_claim::Column::UserId.eq(user_id))
        .filter(user_email_claim::Column::Email.eq(email))
        .filter(user_email_claim::Column::Kind.eq(UserEmailClaimKind::PendingEmail))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(result.rows_affected == 1)
}
