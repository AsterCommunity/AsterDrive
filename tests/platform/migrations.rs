//! Integration tests of Drive's migration step: the SQLite-safe product step and the migrations
//! after the v0.7.3 upgrade floor. The Forge table imports are tested in `upgrade.rs`.

use crate::common;

use aster_drive_migration::{CurrentMigrator, MigratorTrait};
use sea_orm::{
    ConnectOptions, ConnectionTrait, Database, DatabaseConnection, DbBackend, Statement,
};

// TODO(AF #403): one schema-equals-entities check per backend (Drive's entity tables plus the
// Forge domain sets Drive migrates with) once `assert_schema_equals_entities` accepts a product's
// database.

const STORAGE_POLICY_CONNECTOR_CONFIGS_MIGRATION: &str =
    "m20260803_000002_storage_policy_connector_configs";
const ALLOW_CONNECTOR_POLICY_WRITES_WITH_LEGACY_SCHEMA_MIGRATION: &str =
    "m20260805_000001_allow_connector_policy_writes_with_legacy_schema";
const RETIRE_CLAIMED_BLOBS_MIGRATION: &str = "m20261130_000002_retire_claimed_blobs_from_dedup_key";
const RETIRE_CLAIMED_BLOBS_OLD_INDEX: &str = "idx_file_blobs_hash_policy_backing";
const RETIRE_CLAIMED_BLOBS_NEW_INDEX: &str = "idx_file_blobs_hash_policy_backing_adoptable";

// TODO(AF #402): the production_sqlite_migrator_* tests pin Drive's SQLite-safe product step
// (foreign keys off and restored, `foreign_key_check` with rollback, the single-writer check);
// they move to Forge with that step.
#[tokio::test]
async fn production_sqlite_migrator_rebuilds_referenced_storage_policy_parent_table() {
    let (db, _database_guard) =
        file_backed_sqlite_migration_database("storage-policy-parent-rebuild").await;
    CurrentMigrator::up(
        &db,
        Some(steps_before_migration(
            STORAGE_POLICY_CONNECTOR_CONFIGS_MIGRATION,
        )),
    )
    .await
    .expect("legacy storage policy schema should apply");
    insert_legacy_storage_policy(
        &db,
        LegacyStoragePolicyFixture {
            id: 301,
            driver_type: "s3",
            endpoint: "https://s3.example.test",
            bucket: "archive",
            base_path: "tenant/legacy",
            remote_node_id: None,
            remote_storage_target_key: None,
            options: r#"{"s3_region":"cn-beijing"}"#,
        },
    )
    .await;
    CurrentMigrator::up(&db, Some(2))
        .await
        .expect("connector config and credential schema migrations should apply");
    db.execute_unprepared(
        "INSERT INTO file_blobs (id, hash, storage_path, size, policy_id, ref_count, created_at, updated_at) \
         VALUES (401, 'compatibility-blob', 'compatibility-blob', 1, 301, 1, \
                 '2026-08-05T00:00:00Z', '2026-08-05T00:00:00Z')",
    )
    .await
    .expect("foreign-key fixture should reference the legacy storage policy");

    CurrentMigrator::up(&db, Some(1))
        .await
        .expect("compatibility migration should rebuild the referenced parent table");
    let (_, driver_type_default) =
        sqlite_column_type_and_default(&db, "storage_policies", "driver_type").await;
    assert_eq!(driver_type_default.as_deref(), Some("''"));
    assert_eq!(
        db.query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT policy_id FROM file_blobs WHERE id = 401",
        ))
        .await
        .expect("referencing blob lookup should succeed")
        .expect("referencing blob must survive the policy table rebuild")
        .try_get_by_index::<i64>(0)
        .expect("policy id should decode"),
        301,
        "rebuilding storage_policies must not cascade or detach referencing rows"
    );
    assert!(
        db.query_all_raw(Statement::from_string(
            DbBackend::Sqlite,
            "PRAGMA foreign_key_check",
        ))
        .await
        .expect("foreign-key check should execute")
        .is_empty()
    );
    assert_eq!(
        db.query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "PRAGMA foreign_keys",
        ))
        .await
        .expect("foreign-key state should be readable")
        .expect("foreign-key state should return one row")
        .try_get_by_index::<i64>(0)
        .expect("foreign-key state should decode"),
        1,
        "migration finalization must restore foreign-key enforcement"
    );
}

#[tokio::test]
async fn production_sqlite_migrator_rolls_back_failed_parent_table_rebuild_and_restores_fk_state() {
    let (db, _database_guard) =
        file_backed_sqlite_migration_database("storage-policy-rebuild-rollback").await;
    CurrentMigrator::up(
        &db,
        Some(steps_before_migration(
            ALLOW_CONNECTOR_POLICY_WRITES_WITH_LEGACY_SCHEMA_MIGRATION,
        )),
    )
    .await
    .expect("pre-compatibility migrations should apply");
    db.execute_unprepared("DROP INDEX idx_storage_policies_remote_node_id")
        .await
        .expect("fixture should release the production index name");
    db.execute_unprepared("CREATE TABLE migration_index_name_guard (id INTEGER PRIMARY KEY)")
        .await
        .expect("fixture should create an unrelated index owner");
    db.execute_unprepared(
        "CREATE INDEX idx_storage_policies_remote_node_id ON migration_index_name_guard (id)",
    )
    .await
    .expect("fixture should reserve the production index name");

    let error =
        aster_drive::db::connection::migrate(&db, aster_forge_utils::id::RuntimeId::generate())
            .await
            .map(|_| ())
            .expect_err("production migration coordinator should surface the rebuild failure");
    assert!(
        error
            .to_string()
            .contains("idx_storage_policies_remote_node_id"),
        "failure should retain the conflicting index context: {error}"
    );
    assert!(
        !sqlite_table_exists(&db, "storage_policies__legacy_driver_default_rebuild").await,
        "failed rebuild DDL should roll back with the Forge migration transaction"
    );
    assert!(
        !migration_is_applied(
            &db,
            ALLOW_CONNECTOR_POLICY_WRITES_WITH_LEGACY_SCHEMA_MIGRATION
        )
        .await,
        "failed migration must not commit its history row"
    );
    assert_eq!(
        sqlite_column_type_and_default(&db, "storage_policies", "driver_type")
            .await
            .1,
        None,
        "failed migration must not leave the compatibility default behind"
    );
    assert!(
        sqlite_foreign_keys_enabled(&db).await,
        "migration failure must restore the original foreign-key state"
    );
}

#[tokio::test]
async fn production_sqlite_migrator_rolls_back_when_foreign_key_check_finds_existing_violation() {
    let (db, _database_guard) =
        file_backed_sqlite_migration_database("storage-policy-foreign-key-check").await;
    CurrentMigrator::up(
        &db,
        Some(steps_before_migration(
            ALLOW_CONNECTOR_POLICY_WRITES_WITH_LEGACY_SCHEMA_MIGRATION,
        )),
    )
    .await
    .expect("pre-compatibility migrations should apply");
    db.execute_unprepared("PRAGMA foreign_keys = OFF")
        .await
        .expect("fixture should temporarily disable foreign keys");
    db.execute_unprepared(
        "INSERT INTO file_blobs (id, hash, storage_path, size, policy_id, ref_count, created_at, updated_at) \
         VALUES (402, 'orphaned-blob', 'orphaned-blob', 1, 999, 1, \
                 '2026-08-05T00:00:00Z', '2026-08-05T00:00:00Z')",
    )
    .await
    .expect("fixture should create an existing foreign-key violation");
    db.execute_unprepared("PRAGMA foreign_keys = ON")
        .await
        .expect("fixture should restore foreign-key enforcement before migration");

    let error =
        aster_drive::db::connection::migrate(&db, aster_forge_utils::id::RuntimeId::generate())
            .await
            .map(|_| ())
            .expect_err("foreign-key validation should reject the rebuilt schema");
    assert!(
        error.to_string().contains("foreign key violation"),
        "failure should identify the integrity check: {error}"
    );
    assert!(
        !migration_is_applied(
            &db,
            ALLOW_CONNECTOR_POLICY_WRITES_WITH_LEGACY_SCHEMA_MIGRATION
        )
        .await,
        "integrity failure must roll back the migration history row"
    );
    assert_eq!(
        sqlite_column_type_and_default(&db, "storage_policies", "driver_type")
            .await
            .1,
        None,
        "integrity failure must roll back the rebuilt table"
    );
    assert_eq!(
        db.query_all_raw(Statement::from_string(
            DbBackend::Sqlite,
            "PRAGMA foreign_key_check",
        ))
        .await
        .expect("foreign-key check should remain readable")
        .len(),
        1,
        "the pre-existing violation should remain, without new migration damage"
    );
    assert!(
        sqlite_foreign_keys_enabled(&db).await,
        "integrity failure must restore the original foreign-key state"
    );
}

#[tokio::test]
async fn production_sqlite_migrator_rejects_multi_connection_writer_pool() {
    let (db, _database_guard) = file_backed_sqlite_migration_database_with_max_connections(
        "multi-connection-migration-pool",
        2,
    )
    .await;

    let error =
        aster_drive::db::connection::migrate(&db, aster_forge_utils::id::RuntimeId::generate())
            .await
            .map(|_| ())
            .expect_err("SQLite migration coordinator should require one physical connection");
    assert!(
        error.to_string().contains("single-connection writer pool"),
        "configuration error should explain the invariant: {error}"
    );
    assert!(
        !sqlite_table_exists(&db, "seaql_migrations").await,
        "rejected pool configuration must not start schema migration"
    );
}

async fn file_backed_sqlite_migration_database(
    name: &str,
) -> (DatabaseConnection, aster_forge_utils::raii::TempDirGuard) {
    file_backed_sqlite_migration_database_with_max_connections(name, 1).await
}

async fn file_backed_sqlite_migration_database_with_max_connections(
    name: &str,
    max_connections: u32,
) -> (DatabaseConnection, aster_forge_utils::raii::TempDirGuard) {
    let directory = std::env::temp_dir().join(format!(
        "asterdrive-{name}-{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&directory)
        .expect("file-backed SQLite migration directory should be created");
    let guard = aster_forge_utils::raii::TempDirGuard::new(
        directory.clone(),
        "file-backed SQLite migration database",
    );
    let mut options = ConnectOptions::new(format!(
        "sqlite://{}?mode=rwc",
        directory.join("migration.sqlite").display()
    ));
    options.max_connections(max_connections).min_connections(1);
    let database = Database::connect(options)
        .await
        .expect("file-backed SQLite migration database should connect");
    database
        .execute_unprepared("PRAGMA foreign_keys = ON")
        .await
        .expect("file-backed SQLite migration database should enforce foreign keys");
    (database, guard)
}

async fn sqlite_foreign_keys_enabled(db: &DatabaseConnection) -> bool {
    db.query_one_raw(Statement::from_string(
        DbBackend::Sqlite,
        "PRAGMA foreign_keys",
    ))
    .await
    .expect("foreign-key state should be readable")
    .expect("foreign-key state should return one row")
    .try_get_by_index::<i64>(0)
    .expect("foreign-key state should decode")
        != 0
}

async fn migration_is_applied(db: &DatabaseConnection, migration_name: &str) -> bool {
    let statement = Statement::from_sql_and_values(
        DbBackend::Sqlite,
        "SELECT COUNT(*) FROM seaql_migrations WHERE version = ?",
        [migration_name.into()],
    );
    db.query_one_raw(statement)
        .await
        .expect("migration history should be readable")
        .expect("migration history count should return one row")
        .try_get_by_index::<i64>(0)
        .expect("migration history count should decode")
        != 0
}

struct LegacyStoragePolicyFixture<'a> {
    id: i64,
    driver_type: &'a str,
    endpoint: &'a str,
    bucket: &'a str,
    base_path: &'a str,
    remote_node_id: Option<i64>,
    remote_storage_target_key: Option<&'a str>,
    options: &'a str,
}

async fn insert_legacy_storage_policy(
    db: &DatabaseConnection,
    fixture: LegacyStoragePolicyFixture<'_>,
) {
    let LegacyStoragePolicyFixture {
        id,
        driver_type,
        endpoint,
        bucket,
        base_path,
        remote_node_id,
        remote_storage_target_key,
        options,
    } = fixture;
    db.execute_raw(Statement::from_sql_and_values(
        DbBackend::Sqlite,
        "INSERT INTO storage_policies (\
            id, name, driver_type, endpoint, bucket, access_key, secret_key, base_path, \
            remote_node_id, remote_storage_target_key, max_file_size, allowed_types, options, \
            is_default, chunk_size, created_at, updated_at\
         ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 0, '[]', ?, 0, 5242880, ?, ?)",
        [
            id.into(),
            format!("policy-{id}").into(),
            driver_type.into(),
            endpoint.into(),
            bucket.into(),
            "legacy-access-key".into(),
            "legacy-secret-key".into(),
            base_path.into(),
            remote_node_id.into(),
            remote_storage_target_key.into(),
            options.into(),
            chrono::Utc::now().into(),
            chrono::Utc::now().into(),
        ],
    ))
    .await
    .expect("legacy storage policy fixture should insert");
}

fn steps_before_migration(migration_name: &str) -> u32 {
    let migrations = CurrentMigrator::migrations();
    let position = migrations
        .iter()
        .position(|migration| migration.name() == migration_name)
        .unwrap_or_else(|| panic!("{migration_name} migration should be registered"));
    u32::try_from(position).expect("migration step count should fit u32")
}

async fn sqlite_table_exists(db: &DatabaseConnection, table_name: &str) -> bool {
    db.query_all_raw(Statement::from_sql_and_values(
        DbBackend::Sqlite,
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name = ?",
        [table_name.into()],
    ))
    .await
    .expect("sqlite table lookup should load")
    .into_iter()
    .next()
    .is_some()
}

async fn sqlite_column_type_and_default(
    db: &DatabaseConnection,
    table_name: &str,
    column_name: &str,
) -> (String, Option<String>) {
    db.query_all_raw(Statement::from_string(
        DbBackend::Sqlite,
        format!("PRAGMA table_info('{table_name}')"),
    ))
    .await
    .expect("sqlite table column metadata should load")
    .into_iter()
    .find_map(|row| {
        let name = row
            .try_get_by_index::<String>(1)
            .expect("sqlite PRAGMA table_info row should include column name");
        (name == column_name).then(|| {
            (
                row.try_get_by_index::<String>(2)
                    .expect("sqlite PRAGMA table_info row should include column type"),
                row.try_get_by_index::<Option<String>>(4)
                    .expect("sqlite PRAGMA table_info row should include default value"),
            )
        })
    })
    .unwrap_or_else(|| panic!("{table_name}.{column_name} should exist"))
}

fn has_column(columns: &[String], expected: &str) -> bool {
    columns.iter().any(|column| column == expected)
}

/// #787: claimed generations retire from the `(hash, policy_id, backing)`
/// deduplication key. Existing claimed rows become `adoptable = NULL`, live
/// rows `TRUE`; afterwards a live generation may coexist with any number of
/// claimed ones, but two live generations still conflict. Rollback refuses
/// while a key holds more than one row.
/// Applies the schema before the dedup-key migration and seeds one policy; returns its id.
async fn retire_claimed_blobs_fixture(db: &DatabaseConnection) -> i64 {
    CurrentMigrator::up(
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

    CurrentMigrator::up(db, Some(1))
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

    CurrentMigrator::up(db, Some(1))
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
