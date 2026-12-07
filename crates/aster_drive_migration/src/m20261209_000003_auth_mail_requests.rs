//! `auth_mail_requests`: the deferred account-mail requests (#806).
//!
//! Public requests that would mail an account (password reset, activation resend, email change)
//! record their validated input here and answer; the mail worker resolves the account, decides
//! eligibility and cooldowns on the locked account row, and deletes the row in the transaction
//! that issues the link and queues the mail. An email change names its account, and deleting the
//! account deletes its requests.
use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[derive(DeriveIden)]
enum AuthMailRequests {
    Table,
    Id,
    Kind,
    UserId,
    Address,
    IpAddress,
    UserAgent,
    CreatedAt,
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
                    .table(AuthMailRequests::Table)
                    .if_not_exists()
                    .col(aster_forge_db_migration::big_integer_primary_key(
                        AuthMailRequests::Id,
                    ))
                    .col(
                        ColumnDef::new(AuthMailRequests::Kind)
                            .string_len(32)
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(AuthMailRequests::UserId)
                            .big_integer()
                            .null(),
                    )
                    .col(
                        ColumnDef::new(AuthMailRequests::Address)
                            .string_len(255)
                            .not_null(),
                    )
                    .col(ColumnDef::new(AuthMailRequests::IpAddress).text().null())
                    .col(ColumnDef::new(AuthMailRequests::UserAgent).text().null())
                    .col(
                        aster_forge_db_migration::utc_date_time_column(
                            manager,
                            AuthMailRequests::CreatedAt,
                        )
                        .not_null(),
                    )
                    .foreign_key(
                        ForeignKey::create()
                            .from(AuthMailRequests::Table, AuthMailRequests::UserId)
                            .to(Users::Table, Users::Id)
                            .on_delete(ForeignKeyAction::Cascade),
                    )
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(
                Table::drop()
                    .table(AuthMailRequests::Table)
                    .if_exists()
                    .to_owned(),
            )
            .await
    }
}
