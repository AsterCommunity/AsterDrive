//! Copies the legacy `external_auth_identities` into Forge's identity table with
//! `aster_forge_auth::external::store::legacy::identities`, and drops the legacy table.
//!
//! Runs after the account import (`m20261227_000001_import_accounts`), so every account an
//! identity names is in the account table; an identity whose account is missing, or one that
//! would collide with a Forge row on a unique key, refuses the upgrade before anything changes.
//! `user_id` becomes `account_id`. Irreversible: `down` refuses.
//!
//! TODO(1.0): part of the adoption of Forge's external sign-in; remove when the history is
//! squashed into a baseline that starts after the adoption (0.1.0).

use aster_forge_auth::external::store::legacy;
use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        legacy::identities().run(manager).await?;
        Ok(())
    }

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        Err(DbErr::Migration(
            "the external identity import is irreversible; restore a pre-upgrade backup"
                .to_owned(),
        ))
    }
}
