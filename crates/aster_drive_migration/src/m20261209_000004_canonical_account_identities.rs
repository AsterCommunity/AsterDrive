//! Account identities are stored in their canonical form (#809, #792).
//!
//! Forge's credential verifier and verification links compare usernames and addresses byte for
//! byte with the form Forge's parsers produce, so `users.username` (under Drive's username
//! policy, 4 to 16 ASCII letters, digits, `_` and `-`) and `users.email` (`NormalizedEmail`) are
//! brought to it through Forge's `CanonicalColumns`. Usernames are case-insensitive from now on
//! and stored lowercased.
//!
//! It runs after `m20261209_000002_confirmed_email_ownership`: that migration dropped the
//! pending-email unique index and the address claims, so only `users.username` and `users.email`
//! hold identities. Rows that collide once canonicalized, or no longer parse, refuse the
//! migration with their ids before anything changes; the operator corrects them and starts
//! again. On MySQL both columns become byte-exact (`utf8mb4_0900_bin`) in one `ALTER TABLE`, as
//! they share the `FULLTEXT` search index.
//!
//! Idempotent; irreversible (the original letter case is not kept). Upgrade every instance
//! together: an older instance would look canonical input up against the old values.

use aster_forge_auth::migrations::{CanonicalColumns, CanonicalForm, CanonicalTable};
use aster_forge_validation::username::UsernamePolicy;
use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

/// The account identities made canonical: `users.username` and `users.email`, in one table
/// entry (on MySQL they share the `FULLTEXT` index). `m20261209_000002_confirmed_email_ownership`
/// checks the same spec before any of the upgrade's DDL.
pub(crate) fn canonical_account_identities() -> CanonicalColumns {
    CanonicalColumns::new().table(
        CanonicalTable::new("users", "id")
            .unique(
                "username",
                CanonicalForm::Username(UsernamePolicy::ASCII_4_TO_16),
            )
            .unique("email", CanonicalForm::Email),
    )
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        canonical_account_identities().run(manager).await?;
        Ok(())
    }

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        Err(DbErr::Migration(
            "canonical usernames and addresses cannot be restored to their original spelling"
                .to_owned(),
        ))
    }
}
