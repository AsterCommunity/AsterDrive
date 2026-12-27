//! Replay reservations for signed internal requests between primary and remote nodes move to
//! their own table, separate from `auth_once_states` (passkey ceremony challenges).
//!
//! Nonces are short-lived and expire on their own, so no rows are moved: the new table starts
//! empty and `auth_once_states` keeps only passkey rows.

use aster_forge_db_migration::ddl::{binary_key, timestamp};
use sea_orm_migration::prelude::*;

/// The remote-node internal request nonce table.
pub(crate) const REMOTE_REQUEST_NONCES: &str = "remote_request_nonces";
/// The expiry index each reservation uses to collect a bounded batch of expired nonces.
const EXPIRES_AT_INDEX: &str = "idx_remote_request_nonces_expires_at";
/// `key_hash` stores the 64-character hex Forge token hash.
const KEY_HASH_LEN: u32 = 64;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let backend = manager.get_database_backend();
        manager
            .create_table(
                Table::create()
                    .table(Alias::new(REMOTE_REQUEST_NONCES))
                    .if_not_exists()
                    .col(
                        binary_key(backend, "key_hash", KEY_HASH_LEN)
                            .not_null()
                            .primary_key(),
                    )
                    .col(timestamp(backend, "expires_at").not_null())
                    .to_owned(),
            )
            .await?;
        if !manager
            .has_index(REMOTE_REQUEST_NONCES, EXPIRES_AT_INDEX)
            .await?
        {
            manager
                .create_index(
                    Index::create()
                        .name(EXPIRES_AT_INDEX)
                        .table(Alias::new(REMOTE_REQUEST_NONCES))
                        .col(Alias::new("expires_at"))
                        .to_owned(),
                )
                .await?;
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(
                Table::drop()
                    .table(Alias::new(REMOTE_REQUEST_NONCES))
                    .if_exists()
                    .to_owned(),
            )
            .await
    }
}
