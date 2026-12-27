//! Product migration policy for AsterDrive.
//!
//! Forge owns the migration lock, its transaction, the Forge-owned tables' migrations and the
//! schema check. This module declares the product's lock identity (the one startup has used
//! since the pre-Forge releases), the tables that prove an existing installation, the upgrade
//! floor and the Forge domains Drive extends.

use std::sync::Arc;

use aster_forge_db::clock::Clock;
use aster_forge_db_migration::{ForgeMigrations, MigrationLockOptions, UpgradeFloor};
use aster_forge_utils::reverse_dns::ReverseDns;
use aster_forge_utils::time::SystemClock;

/// Product reverse-DNS identifier: the scheduled task namespace and the config-sync namespace
/// (`com.astercosm.drive`).
pub const PRODUCT_NAMESPACE: ReverseDns = ReverseDns::new("com.astercosm.drive");

/// Persistent migration lock namespace. A deployment contract: it and its derived PostgreSQL
/// advisory key are the lock identity earlier releases used, so instances of older and newer
/// releases serialize on the same lock during a rolling upgrade.
pub const MIGRATION_LOCK_NAMESPACE: &str = "aster_drive:database_migrations";

/// The PostgreSQL advisory key earlier releases used; kept so a rolling upgrade shares the lock.
const POSTGRES_MIGRATION_LOCK_KEY: i64 = 0x4153_5445_5244_5249;
/// Migration lock wait timeout in seconds; earlier releases waited up to 300 seconds.
const MIGRATION_LOCK_TIMEOUT_SECONDS: u64 = 300;

/// Core product tables whose presence over an empty product history proves an existing
/// installation: a database that holds one of them without its migration records is refused
/// before any migration runs instead of being treated as new.
const EXISTING_INSTALL_MARKERS: &[&str] = &["users", "storage_policies", "folders", "files"];

/// The oldest release the current migration chain upgrades from: a database with any product
/// history must have applied the baseline migration (`v0.1.0`).
const UPGRADE_FLOOR: UpgradeFloor = UpgradeFloor::new(crate::BASELINE_MIGRATION_NAME, "v0.1.0");

/// The options every product migration run and history inspection uses: the lock identity, the
/// install markers, the upgrade floor, and no outer PostgreSQL transaction because Drive's
/// migrations include `CREATE INDEX CONCURRENTLY` and independently committed backfills. It
/// returns the options the Forge migration entry expects.
#[must_use]
pub fn database_migration_lock_options() -> MigrationLockOptions {
    MigrationLockOptions::new(MIGRATION_LOCK_NAMESPACE)
        .with_postgres_advisory_key(POSTGRES_MIGRATION_LOCK_KEY)
        .with_lock_timeout_seconds(MIGRATION_LOCK_TIMEOUT_SECONDS)
        .without_postgres_transaction()
        .with_upgrade_floor(UPGRADE_FLOOR)
        .with_existing_install_markers(EXISTING_INSTALL_MARKERS)
        .with_preflight(crate::totp_import::preflight)
}

/// The Forge domains Drive uses, one migration set each. Dropping a domain whose entries
/// already ran is refused at startup as an unknown Forge history.
pub fn forge_migrations() -> ForgeMigrations {
    ForgeMigrations::new()
        .extend(aster_forge_runtime::migrations())
        .extend(aster_forge_tasks::migrations())
        .extend(aster_forge_config::system::migrations())
        .extend(aster_forge_mail::migrations())
        .extend(aster_forge_audit::migrations())
        .extend(aster_forge_auth::accounts::migrations())
        .extend(aster_forge_auth::verification::migrations())
        .extend(aster_forge_auth::external::store::migrations())
        .extend(aster_forge_auth::mfa::migrations())
}

/// The process's clock over the system wall clock. Startup builds the one clock handle and
/// shares it with the stores; tests without time control use this too.
#[must_use]
pub fn system_clock() -> Clock {
    Clock::new(Arc::new(SystemClock))
}
