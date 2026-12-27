//! Drops Drive's legacy `user_invitations` table after the account adoption.
//!
//! Invitations are Forge's from the adoption on (`aster_forge_auth_invitations`), and the legacy
//! repository is gone. The preceding `m20261227_000002_discard_legacy_auth_state` already deleted
//! pending rows; the accepted, revoked and expired rows were only upgrade history, so the table
//! is dropped whole. Runs after every adoption migration so a refused upgrade leaves it in place
//! for the previous release. Idempotent (`IF EXISTS`). Irreversible: `down` refuses.
//!
//! TODO(1.0): part of the adoption of Forge's invitation table; remove when the history is
//! squashed into a baseline that starts after the adoption (0.1.0).

use sea_orm_migration::prelude::*;

const USER_INVITATIONS: &str = "user_invitations";

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(
                Table::drop()
                    .table(Alias::new(USER_INVITATIONS))
                    .if_exists()
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        Err(DbErr::Migration(
            "dropping the legacy user_invitations table is irreversible; restore a pre-upgrade backup"
                .to_owned(),
        ))
    }
}
