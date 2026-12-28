//! Copies the legacy `users` into Forge's account table (`aster_forge_auth_accounts`) with
//! `aster_forge_auth::accounts::import::AccountImport`, ids kept, and reshapes `users` into the
//! per-account product table `account_profiles`.
//!
//! Each legacy account becomes a Forge account by Forge's rules (configured in
//! [`crate::drive_accounts`]): id copied, public id generated, username parsed with Drive's
//! 4 to 16 ASCII rule, address stored canonical, password hash/status/`must_change_password`/
//! session version/timestamps copied, `email_verified_at` set as `Assumed` or an unverified
//! account awaiting activation, and every session version moved on so every token issued before
//! the upgrade ends. `pending_email` is cleared; an email change in progress is asked for again,
//! and its unique index is dropped first: only a confirmed address owns an address now.
//!
//! Before the reshape:
//! 1. the username/email search objects on `users` go (SQLite FTS with its triggers, PostgreSQL
//!    trigram indexes, MySQL fulltext index), because the account search is Forge's from now on;
//! 2. the `user_profiles` columns (`display_name`, `wopi_user_info`, `avatar_source`,
//!    `avatar_key`, `avatar_version`) move into `users` with their old lengths and defaults and
//!    are filled from `user_profiles`, which is then dropped, so Drive keeps one per-account
//!    table.
//!
//! Then Forge's `AccountImport::reshape` drops the moved columns, makes `id` a key to the
//! account table (`ON DELETE RESTRICT`) without a counter of its own, and renames the table to
//! `account_profiles`; Drive's keys to `users.id` follow the rename on every backend. Finally the
//! display-name search is created on `account_profiles` (PostgreSQL trigram and MySQL fulltext;
//! none on SQLite, as before).
//!
//! Every step is judged from the catalog, so a rerun after a crash between statements (MySQL
//! commits each DDL statement) continues where it stopped. Irreversible: `down` refuses.
//!
//! TODO(1.0): part of the adoption of Forge's account table; remove when the history is squashed
//! into a baseline that starts after the adoption (0.1.0).
use aster_forge_auth::ACCOUNT_PROFILES_TABLE;
use aster_forge_db::ExecuteSql as _;
use aster_forge_db_migration::{SqliteFtsConfig, ddl};
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::DatabaseBackend;

use crate::drive_accounts::{self, USERS};

/// The legacy profile table, folded into `users` before the reshape.
const USER_PROFILES: &str = "user_profiles";

/// The SQLite username search, as `m20260512_000001_baseline_schema` created it.
const SQLITE_USERNAME_SEARCH: SqliteFtsConfig<'static> = SqliteFtsConfig {
    virtual_table: "users_search_fts",
    source_table: USERS,
    columns: &["username", "email"],
    insert_trigger: "trg_users_search_fts_ai",
    delete_trigger: "trg_users_search_fts_ad",
    update_trigger: "trg_users_search_fts_au",
};

/// The PostgreSQL username trigram index.
const POSTGRES_USERNAME_SEARCH: &str = "idx_users_username_trgm";
/// The PostgreSQL email trigram index.
const POSTGRES_EMAIL_SEARCH: &str = "idx_users_email_trgm";
/// The MySQL username/email `FULLTEXT` index.
const MYSQL_USERNAME_SEARCH: &str = "idx_users_search_fulltext";

/// The PostgreSQL display name trigram index on the profile table.
const POSTGRES_DISPLAY_NAME_SEARCH: &str = "idx_account_profiles_display_name_trgm";
/// The MySQL display name `FULLTEXT` index on the profile table.
const MYSQL_DISPLAY_NAME_SEARCH: &str = "ftx_account_profiles_display_name";

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        if manager.has_table(USERS).await? {
            drop_pending_email_uniqueness(manager).await?;
            drop_username_search(manager).await?;
            fold_user_profiles(manager).await?;
        }
        let import = drive_accounts::import();
        import.run(manager).await?;
        import.reshape(manager).await?;
        create_display_name_search(manager).await
    }

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        Err(DbErr::Migration(
            "the account import and the reshape of users are irreversible; restore a pre-upgrade backup"
                .to_owned(),
        ))
    }
}

/// The unique index on the legacy pending address; pending changes reserve nothing now.
async fn drop_pending_email_uniqueness(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    aster_forge_db_migration::drop_index_if_exists(
        manager.get_connection(),
        USERS,
        "idx_users_pending_email",
    )
    .await
}

/// Step 1: the username/email search objects on `users`, each if present.
async fn drop_username_search(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    match manager.get_database_backend() {
        DatabaseBackend::Sqlite => {
            aster_forge_db_migration::drop_sqlite_fts(manager, &[SQLITE_USERNAME_SEARCH]).await
        }
        DatabaseBackend::Postgres => {
            manager
                .drop_index(aster_forge_db_migration::postgres_drop_index(
                    POSTGRES_USERNAME_SEARCH,
                ))
                .await?;
            manager
                .drop_index(aster_forge_db_migration::postgres_drop_index(
                    POSTGRES_EMAIL_SEARCH,
                ))
                .await
        }
        DatabaseBackend::MySql => {
            if manager.has_index(USERS, MYSQL_USERNAME_SEARCH).await? {
                manager
                    .drop_index(
                        Index::drop()
                            .name(MYSQL_USERNAME_SEARCH)
                            .table(Alias::new(USERS))
                            .to_owned(),
                    )
                    .await?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Step 2: the `user_profiles` columns into `users`, filled, and `user_profiles` dropped.
async fn fold_user_profiles(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    // These columns are only searched or displayed, never compared as keys, so they keep the
    // default collation: `ddl::short_text` of the length `user_profiles` gave them.
    for column in [
        ddl::short_text("display_name", 64).null().to_owned(),
        ddl::short_text("wopi_user_info", 1024).null().to_owned(),
        ddl::short_text("avatar_source", 16)
            .not_null()
            .default("none")
            .to_owned(),
        ddl::short_text("avatar_key", 512).null().to_owned(),
        ColumnDef::new(Alias::new("avatar_version"))
            .integer()
            .not_null()
            .default(0)
            .to_owned(),
    ] {
        if !manager.has_column(USERS, &column.get_column_name()).await? {
            manager
                .alter_table(
                    Table::alter()
                        .table(Alias::new(USERS))
                        .add_column(column)
                        .to_owned(),
                )
                .await?;
        }
    }
    if !manager.has_table(USER_PROFILES).await? {
        return Ok(());
    }
    let from_profile = |column: &str| {
        format!("(SELECT p.{column} FROM {USER_PROFILES} p WHERE p.user_id = {USERS}.id)")
    };
    // A correlated fill over five columns: sea-query's update builder cannot express the outer
    // column reference, and the statement names no caller input.
    manager
        .get_connection()
        .execute_sql(&format!(
            "UPDATE {USERS} SET display_name = {}, wopi_user_info = {}, avatar_source = {}, \
             avatar_key = {}, avatar_version = {} WHERE id IN (SELECT user_id FROM {USER_PROFILES})",
            from_profile("display_name"),
            from_profile("wopi_user_info"),
            from_profile("avatar_source"),
            from_profile("avatar_key"),
            from_profile("avatar_version"),
        ))
        .await?;
    manager
        .drop_table(
            Table::drop()
                .table(Alias::new(USER_PROFILES))
                .if_exists()
                .to_owned(),
        )
        .await
}

/// Step 3: the display name search on the profile table, if missing.
async fn create_display_name_search(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    match manager.get_database_backend() {
        DatabaseBackend::Postgres => {
            if manager
                .has_index(ACCOUNT_PROFILES_TABLE, POSTGRES_DISPLAY_NAME_SEARCH)
                .await?
            {
                return Ok(());
            }
            manager
                .create_index(aster_forge_db_migration::postgres_trigram_index(
                    POSTGRES_DISPLAY_NAME_SEARCH,
                    ACCOUNT_PROFILES_TABLE,
                    "display_name",
                ))
                .await
        }
        DatabaseBackend::MySql => {
            if manager
                .has_index(ACCOUNT_PROFILES_TABLE, MYSQL_DISPLAY_NAME_SEARCH)
                .await?
            {
                return Ok(());
            }
            let sql = aster_forge_db_migration::mysql_fulltext_index_sql(
                MYSQL_DISPLAY_NAME_SEARCH,
                ACCOUNT_PROFILES_TABLE,
                &["display_name"],
            )?;
            let db = manager.get_connection();
            // The ngram parser drops every token that contains a stopword, as the baseline's
            // search setup did: build the index without them.
            db.execute_sql("SET SESSION innodb_ft_enable_stopword = OFF")
                .await?;
            let created = db.execute_sql(&sql).await;
            let restored = db
                .execute_sql("SET SESSION innodb_ft_enable_stopword = ON")
                .await;
            created?;
            restored?;
            Ok(())
        }
        DatabaseBackend::Sqlite | _ => Ok(()),
    }
}
