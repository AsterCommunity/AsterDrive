//! Migration steps shared by the upgrade tests.
//!
//! Drive's migrations run after Forge's own (`aster_drive_migration::run`); the product-only
//! `CurrentMigrator` reaches the Forge table imports only on a database whose Forge tables exist.
//! A test that seeds the pre-adoption schema therefore stops before the first import, then runs
//! the real migration path.

use aster_drive_migration::{CurrentMigrator, MigratorTrait};
use sea_orm::DatabaseConnection;

/// The first migration that moves legacy tables into Forge's.
pub const FIRST_FORGE_IMPORT: &str = "m20261208_000001_import_forge_runtime_leases";

/// Applies every pending product migration before the Forge table imports: the schema of the
/// last release before the Forge adoption, with `audit_logs`, `system_config`, `mail_outbox`,
/// `scheduled_tasks` and `runtime_leases` still Drive's.
pub async fn migrate_before_forge_import(db: &DatabaseConnection) -> Result<(), sea_orm::DbErr> {
    let target = CurrentMigrator::migrations()
        .iter()
        .position(|migration| migration.name() == FIRST_FORGE_IMPORT)
        .expect("the first Forge import migration should be registered");
    let applied = CurrentMigrator::get_applied_migrations(db).await?.len();
    CurrentMigrator::up(db, Some(u32::try_from(target - applied).unwrap())).await
}

/// Runs the production migration path (Forge's migrations, then the pending product ones) and
/// returns the Forge stores over the result.
pub async fn migrate_to_current(
    db: &DatabaseConnection,
) -> aster_drive::db::forge_stores::ForgeStores {
    aster_drive::db::connection::migrate(db, aster_forge_utils::id::RuntimeId::generate())
        .await
        .expect("the database should migrate to the current schema")
}
