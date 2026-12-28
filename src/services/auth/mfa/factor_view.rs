//! Read-only view of Forge's account TOTP factor row for product policy checks that run inside a
//! Forge account transaction, such as [`AccountHooks::email_code_factor_in`].
//!
//! [`AccountHooks::email_code_factor_in`]: aster_forge_auth::flows::AccountHooks::email_code_factor_in
//!
//! Forge's `MfaStore::status` reads through the store's own database handle; inside the sign-in
//! transaction that handle's single-connection SQLite pool is already checked out, so the read
//! must go through the transaction Forge lends the hook. Forge owns the table and verifies its
//! schema at startup; this view only maps the factor row's primary key and active-secret column.

use aster_forge_db::transaction::InTransaction;
use sea_orm::entity::prelude::*;

/// One row of `aster_forge_auth_totp_factors`, the account's MFA lock row.
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "aster_forge_auth_totp_factors")]
struct Model {
    /// The product's account id.
    #[sea_orm(primary_key, auto_increment = false)]
    account_id: i64,
    /// The active sealed secret; `None` until a TOTP enrolment is confirmed.
    #[sea_orm(column_type = "String(StringLen::N(512))")]
    secret_envelope: Option<String>,
}

/// No relations.
#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
enum Relation {}

impl ActiveModelBehavior for ActiveModel {}

/// Whether `account_id` has an active TOTP factor, read in `txn` under the account's lock.
pub(crate) async fn totp_enabled_in(
    txn: &impl InTransaction,
    account_id: i64,
) -> std::result::Result<bool, crate::errors::AsterError> {
    Ok(Entity::find_by_id(account_id)
        .one(txn)
        .await
        .map_err(crate::errors::AsterError::from)?
        .is_some_and(|row| row.secret_envelope.is_some()))
}
