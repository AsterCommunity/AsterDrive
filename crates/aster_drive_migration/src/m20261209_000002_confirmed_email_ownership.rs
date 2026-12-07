//! Email ownership is decided by the confirmed address only; contact verification tokens move
//! to Forge (#809).
//!
//! 1. `users.pending_email` loses its unique index: a pending change reserves nothing, and the
//!    unique index on `users.email` is the one arbiter of ownership.
//! 2. Pending email changes are cleared: their links lived in `contact_verification_tokens`,
//!    which this migration drops, so none of them could be confirmed any more. Their owners
//!    request the change again.
//! 3. `user_email_claims` is dropped: with pending changes reserving nothing, the cross-column
//!    claim table has nothing left to arbitrate.
//! 4. `contact_verification_tokens` is dropped. Activation, password reset and email change
//!    links are Forge one-time verification tokens (`aster_forge_auth_verification_tokens`,
//!    created by Forge's own migration set) with Forge send cooldowns; links sent before the
//!    upgrade stop working and their owners request new ones.
//!
//! Before any of that, the account identities are checked against their canonical form
//! (`m20261209_000004_canonical_account_identities`, which rewrites them later in this upgrade):
//! a username or address collision refuses the upgrade here, while nothing has changed yet,
//! instead of after this migration's DDL, which MySQL cannot roll back.
//!
//! Every step is idempotent, so a rerun after an interrupted run completes the work.
//! Irreversible: the dropped links and claims cannot be restored.

use aster_forge_db::ExecuteSql as _;
use aster_forge_db_migration::drop_index_if_exists;
use sea_orm_migration::prelude::*;

const PENDING_EMAIL_INDEX: &str = "idx_users_pending_email";

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        crate::m20261209_000004_canonical_account_identities::canonical_account_identities()
            .check(manager)
            .await?;
        let db = manager.get_connection();
        drop_index_if_exists(db, "users", PENDING_EMAIL_INDEX).await?;
        db.execute_sql("UPDATE users SET pending_email = NULL WHERE pending_email IS NOT NULL")
            .await?;
        for table in [
            UserEmailClaims::Table.into_iden(),
            ContactVerificationTokens::Table.into_iden(),
        ] {
            manager
                .drop_table(Table::drop().table(table).if_exists().to_owned())
                .await?;
        }
        Ok(())
    }

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        Err(DbErr::Migration(
            "dropped contact verification links and email claims cannot be restored".to_owned(),
        ))
    }
}

#[derive(DeriveIden)]
enum UserEmailClaims {
    Table,
}

#[derive(DeriveIden)]
enum ContactVerificationTokens {
    Table,
}
