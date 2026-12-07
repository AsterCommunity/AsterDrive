//! Import `runtime_leases` into `aster_forge_runtime_leases`.
//!
//! Part of the AsterForge 0.1.0-beta.1 adoption: Forge owns its infrastructure tables
//! (`aster_forge_*`, created by the Forge migration sets that `run` executes first). This copies
//! the legacy table's rows into the Forge table and drops the legacy table; on a fresh install it
//! drops the empty legacy table. The adoption release needs a hard cutover: stop old instances
//! before the new one migrates.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        aster_forge_runtime::legacy::import().run(manager).await?;
        Ok(())
    }
}
