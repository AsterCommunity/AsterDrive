//! Retire cleanup-claimed blob generations from the deduplication key.
//!
//! `idx_file_blobs_hash_policy_backing` kept a claimed row (`ref_count = -1`)
//! in the unique key, so a same-content upload could neither adopt the claimed
//! generation nor publish a new one until the cleanup worker deleted the row.
//! The new nullable `adoptable` column is TRUE for every live generation and
//! NULL once cleanup claims it. The unique index now covers
//! `(hash, policy_id, backing, adoptable)`; NULLs are distinct on SQLite,
//! PostgreSQL and MySQL, so any number of claimed generations can coexist with
//! the one live generation that owns the deduplication key.
#![expect(
    clippy::disallowed_methods,
    reason = "shipped migration: its DDL is released"
)]

use aster_forge_db::ExecuteSql;
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::Statement;

const TABLE: &str = "file_blobs";
const COLUMN: &str = "adoptable";
const OLD_INDEX: &str = "idx_file_blobs_hash_policy_backing";
const NEW_INDEX: &str = "idx_file_blobs_hash_policy_backing_adoptable";
const CLAIMED_REF_COUNT: i32 = -1;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[derive(DeriveIden)]
enum FileBlobs {
    Table,
    Hash,
    PolicyId,
    Backing,
    Adoptable,
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    // MySQL commits every DDL statement on its own, so a failure between the
    // steps leaves a partial schema. Each step checks the current state so a
    // rerun resumes instead of failing on the step that already ran.
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        if !manager.has_column(TABLE, COLUMN).await? {
            manager
                .alter_table(
                    Table::alter()
                        .table(FileBlobs::Table)
                        .add_column(
                            ColumnDef::new(FileBlobs::Adoptable)
                                .boolean()
                                .null()
                                .default(true),
                        )
                        .to_owned(),
                )
                .await?;
        }
        manager
            .get_connection()
            .execute_sql(&format!(
                "UPDATE file_blobs SET adoptable = NULL WHERE ref_count = {CLAIMED_REF_COUNT}"
            ))
            .await?;
        if manager.has_index(TABLE, OLD_INDEX).await? {
            manager
                .drop_index(
                    Index::drop()
                        .name(OLD_INDEX)
                        .table(FileBlobs::Table)
                        .to_owned(),
                )
                .await?;
        }
        if !manager.has_index(TABLE, NEW_INDEX).await? {
            manager
                .create_index(
                    Index::create()
                        .name(NEW_INDEX)
                        .table(FileBlobs::Table)
                        .col(FileBlobs::Hash)
                        .col(FileBlobs::PolicyId)
                        .col(FileBlobs::Backing)
                        .col(FileBlobs::Adoptable)
                        .unique()
                        .to_owned(),
                )
                .await?;
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        ensure_one_generation_per_key(manager).await?;
        if manager.has_index(TABLE, NEW_INDEX).await? {
            manager
                .drop_index(
                    Index::drop()
                        .name(NEW_INDEX)
                        .table(FileBlobs::Table)
                        .to_owned(),
                )
                .await?;
        }
        if !manager.has_index(TABLE, OLD_INDEX).await? {
            manager
                .create_index(
                    Index::create()
                        .name(OLD_INDEX)
                        .table(FileBlobs::Table)
                        .col(FileBlobs::Hash)
                        .col(FileBlobs::PolicyId)
                        .col(FileBlobs::Backing)
                        .unique()
                        .to_owned(),
                )
                .await?;
        }
        if manager.has_column(TABLE, COLUMN).await? {
            manager
                .alter_table(
                    Table::alter()
                        .table(FileBlobs::Table)
                        .drop_column(FileBlobs::Adoptable)
                        .to_owned(),
                )
                .await?;
        }
        Ok(())
    }
}

/// The old index allows one row per `(hash, policy_id, backing)`. Refuse to
/// roll back while a claimed generation shares its key with another row; the
/// cleanup sweep retires claimed rows, after which the rollback can run.
async fn ensure_one_generation_per_key(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    let backend = manager.get_database_backend();
    let row = manager
        .get_connection()
        .query_one_raw(Statement::from_string(
            backend,
            "SELECT COUNT(*) AS count FROM (SELECT hash, policy_id, backing FROM file_blobs \
             GROUP BY hash, policy_id, backing HAVING COUNT(*) > 1) duplicated",
        ))
        .await?
        .ok_or_else(|| DbErr::Migration("file_blobs rollback guard returned no row".into()))?;
    let duplicated = row.try_get_by_index::<i64>(0).map_err(|error| {
        DbErr::Migration(format!(
            "failed to decode file_blobs rollback guard count: {error}"
        ))
    })?;
    if duplicated > 0 {
        return Err(DbErr::Migration(format!(
            "cannot roll back: {duplicated} blob dedup key(s) still have a cleanup-claimed \
             generation next to another row; let blob cleanup retire them first"
        )));
    }
    Ok(())
}
