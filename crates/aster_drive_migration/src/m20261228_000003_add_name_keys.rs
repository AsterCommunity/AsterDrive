//! Add and fill the case- and Unicode-form-independent name keys of files and folders, swap
//! the live-name unique indexes onto the keys, and make `name` byte-exact on MySQL.
//!
//! A preflight refuses an upgrade whose existing rows share a key within one live scope before
//! anything changes; `NameKeyColumns::fill` repeats that check under its locks and writes every
//! key or none. SQLite cannot alter a column's nullability in place, so its `name_key` column
//! stays nullable while every row carries a key and the live unique index is built on it.

#![expect(
    clippy::disallowed_methods,
    reason = "expression indexes and index drops need raw DDL: sea-query's SQLite index builder cannot express expression columns and MySQL has no DROP INDEX IF EXISTS"
)]

use aster_forge_db_migration::{ByteExactColumns, ddl, drop_index_if_exists};
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{ConnectionTrait, DatabaseBackend, DbBackend, Statement};

use crate::name_keys::live_name_key_columns;

const FILES_UNIQUE_INDEX: &str = "idx_files_unique_live_name";
const FOLDERS_UNIQUE_INDEX: &str = "idx_folders_unique_live_name";
const SPACE_KIND: &str = "CASE WHEN team_id IS NULL THEN 0 ELSE 1 END";
const SPACE: &str = "CASE WHEN team_id IS NULL THEN owner_user_id ELSE team_id END";
const LIVE: &str = "CASE WHEN deleted_at IS NULL THEN 1 ELSE NULL END";

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        let backend = manager.get_database_backend();
        for table in ["files", "folders"] {
            if !manager.has_column(table, "name_key").await? {
                manager
                    .alter_table(
                        Table::alter()
                            .table(Alias::new(table))
                            .add_column(ddl::name_key("name_key").null())
                            .to_owned(),
                    )
                    .await?;
            }
        }
        live_name_key_columns().fill(manager).await?;

        for table in ["files", "folders"] {
            drop_index_if_exists(db, table, unique_index(table)).await?;
        }
        byte_exact_names(manager).await?;
        for table in ["files", "folders"] {
            if backend == DatabaseBackend::Sqlite {
                enforce_not_null_sqlite(manager, table).await?;
            } else {
                manager
                    .alter_table(
                        Table::alter()
                            .table(Alias::new(table))
                            .modify_column(ddl::name_key("name_key").not_null())
                            .to_owned(),
                    )
                    .await?;
            }
        }
        create_unique_indexes(manager).await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        let backend = manager.get_database_backend();
        for table in ["files", "folders"] {
            drop_index_if_exists(db, table, unique_index(table)).await?;
        }
        create_legacy_unique_indexes(manager).await?;
        if backend == DatabaseBackend::MySql {
            for table in ["files", "folders"] {
                db.execute_unprepared(&format!(
                    "ALTER TABLE `{table}` MODIFY COLUMN `name` varchar(255) \
                     CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_ai_ci NOT NULL"
                ))
                .await?;
            }
        }
        for table in ["folders", "files"] {
            if manager.has_column(table, "name_key").await? {
                manager
                    .alter_table(
                        Table::alter()
                            .table(Alias::new(table))
                            .drop_column(Alias::new("name_key"))
                            .to_owned(),
                    )
                    .await?;
            }
        }
        Ok(())
    }
}

/// SQLite has no `ALTER COLUMN SET NOT NULL`: rebuild `table` from its catalog definition with
/// `name_key` NOT NULL, then recreate the saved indexes and triggers.
async fn enforce_not_null_sqlite(manager: &SchemaManager<'_>, table: &str) -> Result<(), DbErr> {
    let db = manager.get_connection();
    let backend = DbBackend::Sqlite;
    let table_sql: String = query_one_string(
        db,
        backend,
        format!("SELECT sql FROM sqlite_master WHERE type = 'table' AND name = '{table}'"),
    )
    .await?;
    let autoincrement = table_sql.to_ascii_uppercase().contains("AUTOINCREMENT");

    let mut extras = Vec::new();
    for row in db
        .query_all_raw(Statement::from_string(
            backend,
            format!(
                "SELECT name, sql FROM sqlite_master                  WHERE tbl_name = '{table}' AND type IN ('index', 'trigger') AND sql IS NOT NULL                  ORDER BY rowid"
            ),
        ))
        .await?
    {
        let name: String = row.try_get_by_index(0)?;
        if name == unique_index(table) {
            continue;
        }
        extras.push(row.try_get_by_index::<String>(1)?);
    }

    let mut definitions = Vec::new();
    let mut columns = Vec::new();
    let info = db
        .query_all_raw(Statement::from_string(
            backend,
            format!("PRAGMA table_info('{table}')"),
        ))
        .await?;
    for row in info {
        let name: String = row.try_get_by_index(1)?;
        let column_type: String = row.try_get_by_index(2)?;
        let not_null: i32 = row.try_get_by_index(3)?;
        let default: Option<String> = row.try_get_by_index(4)?;
        let primary_key: i32 = row.try_get_by_index(5)?;
        let mut definition = format!("\"{name}\"");
        if !column_type.is_empty() {
            definition.push(' ');
            definition.push_str(&column_type);
        }
        if not_null != 0 || primary_key != 0 || name == "name_key" {
            definition.push_str(" NOT NULL");
        }
        if let Some(default) = default {
            definition.push_str(" DEFAULT ");
            definition.push_str(&default);
        }
        if primary_key != 0 {
            definition.push_str(" PRIMARY KEY");
            if autoincrement && column_type.eq_ignore_ascii_case("INTEGER") {
                definition.push_str(" AUTOINCREMENT");
            }
        }
        definitions.push(definition);
        columns.push(format!("\"{name}\""));
    }

    type ForeignKeyParts = Vec<(String, String, String, String, String)>;
    let mut foreign_keys: std::collections::BTreeMap<i64, ForeignKeyParts> =
        std::collections::BTreeMap::new();
    let fk_rows = db
        .query_all_raw(Statement::from_string(
            backend,
            format!("PRAGMA foreign_key_list('{table}')"),
        ))
        .await?;
    for row in fk_rows {
        let id: i64 = row.try_get_by_index(0)?;
        let referenced_table: String = row.try_get_by_index(2)?;
        let from: String = row.try_get_by_index(3)?;
        let to: String = row.try_get_by_index(4)?;
        let on_update: String = row.try_get_by_index(5)?;
        let on_delete: String = row.try_get_by_index(6)?;
        foreign_keys.entry(id).or_default().push((
            referenced_table,
            from,
            to,
            on_update,
            on_delete,
        ));
    }
    for rows in foreign_keys.values() {
        let Some((referenced_table, _, _, on_update, on_delete)) = rows.first() else {
            continue;
        };
        let from = rows
            .iter()
            .map(|row| format!("\"{}\"", row.1))
            .collect::<Vec<_>>()
            .join(", ");
        let to = rows
            .iter()
            .map(|row| format!("\"{}\"", row.2))
            .collect::<Vec<_>>()
            .join(", ");
        let mut definition =
            format!("FOREIGN KEY ({from}) REFERENCES \"{referenced_table}\" ({to})");
        if !on_update.eq_ignore_ascii_case("NO ACTION") {
            definition.push_str(&format!(" ON UPDATE {on_update}"));
        }
        if !on_delete.eq_ignore_ascii_case("NO ACTION") {
            definition.push_str(&format!(" ON DELETE {on_delete}"));
        }
        definitions.push(definition);
    }

    let rebuilt = format!("{table}__name_key_rebuild");
    db.execute_unprepared(&format!("DROP TABLE IF EXISTS \"{rebuilt}\""))
        .await?;
    db.execute_unprepared(&format!(
        "CREATE TABLE \"{rebuilt}\" ({})",
        definitions.join(", ")
    ))
    .await?;
    let column_list = columns.join(", ");
    db.execute_unprepared(&format!(
        "INSERT INTO \"{rebuilt}\" ({column_list}) SELECT {column_list} FROM \"{table}\""
    ))
    .await?;
    db.execute_unprepared(&format!("DROP TABLE \"{table}\""))
        .await?;
    db.execute_unprepared(&format!("ALTER TABLE \"{rebuilt}\" RENAME TO \"{table}\""))
        .await?;
    for statement in extras {
        db.execute_unprepared(&statement).await?;
    }
    Ok(())
}

async fn query_one_string<C: ConnectionTrait>(
    db: &C,
    backend: DatabaseBackend,
    sql: String,
) -> Result<String, DbErr> {
    db.query_one_raw(Statement::from_string(backend, sql))
        .await?
        .ok_or_else(|| DbErr::Migration("SQLite catalog lookup returned no row".to_owned()))?
        .try_get_by_index(0)
}

fn unique_index(table: &str) -> &'static str {
    match table {
        "files" => FILES_UNIQUE_INDEX,
        _ => FOLDERS_UNIQUE_INDEX,
    }
}

async fn byte_exact_names(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    if manager.get_database_backend() != DatabaseBackend::MySql {
        return Ok(());
    }
    ByteExactColumns::new()
        .table("files", &["name"])
        .table("folders", &["name"])
        .prepare(manager)
        .await?
        .apply(manager)
        .await?;
    Ok(())
}

async fn create_unique_indexes(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    let backend = manager.get_database_backend();
    if backend == DatabaseBackend::Sqlite {
        for statement in sqlite_unique_index_sql() {
            manager
                .get_connection()
                .execute_unprepared(statement)
                .await?;
        }
        return Ok(());
    }
    for table in ["files", "folders"] {
        let name = unique_index(table);
        if manager.has_index(table, name).await? {
            continue;
        }
        let parent = match table {
            "files" => "folder_id",
            _ => "parent_id",
        };
        let parent_coalesce = format!("COALESCE({parent}, 0)");
        let mut index = Index::create();
        index
            .name(name)
            .table(Alias::new(table))
            .col(Expr::cust(SPACE_KIND))
            .col(Expr::cust(SPACE))
            .col(Expr::cust(parent_coalesce))
            .col(Alias::new("name_key"))
            .col(Expr::cust(LIVE))
            .unique();
        manager.create_index(index.to_owned()).await?;
    }
    Ok(())
}

async fn create_legacy_unique_indexes(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    let backend = manager.get_database_backend();
    match backend {
        DatabaseBackend::Sqlite => {
            for statement in legacy_sqlite_unique_index_sql() {
                manager
                    .get_connection()
                    .execute_unprepared(statement)
                    .await?;
            }
        }
        DatabaseBackend::Postgres | DatabaseBackend::MySql => {
            for table in ["files", "folders"] {
                let name = unique_index(table);
                if manager.has_index(table, name).await? {
                    continue;
                }
                let parent = match table {
                    "files" => "folder_id",
                    _ => "parent_id",
                };
                let parent_coalesce = format!("COALESCE({parent}, 0)");
                let mut index = Index::create();
                index
                    .name(name)
                    .table(Alias::new(table))
                    .col(Expr::cust(SPACE_KIND))
                    .col(Expr::cust(SPACE))
                    .col(Expr::cust(parent_coalesce))
                    .col(Alias::new("name"))
                    .col(Expr::cust(LIVE))
                    .unique();
                manager.create_index(index.to_owned()).await?;
            }
        }
        other => {
            return Err(DbErr::Migration(format!(
                "unsupported database backend for name-key rollback: {other:?}"
            )));
        }
    }
    Ok(())
}

fn sqlite_unique_index_sql() -> [&'static str; 2] {
    [
        "CREATE UNIQUE INDEX idx_files_unique_live_name \
         ON files ( \
            (CASE WHEN team_id IS NULL THEN 0 ELSE 1 END), \
            (CASE WHEN team_id IS NULL THEN owner_user_id ELSE team_id END), \
            (COALESCE(folder_id, 0)), \
            name_key, \
            (CASE WHEN deleted_at IS NULL THEN 1 ELSE NULL END) \
         );",
        "CREATE UNIQUE INDEX idx_folders_unique_live_name \
         ON folders ( \
            (CASE WHEN team_id IS NULL THEN 0 ELSE 1 END), \
            (CASE WHEN team_id IS NULL THEN owner_user_id ELSE team_id END), \
            (COALESCE(parent_id, 0)), \
            name_key, \
            (CASE WHEN deleted_at IS NULL THEN 1 ELSE NULL END) \
         );",
    ]
}

fn legacy_sqlite_unique_index_sql() -> [&'static str; 2] {
    [
        "CREATE UNIQUE INDEX idx_files_unique_live_name \
         ON files ( \
            (CASE WHEN team_id IS NULL THEN 0 ELSE 1 END), \
            (CASE WHEN team_id IS NULL THEN owner_user_id ELSE team_id END), \
            (COALESCE(folder_id, 0)), \
            name, \
            (CASE WHEN deleted_at IS NULL THEN 1 ELSE NULL END) \
         );",
        "CREATE UNIQUE INDEX idx_folders_unique_live_name \
         ON folders ( \
            (CASE WHEN team_id IS NULL THEN 0 ELSE 1 END), \
            (CASE WHEN team_id IS NULL THEN owner_user_id ELSE team_id END), \
            (COALESCE(parent_id, 0)), \
            name, \
            (CASE WHEN deleted_at IS NULL THEN 1 ELSE NULL END) \
         );",
    ]
}
