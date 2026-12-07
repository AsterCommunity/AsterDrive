//! Give every account a public id (a canonical UUID v4, unique, never changed) and end every
//! session.
//!
//! AsterForge 0.1.0-beta.1 makes the account's public id the only JWT subject
//! (`AccountPublicId`). Sessions issued before carry the integer user id as their subject and are
//! rejected after the upgrade, so their stored refresh sessions are deleted here: every user signs
//! in again once.
//!
//! MySQL commits each DDL statement on its own; every step checks the current state, so a rerun
//! after a failure resumes instead of failing on the step that already ran.

use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{ConnectionTrait, DbBackend, Statement};

const USERS: &str = "users";
const PUBLIC_ID: &str = "public_id";
const PUBLIC_ID_INDEX: &str = "idx_users_public_id";
/// A canonical hyphenated UUID.
const PUBLIC_ID_LEN: u32 = 36;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let backend = manager.get_database_backend();
        if !manager.has_column(USERS, PUBLIC_ID).await? {
            let mut column =
                aster_forge_db_migration::ddl::binary_key(backend, PUBLIC_ID, PUBLIC_ID_LEN);
            if backend == DbBackend::Sqlite {
                // SQLite cannot make an added column NOT NULL afterwards; the empty default is
                // replaced for every existing row below, and a trigger refuses it on insert.
                column.not_null().default("");
            }
            manager
                .alter_table(
                    Table::alter()
                        .table(Alias::new(USERS))
                        .add_column(column)
                        .to_owned(),
                )
                .await?;
        }
        backfill_public_ids(manager).await?;
        if backend != DbBackend::Sqlite {
            manager
                .alter_table(
                    Table::alter()
                        .table(Alias::new(USERS))
                        .modify_column(
                            aster_forge_db_migration::ddl::binary_key(
                                backend,
                                PUBLIC_ID,
                                PUBLIC_ID_LEN,
                            )
                            .not_null(),
                        )
                        .to_owned(),
                )
                .await?;
        }
        if !manager.has_index(USERS, PUBLIC_ID_INDEX).await? {
            manager
                .create_index(
                    Index::create()
                        .name(PUBLIC_ID_INDEX)
                        .table(Alias::new(USERS))
                        .col(Alias::new(PUBLIC_ID))
                        .unique()
                        .to_owned(),
                )
                .await?;
        }
        if backend == DbBackend::Sqlite {
            // The SQLite column keeps its empty default, so an insert that leaves the id out
            // would store '' (and the next one would collide on the unique index). Refuse it
            // instead, as NOT NULL without a default does on the other backends.
            manager
                .get_connection()
                .execute_unprepared(
                    "CREATE TRIGGER IF NOT EXISTS ck_users_public_id_insert \
                     BEFORE INSERT ON users WHEN NEW.public_id = '' \
                     BEGIN SELECT RAISE(ABORT, 'users.public_id must be set'); END",
                )
                .await?;
        }
        // Every stored refresh session was issued with the integer subject.
        manager
            .get_connection()
            .execute_unprepared("DELETE FROM auth_sessions")
            .await?;
        Ok(())
    }
}

/// Gives each account without a public id a fresh canonical UUID v4.
async fn backfill_public_ids(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    let db = manager.get_connection();
    let backend = manager.get_database_backend();
    let missing = db
        .query_all_raw(Statement::from_string(
            backend,
            "SELECT id FROM users WHERE public_id IS NULL OR public_id = ''",
        ))
        .await?;
    let update = match backend {
        DbBackend::Postgres => "UPDATE users SET public_id = $1 WHERE id = $2",
        _ => "UPDATE users SET public_id = ? WHERE id = ?",
    };
    for row in missing {
        let id: i64 = row.try_get_by_index(0)?;
        db.execute_raw(Statement::from_sql_and_values(
            backend,
            update,
            [uuid::Uuid::new_v4().to_string().into(), id.into()],
        ))
        .await?;
    }
    Ok(())
}
