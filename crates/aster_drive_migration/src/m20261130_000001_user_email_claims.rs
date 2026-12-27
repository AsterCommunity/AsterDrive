//! One row per email address claimed by an account, as its email or as its pending email change.
//!
//! `users.email` and `users.pending_email` have separate unique indexes, so a registration and a
//! concurrent email change could both commit the same address (#791). Every write of either column
//! now claims the address here in the same transaction; the unique `email` index decides the race
//! on every backend.
//!
//! Backfill: every account claims its email. A pending change claims its address unless another
//! account already owns it as its email — a lost race of the old scheme — in which case the
//! pending change is cleared, as confirming it could only fail.

#![expect(
    clippy::disallowed_methods,
    reason = "shipped migration: its DDL is released"
)]

use aster_forge_db::ExecuteSql;
use sea_orm_migration::prelude::*;

const EMAIL_UNIQUE_INDEX: &str = "idx_user_email_claims_email";
const USER_KIND_UNIQUE_INDEX: &str = "idx_user_email_claims_user_kind";

#[derive(DeriveMigrationName)]
pub struct Migration;

#[derive(DeriveIden)]
enum UserEmailClaims {
    Table,
    Id,
    UserId,
    Email,
    Kind,
}

#[derive(DeriveIden)]
enum Users {
    Table,
    Id,
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .create_table(
                Table::create()
                    .table(UserEmailClaims::Table)
                    .if_not_exists()
                    .col(aster_forge_db_migration::big_integer_primary_key(
                        UserEmailClaims::Id,
                    ))
                    .col(
                        ColumnDef::new(UserEmailClaims::UserId)
                            .big_integer()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(UserEmailClaims::Email)
                            .string_len(255)
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(UserEmailClaims::Kind)
                            .string_len(16)
                            .not_null(),
                    )
                    .foreign_key(
                        ForeignKey::create()
                            .from(UserEmailClaims::Table, UserEmailClaims::UserId)
                            .to(Users::Table, Users::Id)
                            .on_delete(ForeignKeyAction::Cascade),
                    )
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name(EMAIL_UNIQUE_INDEX)
                    .table(UserEmailClaims::Table)
                    .col(UserEmailClaims::Email)
                    .unique()
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name(USER_KIND_UNIQUE_INDEX)
                    .table(UserEmailClaims::Table)
                    .col(UserEmailClaims::UserId)
                    .col(UserEmailClaims::Kind)
                    .unique()
                    .to_owned(),
            )
            .await?;
        backfill(manager).await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(
                Table::drop()
                    .table(UserEmailClaims::Table)
                    .if_exists()
                    .to_owned(),
            )
            .await
    }
}

async fn backfill(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    let db = manager.get_connection();
    // `users.email` is unique, so the emails never collide with each other.
    db.execute_sql(
        "INSERT INTO user_email_claims (user_id, email, kind) \
         SELECT id, email, 'email' FROM users",
    )
    .await?;
    // `users.pending_email` is unique too; only an account's email can already own it. Reading
    // `users` rather than the claims being inserted keeps MySQL from rejecting the subquery.
    db.execute_sql(
        "INSERT INTO user_email_claims (user_id, email, kind) \
         SELECT id, pending_email, 'pending_email' FROM users \
         WHERE pending_email IS NOT NULL \
         AND NOT EXISTS (SELECT 1 FROM users owner WHERE owner.email = users.pending_email)",
    )
    .await?;
    db.execute_sql(
        "UPDATE users SET pending_email = NULL \
         WHERE pending_email IS NOT NULL \
         AND NOT EXISTS (SELECT 1 FROM user_email_claims claim \
         WHERE claim.user_id = users.id AND claim.kind = 'pending_email')",
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm_migration::sea_orm::{ConnectionTrait, Database, DbBackend, Statement};

    #[tokio::test]
    async fn backfill_claims_every_address_and_clears_pending_changes_that_lost() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.execute_unprepared_sql(
            "PRAGMA foreign_keys = ON; \
             CREATE TABLE users (id INTEGER PRIMARY KEY, email TEXT NOT NULL UNIQUE, \
             pending_email TEXT UNIQUE); \
             INSERT INTO users (id, email, pending_email) VALUES \
             (1, 'alice@example.com', NULL), \
             (2, 'bob@example.com', 'bob-next@example.com'), \
             (3, 'carol@example.com', 'alice@example.com'), \
             (4, 'dave@example.com', 'dave@example.com');",
            None,
        )
        .await
        .unwrap();
        let manager = SchemaManager::new(&db);

        Migration.up(&manager).await.unwrap();
        let claims = db
            .query_all_raw(Statement::from_string(
                DbBackend::Sqlite,
                "SELECT user_id, email, kind FROM user_email_claims ORDER BY user_id, kind",
            ))
            .await
            .unwrap()
            .into_iter()
            .map(|row| {
                (
                    row.try_get_by_index::<i64>(0).unwrap(),
                    row.try_get_by_index::<String>(1).unwrap(),
                    row.try_get_by_index::<String>(2).unwrap(),
                )
            })
            .collect::<Vec<_>>();
        let claim =
            |user_id: i64, email: &str, kind: &str| (user_id, email.to_string(), kind.to_string());
        assert_eq!(
            claims,
            [
                claim(1, "alice@example.com", "email"),
                claim(2, "bob@example.com", "email"),
                claim(2, "bob-next@example.com", "pending_email"),
                claim(3, "carol@example.com", "email"),
                claim(4, "dave@example.com", "email"),
            ]
        );
        let pending = db
            .query_all_raw(Statement::from_string(
                DbBackend::Sqlite,
                "SELECT id, pending_email FROM users ORDER BY id",
            ))
            .await
            .unwrap()
            .into_iter()
            .map(|row| {
                (
                    row.try_get_by_index::<i64>(0).unwrap(),
                    row.try_get_by_index::<Option<String>>(1).unwrap(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            pending,
            [
                (1, None),
                (2, Some("bob-next@example.com".to_string())),
                (3, None),
                (4, None),
            ]
        );

        // The address is claimed once across both kinds.
        assert!(
            db.execute_sql(
                "INSERT INTO user_email_claims (user_id, email, kind) \
                 VALUES (1, 'bob-next@example.com', 'pending_email')"
            )
            .await
            .is_err()
        );
        // One claim per account and kind.
        assert!(
            db.execute_sql(
                "INSERT INTO user_email_claims (user_id, email, kind) \
                 VALUES (2, 'other@example.com', 'pending_email')"
            )
            .await
            .is_err()
        );
        // Claims follow their account.
        db.execute_sql("DELETE FROM users WHERE id = 2")
            .await
            .unwrap();
        let remaining = db
            .query_one_raw(Statement::from_string(
                DbBackend::Sqlite,
                "SELECT COUNT(*) FROM user_email_claims WHERE user_id = 2",
            ))
            .await
            .unwrap()
            .unwrap()
            .try_get_by_index::<i64>(0)
            .unwrap();
        assert_eq!(remaining, 0);

        Migration.down(&manager).await.unwrap();
        assert!(!manager.has_table("user_email_claims").await.unwrap());
    }
}
