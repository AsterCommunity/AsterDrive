//! Restore upload sessions that were marked failed after they completed.
//!
//! Data repair for AsterCommunity/AsterDrive#897 (tracked in #922). Before
//! #914, a completion whose publishing transaction committed but whose COMMIT
//! answer was lost rewrote the already `completed` session to `failed`. Such
//! a row keeps the `file_id` of the file it published. While it stays
//! `failed`, a completion retry answers `upload.previous_failure`, and the
//! expired sweep, a cancel or an account deletion can delete the published
//! object of a multipart upload (#916).
//!
//! `failed AND file_id IS NOT NULL` matches exactly those rows: `file_id` is
//! written only by the `assembling -> completed` update inside the publishing
//! transaction (`upload_session_repo::complete_if_assembling`), every other
//! write to `failed` is a conditional update that a `completed` row never
//! matches, and the one unconditional writer (`mark_session_failed`) copied
//! the `file_id` it read. The repair only changes `status`; `expires_at`,
//! `object_temp_key` and every other column stay as they are.
//!
//! Ships in the same release as #914, which stops new rows from reaching this
//! state. That release requires stopping every node before the upgrade: a
//! node still running the old code could rewrite a repaired row to `failed`.
//! A repaired row whose object was already deleted stays repaired; the loss
//! shows up in `doctor --deep` under `tracked_blob_objects`, which the release
//! notes ask administrators to run.

#![expect(
    clippy::disallowed_methods,
    reason = "shipped migration: its DDL is released"
)]

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .execute(
                Query::update()
                    .table(UploadSessions::Table)
                    .value(UploadSessions::Status, "completed")
                    .and_where(Expr::col(UploadSessions::Status).eq("failed"))
                    .and_where(Expr::col(UploadSessions::FileId).is_not_null())
                    .to_owned(),
            )
            .await
    }

    /// The repaired rows are indistinguishable from other completed sessions,
    /// and restoring the broken state would only re-expose their objects.
    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        Ok(())
    }
}

#[derive(DeriveIden)]
enum UploadSessions {
    Table,
    Status,
    FileId,
}
