//! Discards Drive's short-lived legacy auth state whose job Forge's account kernel now does,
//! clears pending invitations, and rebuilds `user_email_claims` from the imported accounts.
//!
//! - `auth_sessions` is dropped: Forge has no session import and the account import moved every
//!   session version on by one, so every session issued before the upgrade ends by design; users
//!   sign in again. The product's per-session extras live in `auth_session_extras` (see
//!   `m20261227_000004_session_extras`).
//! - `contact_verification_tokens`: unconsumed tokens (activation, password reset, email change)
//!   are deleted; consumed rows stay as history. Outstanding links stop working and users ask for
//!   new ones.
//! - `external_auth_login_flows` and `external_auth_email_verification_flows` are discarded
//!   through Forge's `external::store::legacy::{login_flows, pending_flows}`, which drop both
//!   legacy tables in full (not only unfinished rows); sign-ins in progress start again.
//! - `auth_once_states`: only the passkey challenge rows are cleared (their payload is JSON);
//!   the remote-node request nonces keep an empty payload and stay. New reservations use
//!   `remote_request_nonces` (`m20261227_000005_remote_request_nonces`), and these rows expire
//!   on their own.
//! - `user_invitations`: pending invitations are deleted and have to be sent again; accepted,
//!   revoked and expired rows stay here and are dropped by
//!   `m20261227_000007_drop_user_invitations`. Invitations are Forge's from the adoption on.
//! - `user_email_claims` is rebuilt from the imported accounts, one `email` claim per account, so
//!   Drive's remaining code up to the flow adoption compares a single spelling of every address.
//!
//! Runs after the account import (`m20261227_000001_import_accounts`), so a refused import
//! leaves all of it in place for the previous release. Each step is idempotent. Irreversible:
//! `down` refuses.
//!
//! TODO(1.0): part of the adoption of Forge's account table; remove when the history is squashed
//! into a baseline that starts after the adoption (0.1.0).

use aster_forge_auth::ACCOUNTS_TABLE;
use aster_forge_auth::external::store::legacy;
use sea_orm_migration::prelude::*;

/// The legacy table dropped without a Forge helper.
pub(crate) const DROPPED: [&str; 1] = ["auth_sessions"];
/// Consumed tokens stay; unconsumed rows are deleted.
pub(crate) const CONTACT_VERIFICATION_TOKENS: &str = "contact_verification_tokens";
/// Passkey challenge rows (non-empty payload) are cleared; remote-node nonces stay.
pub(crate) const AUTH_ONCE_STATES: &str = "auth_once_states";
/// Pending invitations are deleted; other statuses stay.
pub(crate) const USER_INVITATIONS: &str = "user_invitations";
/// Rebuilt from the imported accounts.
pub(crate) const USER_EMAIL_CLAIMS: &str = "user_email_claims";

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    #[expect(
        clippy::disallowed_methods,
        reason = "one-way adoption cleanup deletes legacy rows in a schema migration; the migration lock serializes the upgrade and no product writer runs"
    )]
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        for table in DROPPED {
            manager
                .drop_table(
                    Table::drop()
                        .table(Alias::new(table))
                        .if_exists()
                        .to_owned(),
                )
                .await?;
        }
        if manager.has_table(CONTACT_VERIFICATION_TOKENS).await? {
            let delete = Query::delete()
                .from_table(Alias::new(CONTACT_VERIFICATION_TOKENS))
                .and_where(Expr::col(Alias::new("consumed_at")).is_null())
                .to_owned();
            manager.get_connection().execute(&delete).await?;
        }
        legacy::login_flows().discard(manager).await?;
        legacy::pending_flows().discard(manager).await?;
        if manager.has_table(AUTH_ONCE_STATES).await? {
            let delete = Query::delete()
                .from_table(Alias::new(AUTH_ONCE_STATES))
                .and_where(Expr::col(Alias::new("payload")).ne(""))
                .to_owned();
            manager.get_connection().execute(&delete).await?;
        }
        if manager.has_table(USER_INVITATIONS).await? {
            let delete = Query::delete()
                .from_table(Alias::new(USER_INVITATIONS))
                .and_where(Expr::col(Alias::new("status")).eq("pending"))
                .to_owned();
            manager.get_connection().execute(&delete).await?;
        }
        rebuild_email_claims(manager).await
    }

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        Err(DbErr::Migration(
            "discarding the legacy auth state is irreversible; restore a pre-upgrade backup"
                .to_owned(),
        ))
    }
}

/// Rebuilds `user_email_claims` from the imported accounts: one `email` claim per account.
#[expect(
    clippy::disallowed_methods,
    reason = "one-way adoption cleanup clears legacy rows in a schema migration; the migration lock serializes the upgrade and no product writer runs"
)]
async fn rebuild_email_claims(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    if !manager.has_table(USER_EMAIL_CLAIMS).await? {
        return Ok(());
    }
    let connection = manager.get_connection();
    let clear = Query::delete()
        .from_table(Alias::new(USER_EMAIL_CLAIMS))
        .to_owned();
    connection.execute(&clear).await?;

    let accounts = Alias::new(ACCOUNTS_TABLE);
    let select = Query::select()
        .column((accounts.clone(), Alias::new("id")))
        .column((accounts.clone(), Alias::new("email")))
        .expr_as(Expr::val("email"), Alias::new("kind"))
        .from(accounts.clone())
        .and_where(Expr::col((accounts, Alias::new("email"))).is_not_null())
        .to_owned();
    let mut insert = Query::insert();
    insert
        .columns([
            Alias::new("user_id"),
            Alias::new("email"),
            Alias::new("kind"),
        ])
        .into_table(Alias::new(USER_EMAIL_CLAIMS));
    insert.select_from(select).map_err(|error| {
        DbErr::Migration(format!(
            "rebuilding user_email_claims from the accounts failed: {error}"
        ))
    })?;
    connection.execute(&insert).await?;
    Ok(())
}
