//! Import `scheduled_tasks` into `aster_forge_scheduled_tasks`, moving the `aster_drive`
//! namespace to `com.astercosm.drive`.
//!
//! Part of the AsterForge 0.1.0-beta.1 adoption: Forge owns its infrastructure tables
//! (`aster_forge_*`, created by the Forge migration sets that `run` executes first). This copies
//! the legacy table's rows into the Forge table and drops the legacy table; on a fresh install it
//! drops the empty legacy table. The adoption release needs a hard cutover: stop old instances
//! before the new one migrates.

use aster_forge_tasks::legacy::NamespaceRename;
use aster_forge_utils::reverse_dns::ReverseDns;
use sea_orm_migration::prelude::*;

/// The scheduled task namespace AsterDrive used before reverse-DNS namespaces.
const LEGACY_NAMESPACE: NamespaceRename =
    NamespaceRename::new("aster_drive", ReverseDns::new("com.astercosm.drive"));

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        aster_forge_tasks::legacy::import(&[LEGACY_NAMESPACE])
            .run(manager)
            .await?;
        Ok(())
    }
}
