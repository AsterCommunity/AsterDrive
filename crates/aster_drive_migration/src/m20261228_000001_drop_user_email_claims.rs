//! Drops the legacy `user_email_claims` table after the account adoption.
//!
//! The confirmed `aster_forge_auth_accounts.email` unique index is the single arbiter of address
//! ownership. Pending email changes reserve nothing and only keep a display value, so the table
//! created by released `m20261130_000001_user_email_claims` has no readers or writers. Runs after
//! every adoption migration so a refused upgrade leaves it in place for the previous release.
//! Idempotent (`IF EXISTS`). Irreversible: `down` refuses.
//!
//! TODO(1.0): part of the adoption of Forge's account table; remove when the history is squashed
//! into a baseline that starts after the adoption (0.1.0).

use sea_orm_migration::prelude::*;

const USER_EMAIL_CLAIMS: &str = "user_email_claims";

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(
                Table::drop()
                    .table(Alias::new(USER_EMAIL_CLAIMS))
                    .if_exists()
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        Err(DbErr::Migration(
            "dropping the legacy user_email_claims table is irreversible; restore a pre-upgrade backup"
                .to_owned(),
        ))
    }
}
