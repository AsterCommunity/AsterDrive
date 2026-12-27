//! Move Drive's background tasks onto Forge's task queue and keep the ownership columns.
//!
//! Runs after the Forge migrations, which create `aster_forge_tasks`, and after every
//! historical product migration. `aster_forge_tasks::legacy::import_tasks` copies every
//! legacy task but the scheduled-run history (`system_runtime`) under the namespace
//! `com.astercosm.drive`, keeping ids, tokens, statuses, attempts, steps, saved state,
//! results and times, with the first non-null ownership column as the subject
//! (`team:<id>` before `user:<id>`).
//!
//! The legacy table is left in place by the import. This migration then:
//! 1. creates Drive's side table `background_task_owners` (task id, creator, team, share)
//!    and copies each imported task's ownership columns into it;
//! 2. re-points the three foreign keys that referenced `background_tasks.id`
//!    (`storage_migration_checkpoints`, `folder_tree_operation_members`,
//!    `task_resource_publications`) at `aster_forge_tasks.id`, keeping every row;
//! 3. drops `background_tasks`.
//!
//! Every table that gets a new foreign key is rebuilt with the same columns and indexes
//! (SQLite cannot alter a constraint, and the unnamed checkpoint foreign key has no stable
//! name on MySQL/PostgreSQL). The adoption is one-way: the legacy table is dropped and the
//! rows are now Forge's.

#![expect(
    clippy::disallowed_methods,
    reason = "rebuilds the shipped tables' columns and indexes byte for byte (raw column builders)"
)]

use aster_forge_tasks::legacy::{LegacyTaskTable, SubjectColumn, import_tasks};
use aster_forge_utils::reverse_dns::ReverseDns;
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::ConnectionTrait;

const LEGACY_TABLE: &str = "background_tasks";
const FORGE_TABLE: &str = "aster_forge_tasks";
const OWNERS_TABLE: &str = "background_task_owners";

const LEGACY_TASKS: LegacyTaskTable = LegacyTaskTable {
    table: LEGACY_TABLE,
    namespace: ReverseDns::new("com.astercosm.drive"),
    subject: &[
        SubjectColumn::new("team_id", "team:"),
        SubjectColumn::new("creator_user_id", "user:"),
    ],
};

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let has_legacy = manager.has_table(LEGACY_TABLE).await?;
        if has_legacy {
            import_tasks(manager, &LEGACY_TASKS)
                .await
                .map_err(|error| DbErr::Migration(error.to_string()))?;
        }
        ensure_owners_table(manager).await?;
        if has_legacy {
            copy_owners_from_legacy(manager).await?;
        }
        rebuild_storage_migration_checkpoints(manager).await?;
        rebuild_folder_tree_operation_members(manager).await?;
        rebuild_task_resource_publications(manager).await?;
        if has_legacy && manager.has_table(LEGACY_TABLE).await? {
            manager
                .drop_table(
                    Table::drop()
                        .table(Alias::new(LEGACY_TABLE))
                        .if_exists()
                        .to_owned(),
                )
                .await?;
        }
        Ok(())
    }

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        Err(DbErr::Migration(
            "the Forge background task import is one-way; restore a pre-upgrade backup".to_owned(),
        ))
    }
}

async fn ensure_owners_table(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    if manager.has_table(OWNERS_TABLE).await? {
        return Ok(());
    }
    manager
        .create_table(
            Table::create()
                .table(BackgroundTaskOwners::Table)
                .if_not_exists()
                .col(
                    ColumnDef::new(BackgroundTaskOwners::TaskId)
                        .big_integer()
                        .not_null()
                        .primary_key(),
                )
                .col(
                    ColumnDef::new(BackgroundTaskOwners::CreatorUserId)
                        .big_integer()
                        .null(),
                )
                .col(
                    ColumnDef::new(BackgroundTaskOwners::TeamId)
                        .big_integer()
                        .null(),
                )
                .col(
                    ColumnDef::new(BackgroundTaskOwners::ShareId)
                        .big_integer()
                        .null(),
                )
                .foreign_key(
                    ForeignKey::create()
                        .name("fk_background_task_owners_task")
                        .from(BackgroundTaskOwners::Table, BackgroundTaskOwners::TaskId)
                        .to(Alias::new(FORGE_TABLE), Alias::new("id"))
                        .on_delete(ForeignKeyAction::Cascade),
                )
                .to_owned(),
        )
        .await
}

async fn copy_owners_from_legacy(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    let mut select = Query::select();
    select
        .expr_as(
            Expr::col((Alias::new("b"), Alias::new("id"))),
            Alias::new("task_id"),
        )
        .expr_as(
            Expr::col((Alias::new("b"), Alias::new("creator_user_id"))),
            Alias::new("creator_user_id"),
        )
        .expr_as(
            Expr::col((Alias::new("b"), Alias::new("team_id"))),
            Alias::new("team_id"),
        )
        .expr_as(
            Expr::col((Alias::new("b"), Alias::new("share_id"))),
            Alias::new("share_id"),
        )
        .from_as(Alias::new(LEGACY_TABLE), Alias::new("b"))
        .and_where(Expr::exists(
            Query::select()
                .expr(Expr::val(1))
                .from_as(Alias::new(FORGE_TABLE), Alias::new("t"))
                .and_where(
                    Expr::col((Alias::new("t"), Alias::new("id")))
                        .equals((Alias::new("b"), Alias::new("id"))),
                )
                .to_owned(),
        ))
        .and_where(Expr::not_exists(
            Query::select()
                .expr(Expr::val(1))
                .from_as(Alias::new(OWNERS_TABLE), Alias::new("o"))
                .and_where(
                    Expr::col((Alias::new("o"), Alias::new("task_id")))
                        .equals((Alias::new("b"), Alias::new("id"))),
                )
                .to_owned(),
        ));
    let mut insert = Query::insert();
    insert
        .into_table(Alias::new(OWNERS_TABLE))
        .columns([
            Alias::new("task_id"),
            Alias::new("creator_user_id"),
            Alias::new("team_id"),
            Alias::new("share_id"),
        ])
        .select_from(select)
        .map_err(|error| DbErr::Migration(format!("copy task owners: {error}")))?;
    manager.execute(insert).await?;
    Ok(())
}

async fn rebuild_storage_migration_checkpoints(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    let columns = [
        "task_id",
        "source_policy_id",
        "target_policy_id",
        "plan_hash",
        "stage",
        "last_processed_blob_id",
        "scanned_blobs",
        "migrated_blobs",
        "merged_blobs",
        "skipped_blobs",
        "failed_blobs",
        "migrated_bytes",
        "last_error",
        "created_at",
        "updated_at",
        "renamed_opaque_blobs",
    ];
    rebuild_table(
        manager,
        "storage_migration_checkpoints",
        "storage_migration_checkpoints__forge_tasks",
        &columns,
        |manager, table| {
            Table::create()
                .table(Alias::new(table))
                .col(
                    ColumnDef::new(Alias::new("task_id"))
                        .big_integer()
                        .not_null()
                        .primary_key(),
                )
                .col(
                    ColumnDef::new(Alias::new("source_policy_id"))
                        .big_integer()
                        .not_null(),
                )
                .col(
                    ColumnDef::new(Alias::new("target_policy_id"))
                        .big_integer()
                        .not_null(),
                )
                .col(
                    ColumnDef::new(Alias::new("plan_hash"))
                        .string_len(64)
                        .not_null(),
                )
                .col(
                    ColumnDef::new(Alias::new("stage"))
                        .string_len(32)
                        .not_null(),
                )
                .col(
                    ColumnDef::new(Alias::new("last_processed_blob_id"))
                        .big_integer()
                        .not_null()
                        .default(0),
                )
                .col(
                    ColumnDef::new(Alias::new("scanned_blobs"))
                        .big_integer()
                        .not_null()
                        .default(0),
                )
                .col(
                    ColumnDef::new(Alias::new("migrated_blobs"))
                        .big_integer()
                        .not_null()
                        .default(0),
                )
                .col(
                    ColumnDef::new(Alias::new("merged_blobs"))
                        .big_integer()
                        .not_null()
                        .default(0),
                )
                .col(
                    ColumnDef::new(Alias::new("skipped_blobs"))
                        .big_integer()
                        .not_null()
                        .default(0),
                )
                .col(
                    ColumnDef::new(Alias::new("failed_blobs"))
                        .big_integer()
                        .not_null()
                        .default(0),
                )
                .col(
                    ColumnDef::new(Alias::new("migrated_bytes"))
                        .big_integer()
                        .not_null()
                        .default(0),
                )
                .col(ColumnDef::new(Alias::new("last_error")).text().null())
                .col(
                    aster_forge_db_migration::utc_date_time_column(
                        manager,
                        Alias::new("created_at"),
                    )
                    .not_null(),
                )
                .col(
                    aster_forge_db_migration::utc_date_time_column(
                        manager,
                        Alias::new("updated_at"),
                    )
                    .not_null(),
                )
                .col(
                    ColumnDef::new(Alias::new("renamed_opaque_blobs"))
                        .big_integer()
                        .not_null()
                        .default(0),
                )
                .foreign_key(
                    ForeignKey::create()
                        .name("fk_storage_migration_checkpoints_forge_task")
                        .from(Alias::new(table), Alias::new("task_id"))
                        .to(Alias::new(FORGE_TABLE), Alias::new("id"))
                        .on_delete(ForeignKeyAction::Cascade),
                )
                .to_owned()
        },
        Some(
            Index::create()
                .name("idx_storage_migration_checkpoints_source_target")
                .table(Alias::new("storage_migration_checkpoints"))
                .col(Alias::new("source_policy_id"))
                .col(Alias::new("target_policy_id"))
                .to_owned(),
        ),
    )
    .await
}

async fn rebuild_folder_tree_operation_members(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    let columns = ["task_id", "resource_kind", "resource_id"];
    rebuild_table(
        manager,
        "folder_tree_operation_members",
        "folder_tree_operation_members__forge_tasks",
        &columns,
        |_manager, table| {
            Table::create()
                .table(Alias::new(table))
                .col(
                    ColumnDef::new(Alias::new("task_id"))
                        .big_integer()
                        .not_null(),
                )
                .col(
                    ColumnDef::new(Alias::new("resource_kind"))
                        .string_len(16)
                        .not_null(),
                )
                .col(
                    ColumnDef::new(Alias::new("resource_id"))
                        .big_integer()
                        .not_null(),
                )
                .primary_key(
                    Index::create()
                        .col(Alias::new("task_id"))
                        .col(Alias::new("resource_kind"))
                        .col(Alias::new("resource_id")),
                )
                .foreign_key(
                    ForeignKey::create()
                        .name("fk_folder_tree_operation_members_forge_task")
                        .from(Alias::new(table), Alias::new("task_id"))
                        .to(Alias::new(FORGE_TABLE), Alias::new("id"))
                        .on_delete(ForeignKeyAction::Cascade)
                        .on_update(ForeignKeyAction::Cascade),
                )
                .to_owned()
        },
        None,
    )
    .await
}

async fn rebuild_task_resource_publications(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    let columns = ["task_id", "entry_key", "resource_snapshot"];
    rebuild_table(
        manager,
        "task_resource_publications",
        "task_resource_publications__forge_tasks",
        &columns,
        |_manager, table| {
            Table::create()
                .table(Alias::new(table))
                .col(
                    ColumnDef::new(Alias::new("task_id"))
                        .big_integer()
                        .not_null(),
                )
                .col(
                    ColumnDef::new(Alias::new("entry_key"))
                        .string_len(64)
                        .not_null(),
                )
                .col(
                    ColumnDef::new(Alias::new("resource_snapshot"))
                        .text()
                        .not_null(),
                )
                .primary_key(
                    Index::create()
                        .col(Alias::new("task_id"))
                        .col(Alias::new("entry_key")),
                )
                .foreign_key(
                    ForeignKey::create()
                        .name("fk_task_resource_publications_forge_task")
                        .from(Alias::new(table), Alias::new("task_id"))
                        .to(Alias::new(FORGE_TABLE), Alias::new("id"))
                        .on_delete(ForeignKeyAction::Cascade),
                )
                .to_owned()
        },
        None,
    )
    .await
}

/// Rebuilds `table` with the definition `create(table_name)` returns, copying `columns`,
/// swapping the names, and recreating `index` when given. An interrupted rebuild is finished
/// on the next run instead of dropping copied rows.
async fn rebuild_table(
    manager: &SchemaManager<'_>,
    table: &'static str,
    temp: &'static str,
    columns: &[&'static str],
    create: impl Fn(&SchemaManager<'_>, &'static str) -> TableCreateStatement,
    index: Option<IndexCreateStatement>,
) -> Result<(), DbErr> {
    if manager.has_table(temp).await? {
        if manager.has_table(table).await? {
            manager
                .drop_table(Table::drop().table(Alias::new(temp)).to_owned())
                .await?;
        } else {
            manager
                .rename_table(
                    Table::rename()
                        .table(Alias::new(temp), Alias::new(table))
                        .to_owned(),
                )
                .await?;
            if let Some(index) = index {
                manager.create_index(index).await?;
            }
            return Ok(());
        }
    }
    if !manager.has_table(table).await? {
        return Ok(());
    }
    manager.create_table(create(manager, temp)).await?;
    let mut select = Query::select();
    for column in columns {
        select.column(Alias::new(*column));
    }
    select.from(Alias::new(table));
    let mut insert = Query::insert();
    insert
        .into_table(Alias::new(temp))
        .columns(columns.iter().map(|column| Alias::new(*column)))
        .select_from(select)
        .map_err(|error| DbErr::Migration(format!("copy {table}: {error}")))?;
    manager.get_connection().execute(&insert).await?;
    manager
        .drop_table(Table::drop().table(Alias::new(table)).to_owned())
        .await?;
    manager
        .rename_table(
            Table::rename()
                .table(Alias::new(temp), Alias::new(table))
                .to_owned(),
        )
        .await?;
    if let Some(index) = index {
        manager.create_index(index).await?;
    }
    Ok(())
}

#[derive(DeriveIden)]
enum BackgroundTaskOwners {
    Table,
    TaskId,
    CreatorUserId,
    TeamId,
    ShareId,
}
