//! Reshapes `external_auth_providers` for Forge's external sign-in `ProviderPolicy`.
//!
//! - `auto_link_verified_email_enabled` is dropped: Forge never links an identity to an existing
//!   account by address; the owner signs in and links it.
//! - `require_email_verified` is dropped: whether a provider vouches for an address is Forge's
//!   judgement (the verified claim, authoritative domains, and provider kind).
//! - `authoritative_domains` (email domains the provider is authoritative for, stored as
//!   `allowed_domains` is) and `trusted_tenant` (a Microsoft Entra tenant ID) are added, empty:
//!   no release stored either.
//! - `auto_provision_enabled` stays Drive's account-creation switch and maps to Forge's
//!   `AccountCreation`.
//!
//! Idempotent (`has_column` guards). `down` restores the legacy schema shape with defaults.

use aster_forge_db_migration::ddl::{large_text, short_text};
use sea_orm_migration::prelude::*;

const PROVIDERS: &str = "external_auth_providers";
const AUTO_LINK_VERIFIED_EMAIL_ENABLED: &str = "auto_link_verified_email_enabled";
const REQUIRE_EMAIL_VERIFIED: &str = "require_email_verified";
const AUTHORITATIVE_DOMAINS: &str = "authoritative_domains";
const TRUSTED_TENANT: &str = "trusted_tenant";

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        for column in [AUTO_LINK_VERIFIED_EMAIL_ENABLED, REQUIRE_EMAIL_VERIFIED] {
            drop_column(manager, column).await?;
        }
        for column in [
            large_text(manager.get_database_backend(), AUTHORITATIVE_DOMAINS)
                .null()
                .to_owned(),
            short_text(TRUSTED_TENANT, 36).null().to_owned(),
        ] {
            add_column(manager, column).await?;
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        for column in [AUTHORITATIVE_DOMAINS, TRUSTED_TENANT] {
            drop_column(manager, column).await?;
        }
        for (column, default) in [
            (AUTO_LINK_VERIFIED_EMAIL_ENABLED, false),
            (REQUIRE_EMAIL_VERIFIED, true),
        ] {
            add_column(
                manager,
                ColumnDef::new(Alias::new(column))
                    .boolean()
                    .not_null()
                    .default(default)
                    .to_owned(),
            )
            .await?;
        }
        Ok(())
    }
}

async fn add_column(manager: &SchemaManager<'_>, column: ColumnDef) -> Result<(), DbErr> {
    let name = column.get_column_name();
    if manager.has_column(PROVIDERS, &name).await? {
        return Ok(());
    }
    manager
        .alter_table(
            Table::alter()
                .table(Alias::new(PROVIDERS))
                .add_column(column)
                .to_owned(),
        )
        .await
}

async fn drop_column(manager: &SchemaManager<'_>, column: &str) -> Result<(), DbErr> {
    if !manager.has_column(PROVIDERS, column).await? {
        return Ok(());
    }
    manager
        .alter_table(
            Table::alter()
                .table(Alias::new(PROVIDERS))
                .drop_column(Alias::new(column))
                .to_owned(),
        )
        .await
}
