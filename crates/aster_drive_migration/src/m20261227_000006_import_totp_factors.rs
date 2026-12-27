//! Imports Drive's active legacy TOTP factors (`mfa_factors`) into Forge's
//! `aster_forge_auth_totp_factors` with `TotpImport`, re-sealing each secret under Forge's keys
//! and carrying over its enabled time and latest used time step.
//!
//! The legacy tables stay in place: `mfa_factors` and `mfa_totp_used_steps` are kept for audit
//! and history (Drive's published tables are not dropped here), and `mfa_recovery_codes` keeps
//! working through Forge's `LegacyRecoveryCodes` hook until 1.0. Runs after the account import
//! (`m20261227_000001_import_accounts`), so every factor's account exists in Forge's account
//! table. An unreadable factor refuses the migration and is reported by the upgrade preflight;
//! rerunning after the import already ran is a no-op (`AlreadyImported`). Irreversible: `down`
//! refuses.
//!
//! TODO(1.0): part of the adoption of Forge's MFA tables; remove with the import when the history
//! is squashed into a baseline that starts after the adoption (0.1.0).

use sea_orm_migration::prelude::*;

use crate::totp_import;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        totp_import::import(manager).await
    }

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        Err(DbErr::Migration(
            "the TOTP factor import is irreversible; restore a pre-upgrade backup".to_owned(),
        ))
    }
}
