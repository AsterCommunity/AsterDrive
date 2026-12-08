//! Migration steps shared by the upgrade tests.
//!
//! An upgrade test writes rows in the pre-adoption shape: it runs the production migration path
//! (Forge's migrations, then AsterDrive's) but stops AsterDrive's before the first Forge table
//! import, seeds the legacy tables, and then finishes with the real migration.

/// The first migration that moves legacy tables into Forge's.
pub const FIRST_FORGE_IMPORT: &str = "m20261208_000001_import_forge_runtime_leases";

/// Runs the production migration path (Forge's migrations, then AsterDrive's), stopping
/// AsterDrive's at `stop`. `Before(FIRST_FORGE_IMPORT)` gives the schema of the last release
/// before the Forge adoption, with `audit_logs`, `system_config`, `mail_outbox`,
/// `scheduled_tasks` and `runtime_leases` still Drive's.
pub async fn migrate_until(
    db: &sea_orm::DatabaseConnection,
    stop: aster_forge_db_migration::test_support::ProductMigrationStop,
) -> Result<(), aster_forge_db_migration::test_support::MigrateUntilError> {
    aster_forge_db_migration::test_support::run_product_migrations_until::<
        aster_drive_migration::Migrator,
    >(
        db,
        aster_drive_migration::forge_migrations(),
        &aster_drive_migration::database_migration_lock_options(),
        stop,
    )
    .await
    .map(|_| ())
}

/// Runs the production migration path (Forge's migrations, then the pending product ones) and
/// returns the Forge stores over the result.
pub async fn migrate_to_current(
    db: &sea_orm::DatabaseConnection,
) -> aster_drive::db::forge_stores::ForgeStores {
    aster_drive::db::connection::migrate(
        db,
        aster_forge_utils::id::RuntimeId::generate(),
        &aster_forge_crypto::MasterKey::generate(),
        std::sync::Arc::new(aster_forge_utils::time::SystemClock),
    )
    .await
    .expect("the database should migrate to the current schema")
}
