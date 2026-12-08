//! Integration tests of Drive's migration step: the v0.7.3 upgrade floor and the migrations after
//! it. The Forge table imports are tested in `upgrade.rs`; the SQLite-safe step is Forge's.

use crate::common;

use aster_drive_migration::{Migrator, MigratorTrait};
use aster_forge_db_migration::test_support::ProductMigrationStop;
use aster_forge_db_migration::{ForgeMigrationsError, ProductHistory};
use sea_orm::{ConnectionTrait, Database, DatabaseConnection, Statement};

// TODO(AF #403): one schema-equals-entities check per backend (Drive's entity tables plus the
// Forge domain sets Drive migrates with) once `assert_schema_equals_entities` accepts a product's
// database.

const RETIRE_CLAIMED_BLOBS_MIGRATION: &str = "m20261130_000002_retire_claimed_blobs_from_dedup_key";
const RETIRE_CLAIMED_BLOBS_OLD_INDEX: &str = "idx_file_blobs_hash_policy_backing";
const RETIRE_CLAIMED_BLOBS_NEW_INDEX: &str = "idx_file_blobs_hash_policy_backing_adoptable";

fn steps_before_migration(migration_name: &str) -> u32 {
    let migrations = Migrator::migrations();
    let position = migrations
        .iter()
        .position(|migration| migration.name() == migration_name)
        .unwrap_or_else(|| panic!("{migration_name} migration should be registered"));
    u32::try_from(position).expect("migration step count should fit u32")
}

/// #787: claimed generations retire from the `(hash, policy_id, backing)`
/// deduplication key. Existing claimed rows become `adoptable = NULL`, live
/// rows `TRUE`; afterwards a live generation may coexist with any number of
/// claimed ones, but two live generations still conflict. Rollback refuses
/// while a key holds more than one row.
/// Applies the schema before the dedup-key migration and seeds one policy; returns its id.
async fn retire_claimed_blobs_fixture(db: &DatabaseConnection) -> i64 {
    Migrator::up(
        db,
        Some(steps_before_migration(RETIRE_CLAIMED_BLOBS_MIGRATION)),
    )
    .await
    .expect("schema before the dedup key migration should apply");
    db.execute_unprepared(
        "INSERT INTO storage_policies (\
            name, connector_id, storage_config, max_file_size, allowed_types, \
            is_default, chunk_size, created_at, updated_at\
         ) VALUES ('retire-claimed-blobs-policy', 'asterdrive.storage.local', '{}', 0, '[]', \
                   FALSE, 0, '2026-11-30 00:00:00', '2026-11-30 00:00:00')",
    )
    .await
    .expect("storage policy fixture should insert");
    db.query_one_raw(Statement::from_string(
        db.get_database_backend(),
        "SELECT id FROM storage_policies WHERE name = 'retire-claimed-blobs-policy'",
    ))
    .await
    .unwrap()
    .expect("policy should exist")
    .try_get_by_index(0)
    .unwrap()
}

fn insert_blob(policy_id: i64, id: i64, hash: &str, ref_count: i32) -> String {
    format!(
        "INSERT INTO file_blobs \
         (id, hash, size, policy_id, storage_path, backing, ref_count, created_at, updated_at) \
         VALUES ({id}, '{hash}', 1, {policy_id}, 'objects/{id}', 'stored', {ref_count}, \
                 '2026-11-30 00:00:00', '2026-11-30 00:00:00')"
    )
}

async fn assert_retire_claimed_blobs_upgrade_on_backend(db: &DatabaseConnection) {
    let policy_id = retire_claimed_blobs_fixture(db).await;
    let backend = db.get_database_backend();
    for statement in [
        insert_blob(policy_id, 81130, "live-hash", 1),
        insert_blob(policy_id, 81131, "claimed-hash", -1),
    ] {
        db.execute_unprepared(&statement)
            .await
            .expect("pre-migration blob should insert");
    }

    Migrator::up(db, Some(1))
        .await
        .expect("dedup key migration should apply");
    let adoptable = |id: i64| async move {
        db.query_one_raw(Statement::from_string(
            backend,
            format!("SELECT adoptable FROM file_blobs WHERE id = {id}"),
        ))
        .await
        .unwrap()
        .expect("blob should remain")
        .try_get_by_index::<Option<bool>>(0)
        .unwrap()
    };
    assert_eq!(adoptable(81130).await, Some(true));
    assert_eq!(adoptable(81131).await, None);

    // A new live generation next to the claimed one is accepted ...
    db.execute_unprepared(&insert_blob(policy_id, 81132, "claimed-hash", 1))
        .await
        .expect("a live generation must coexist with a claimed one");
    // ... but a second live generation of a key still conflicts.
    assert!(
        db.execute_unprepared(&insert_blob(policy_id, 81133, "live-hash", 1))
            .await
            .is_err()
    );
}

/// MySQL commits each DDL statement, so a failed upgrade can leave the column added without the
/// index swap. Rerunning the migration resumes from there.
async fn assert_retire_claimed_blobs_resumes_a_partial_upgrade(db: &DatabaseConnection) {
    let policy_id = retire_claimed_blobs_fixture(db).await;
    db.execute_unprepared(&insert_blob(policy_id, 81130, "live-hash", 1))
        .await
        .expect("pre-migration blob should insert");
    db.execute_unprepared("ALTER TABLE file_blobs ADD COLUMN adoptable BOOLEAN NULL DEFAULT TRUE")
        .await
        .expect("partial upgrade fixture should add the column");

    Migrator::up(db, Some(1))
        .await
        .expect("dedup key migration should resume a partial upgrade");
    let manager = aster_drive_migration::SchemaManager::new(db);
    assert!(
        manager
            .has_index("file_blobs", RETIRE_CLAIMED_BLOBS_NEW_INDEX)
            .await
            .unwrap()
    );
    assert!(
        !manager
            .has_index("file_blobs", RETIRE_CLAIMED_BLOBS_OLD_INDEX)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn retire_claimed_blobs_upgrade_sqlite() {
    for scenario in 0..2 {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        if scenario == 0 {
            assert_retire_claimed_blobs_upgrade_on_backend(&db).await;
        } else {
            assert_retire_claimed_blobs_resumes_a_partial_upgrade(&db).await;
        }
    }
}

#[tokio::test]
async fn retire_claimed_blobs_upgrade_postgres() {
    let db = Database::connect(common::postgres_empty_test_database_url().await)
        .await
        .unwrap();
    assert_retire_claimed_blobs_upgrade_on_backend(&db).await;
    let db = Database::connect(common::postgres_empty_test_database_url().await)
        .await
        .unwrap();
    assert_retire_claimed_blobs_resumes_a_partial_upgrade(&db).await;
}

#[tokio::test]
async fn retire_claimed_blobs_upgrade_mysql() {
    let db = Database::connect(common::mysql_empty_test_database_url().await)
        .await
        .unwrap();
    assert_retire_claimed_blobs_upgrade_on_backend(&db).await;
    let db = Database::connect(common::mysql_empty_test_database_url().await)
        .await
        .unwrap();
    assert_retire_claimed_blobs_resumes_a_partial_upgrade(&db).await;
}

/// A migrated SQLite database for the floor tests: Forge's SQLite step needs a single-connection
/// writer pool.
async fn single_writer_sqlite() -> DatabaseConnection {
    aster_drive::db::connection::open(
        &aster_forge_db::DatabaseConfig {
            url: "sqlite::memory:".into(),
            pool_size: 1,
            retry_count: 0,
        },
        &aster_drive_metrics::NoopMetrics::arc(),
    )
    .await
    .unwrap()
    .writer()
    .clone()
}

async fn product_history(db: &DatabaseConnection) -> Result<ProductHistory, ForgeMigrationsError> {
    aster_forge_db_migration::inspect_product_history::<Migrator, _>(
        db,
        &aster_drive_migration::database_migration_lock_options(),
    )
    .await
}

/// Whether the v0.7.3 floor migration's column exists: a refused run must not have applied it.
async fn has_floor_migration_column(db: &DatabaseConnection) -> bool {
    aster_drive_migration::SchemaManager::new(db)
        .has_column("webdav_accounts", "access_mode")
        .await
        .expect("the schema should read")
}

#[tokio::test]
async fn a_history_older_than_v0_7_3_is_refused_before_any_change() {
    let db = single_writer_sqlite().await;
    common::migrations::migrate_until(
        &db,
        ProductMigrationStop::Before(aster_drive_migration::UPGRADE_FLOOR.migration()),
    )
    .await
    .expect("the history just before v0.7.3 should apply");
    assert!(!has_floor_migration_column(&db).await);

    // The CLI preflight and `doctor` refuse it as the run does.
    assert!(matches!(
        product_history(&db).await,
        Err(ForgeMigrationsError::BelowUpgradeFloor(floor))
            if floor == aster_drive_migration::UPGRADE_FLOOR
    ));

    let error = aster_drive_migration::run(&db)
        .await
        .expect_err("a pre-v0.7.3 history must be refused");
    assert!(
        matches!(error, ForgeMigrationsError::BelowUpgradeFloor(floor)
            if floor == aster_drive_migration::UPGRADE_FLOOR),
        "unexpected error: {error}"
    );
    assert!(
        error
            .to_string()
            .contains("upgrade to v0.7.3 and start it once, then upgrade to this release"),
        "the refusal tells the operator what to do: {error}"
    );
    assert!(
        !has_floor_migration_column(&db).await,
        "the refusal must not apply the floor migration or any after it"
    );
}

#[tokio::test]
async fn a_v0_7_3_history_upgrades() {
    let db = single_writer_sqlite().await;
    common::migrations::migrate_until(
        &db,
        ProductMigrationStop::Through(aster_drive_migration::UPGRADE_FLOOR.migration()),
    )
    .await
    .expect("the v0.7.3 history should apply");

    let history = product_history(&db).await.unwrap();
    assert!(matches!(history, ProductHistory::Current { .. }));
    assert_eq!(
        history.pending().first().map(String::as_str),
        Some("m20261130_000001_user_email_claims")
    );

    assert!(has_floor_migration_column(&db).await);
    assert_eq!(
        history.applied().last().map(String::as_str),
        Some(aster_drive_migration::UPGRADE_FLOOR.migration())
    );

    aster_drive_migration::run(&db)
        .await
        .expect("a v0.7.3 history should upgrade");
    assert_eq!(
        product_history(&db).await.unwrap().applied(),
        aster_drive_migration::current_migration_names()
    );
}
