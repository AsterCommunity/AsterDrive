//! Integration tests: the legacy `mfa_factors` import into Forge's TOTP factor table.

use std::sync::Arc;

use aster_drive_migration::{CurrentMigrator, MigrationContext, Migrator, MigratorTrait};
use aster_forge_auth::AccountId;
use aster_forge_auth::mfa::{ImportedTotp, MfaSecretKeys, MfaStore, TotpImport, TotpImportSecret};
use aster_forge_crypto::{MasterKey, encrypt_secret};
use aster_forge_db::clock::{Clock, WaitBound};
use aster_forge_db::schema::ForgeStore as _;
use aster_forge_db_migration::{ForgeMigrationsErrorKind, run_product_migrations};
use aster_forge_utils::time::ManualClock;
use chrono::{DateTime, Utc};
use sea_orm::{ConnectionTrait, Database, DatabaseConnection, DbBackend, Statement};

const IMPORT_ACCOUNTS_MIGRATION: &str = "m20261227_000001_import_accounts";
const IMPORT_TOTP_MIGRATION: &str = "m20261227_000006_import_totp_factors";
const MFA_SECRET_CONTEXT: &[u8] = b"asterdrive:mfa-secret:v1";
const CURRENT_KEY: &str = "current-mfa-master-key-0123456789abcdef012345";
const LEGACY_KEY: &str = " padded-legacy-mfa-master-key-0123456789abcdef ";
const WRONG_KEY: &str = "wrong-master-key-9876543210fedcba9876543210fedcba";
/// 2027-01-15T08:00:00Z, the start of a TOTP step.
const T0: i64 = 1_800_000_000;
const STEP: i64 = 30;

struct PreAccountAdoptionMigrator;

impl MigratorTrait for PreAccountAdoptionMigrator {
    fn migrations() -> Vec<Box<dyn aster_drive_migration::MigrationTrait>> {
        let migrations = CurrentMigrator::migrations();
        let position = migrations
            .iter()
            .position(|migration| migration.name() == IMPORT_ACCOUNTS_MIGRATION)
            .expect("account import migration should be registered");
        let mut prefix = migrations;
        prefix.truncate(position);
        prefix
    }
}

struct MigratorBeforeTotpImport;

impl MigratorTrait for MigratorBeforeTotpImport {
    fn migrations() -> Vec<Box<dyn aster_drive_migration::MigrationTrait>> {
        let mut migrations = CurrentMigrator::migrations();
        let position = migrations
            .iter()
            .position(|migration| migration.name() == IMPORT_TOTP_MIGRATION)
            .expect("TOTP import migration should be registered");
        migrations.truncate(position);
        migrations
    }
}

fn test_clock() -> (Clock, ManualClock) {
    let manual =
        ManualClock::new(DateTime::from_timestamp(T0, 0).expect("test timestamp should be valid"));
    (Clock::new(Arc::new(manual.clone())), manual)
}

fn master_key(key: &str) -> MasterKey {
    MasterKey::new(key).expect("test master key should be valid")
}

fn migration_context(clock: Clock, legacy_key: Option<&str>) -> MigrationContext {
    MigrationContext::new(
        master_key(CURRENT_KEY),
        legacy_key.map(str::to_owned),
        clock,
    )
}

async fn pre_adoption_database(clock: Clock) -> DatabaseConnection {
    let db = Database::connect("sqlite::memory:")
        .await
        .expect("SQLite test database should connect");
    run_product_migrations::<PreAccountAdoptionMigrator>(
        &db,
        aster_drive_migration::forge_migrations(),
        &aster_drive_migration::database_migration_lock_options(),
        clock,
    )
    .await
    .expect("pre-adoption Drive schema should apply");
    db
}

async fn exec(db: &DatabaseConnection, sql: &str, values: Vec<sea_orm::Value>) {
    db.execute_raw(Statement::from_sql_and_values(
        DbBackend::Sqlite,
        sql,
        values,
    ))
    .await
    .expect("test fixture statement should run");
}

async fn count_rows(db: &DatabaseConnection, table: &str) -> i64 {
    db.query_one_raw(Statement::from_string(
        DbBackend::Sqlite,
        format!("SELECT COUNT(*) FROM {table}"),
    ))
    .await
    .expect("count query should run")
    .expect("count query should return a row")
    .try_get_by_index::<i64>(0)
    .expect("count should decode")
}

async fn migration_is_applied(db: &DatabaseConnection, migration: &str) -> bool {
    db.query_one_raw(Statement::from_sql_and_values(
        DbBackend::Sqlite,
        "SELECT COUNT(*) FROM seaql_migrations WHERE version = ?",
        [migration.into()],
    ))
    .await
    .expect("migration history query should run")
    .expect("migration history query should return a row")
    .try_get_by_index::<i64>(0)
    .expect("migration count should decode")
        > 0
}

async fn seed_user(
    db: &DatabaseConnection,
    id: i64,
    username: &str,
    email: &str,
    now: DateTime<Utc>,
) {
    exec(
        db,
        "INSERT INTO users (id, username, email, password_hash, role, status, session_version, \
         email_verified_at, pending_email, storage_used, storage_quota, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        vec![
            id.into(),
            username.into(),
            email.into(),
            format!("hash-{id}").into(),
            "user".into(),
            "active".into(),
            3_i64.into(),
            Some(now).into(),
            Option::<String>::None.into(),
            0_i64.into(),
            0_i64.into(),
            now.into(),
            now.into(),
        ],
    )
    .await;
}

fn factor_aad(user_id: i64) -> String {
    format!("mfa_factor:{user_id}:totp")
}

fn seal_with(key: &str, user_id: i64, secret: &[u8]) -> String {
    encrypt_secret(
        key.as_bytes(),
        MFA_SECRET_CONTEXT,
        factor_aad(user_id).as_bytes(),
        secret,
    )
    .expect("legacy factor should seal")
}

async fn seed_factor(
    db: &DatabaseConnection,
    id: i64,
    user_id: i64,
    ciphertext: &str,
    enabled_at: DateTime<Utc>,
) {
    exec(
        db,
        "INSERT INTO mfa_factors (id, user_id, method, name, secret_ciphertext, secret_version, \
         enabled_at, last_used_at, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        vec![
            id.into(),
            user_id.into(),
            "totp".into(),
            "Authenticator app".into(),
            ciphertext.into(),
            1_i32.into(),
            enabled_at.into(),
            Option::<DateTime<Utc>>::None.into(),
            enabled_at.into(),
            enabled_at.into(),
        ],
    )
    .await;
}

async fn seed_used_step(
    db: &DatabaseConnection,
    factor_id: i64,
    step: i64,
    used_at: DateTime<Utc>,
) {
    exec(
        db,
        "INSERT INTO mfa_totp_used_steps (factor_id, time_step, used_at) VALUES (?, ?, ?)",
        vec![factor_id.into(), step.into(), used_at.into()],
    )
    .await;
}

async fn scalar_i64(db: &DatabaseConnection, sql: &str, values: Vec<sea_orm::Value>) -> i64 {
    db.query_one_raw(Statement::from_sql_and_values(
        DbBackend::Sqlite,
        sql,
        values,
    ))
    .await
    .expect("scalar query should run")
    .expect("scalar query should return a row")
    .try_get_by_index::<i64>(0)
    .expect("scalar column should decode")
}

#[tokio::test]
async fn legacy_totp_factors_import_with_replay_mark_and_keep_legacy_tables() {
    let (clock, _manual) = test_clock();
    let db = pre_adoption_database(clock.clone()).await;
    let enabled_at =
        DateTime::from_timestamp(T0 - 86_400, 0).expect("enabled timestamp should be valid");
    let now = DateTime::from_timestamp(T0, 0).expect("fixture timestamp should be valid");
    seed_user(&db, 101, "alice", "alice@legacy.example", now).await;
    seed_user(&db, 102, "bobby", "bob@legacy.example", now).await;

    let alice_secret = b"0123456789abcdef";
    let bob_secret = b"12345678901234567890";
    // Alice's envelope is sealed with the current key (as newer Drive releases did).
    let alice_ciphertext = seal_with(CURRENT_KEY, 101, alice_secret);
    // Bob's envelope is sealed with a padded legacy raw key outside Forge's master-key rule.
    let bob_ciphertext = seal_with(LEGACY_KEY, 102, bob_secret);
    seed_factor(&db, 1, 101, &alice_ciphertext, enabled_at).await;
    seed_factor(&db, 2, 102, &bob_ciphertext, enabled_at).await;

    let current_step = clock
        .now_unlocked(WaitBound::NoLock)
        .expect("fixture clock should read")
        .timestamp()
        / STEP;
    seed_used_step(&db, 1, current_step - 5, now).await;
    seed_used_step(&db, 1, current_step, now).await;

    let ready = Migrator::run(&db, migration_context(clock.clone(), Some(LEGACY_KEY)))
        .await
        .expect("valid legacy TOTP factors should import");
    assert!(migration_is_applied(&db, IMPORT_TOTP_MIGRATION).await);

    assert_eq!(count_rows(&db, "mfa_factors").await, 2);
    assert_eq!(count_rows(&db, "mfa_totp_used_steps").await, 2);
    assert_eq!(count_rows(&db, "aster_forge_auth_totp_factors").await, 2);

    let alice_step = scalar_i64(
        &db,
        "SELECT last_used_step FROM aster_forge_auth_totp_factors WHERE account_id = ?",
        vec![101_i64.into()],
    )
    .await;
    assert_eq!(
        alice_step, current_step,
        "the latest legacy used step is the replay mark"
    );
    assert_eq!(
        scalar_i64(
            &db,
            "SELECT COUNT(*) FROM aster_forge_auth_totp_factors \
             WHERE account_id = ? AND last_used_step IS NULL",
            vec![102_i64.into()],
        )
        .await,
        1,
        "a factor without used steps starts with an empty replay mark"
    );
    let sealed_unchanged = count_rows(&db, "mfa_factors").await;
    assert_eq!(sealed_unchanged, 2, "legacy rows remain for audit/history");

    let store = MfaStore::connect(&ready, MfaSecretKeys::new(master_key(CURRENT_KEY)))
        .expect("Forge MFA store should connect over the migrated schema");
    for account in [101, 102] {
        let status = store
            .status(AccountId::new(account))
            .await
            .expect("MFA status should load");
        assert_eq!(
            status.totp_enabled_at,
            Some(enabled_at),
            "account {account} should have an active TOTP factor"
        );
        assert_eq!(status.recovery_codes_remaining, 0);
    }
}

#[tokio::test]
async fn unreadable_legacy_factor_refuses_and_leaves_the_database_unchanged() {
    let (clock, _manual) = test_clock();
    let db = pre_adoption_database(clock.clone()).await;
    let now = DateTime::from_timestamp(T0, 0).expect("fixture timestamp should be valid");
    seed_user(&db, 101, "alice", "alice@legacy.example", now).await;
    seed_user(&db, 102, "bobby", "bob@legacy.example", now).await;

    let damaged_ciphertext = seal_with(WRONG_KEY, 101, b"0123456789abcdef");
    seed_factor(&db, 1, 101, &damaged_ciphertext, now).await;
    let valid_ciphertext = seal_with(CURRENT_KEY, 102, b"12345678901234567890");
    seed_factor(&db, 2, 102, &valid_ciphertext, now).await;

    let migrations_before = count_rows(&db, "seaql_migrations").await;
    let legacy_before = count_rows(&db, "mfa_factors").await;
    let forge_factors_before = count_rows(&db, "aster_forge_auth_totp_factors").await;

    let error = Migrator::run(&db, migration_context(clock, None))
        .await
        .expect_err("an unreadable legacy factor must refuse the upgrade");
    assert_eq!(error.kind(), ForgeMigrationsErrorKind::RefusedData);
    let detail = error.operator_detail().to_string();
    assert!(detail.contains("account 101"), "{detail}");
    assert!(detail.contains("mfa_factors row 1"), "{detail}");
    assert!(detail.contains("cannot be decrypted"), "{detail}");
    assert!(
        !detail.contains(&damaged_ciphertext),
        "no ciphertext in the report"
    );
    assert!(!error.to_string().contains(&damaged_ciphertext));

    assert!(
        !migration_is_applied(&db, IMPORT_TOTP_MIGRATION).await,
        "the import migration must not be recorded on refusal"
    );
    assert_eq!(count_rows(&db, "seaql_migrations").await, migrations_before);
    assert_eq!(count_rows(&db, "mfa_factors").await, legacy_before);
    assert_eq!(
        count_rows(&db, "aster_forge_auth_totp_factors").await,
        forge_factors_before,
        "no factor, including the valid one, is written when any factor is refused"
    );
}

#[tokio::test]
async fn an_already_imported_forge_factor_makes_the_migration_a_no_op() {
    let (clock, _manual) = test_clock();
    let db = pre_adoption_database(clock.clone()).await;
    let enabled_at =
        DateTime::from_timestamp(T0 - 86_400, 0).expect("enabled timestamp should be valid");
    let now = DateTime::from_timestamp(T0, 0).expect("fixture timestamp should be valid");
    seed_user(&db, 101, "alice", "alice@legacy.example", now).await;
    let secret = b"0123456789abcdef";
    seed_factor(
        &db,
        1,
        101,
        &seal_with(CURRENT_KEY, 101, secret),
        enabled_at,
    )
    .await;

    // Apply the migrations before the TOTP import, leaving it pending.
    run_product_migrations::<MigratorBeforeTotpImport>(
        &db,
        aster_drive_migration::forge_migrations(),
        &aster_drive_migration::database_migration_lock_options(),
        clock.clone(),
    )
    .await
    .expect("product migrations before the TOTP import should apply");
    assert!(!migration_is_applied(&db, IMPORT_TOTP_MIGRATION).await);

    let keys = MfaSecretKeys::new(master_key(CURRENT_KEY));
    let import = TotpImport::new(
        keys.clone(),
        Clock::new(Arc::new(ManualClock::new(
            DateTime::from_timestamp(T0, 0).expect("test timestamp should be valid"),
        ))),
    );
    let outcome = import
        .run(
            &aster_drive_migration::SchemaManager::new(&db),
            vec![ImportedTotp::new(
                AccountId::new(101),
                TotpImportSecret::new(secret.to_vec()),
                enabled_at,
                None,
            )],
        )
        .await
        .expect("the pre-existing Forge factor should import");
    assert_eq!(
        outcome,
        aster_forge_auth::mfa::TotpImportOutcome::Imported { factors: 1 }
    );
    let enrolled_step = scalar_i64(
        &db,
        "SELECT COUNT(*) FROM aster_forge_auth_totp_factors WHERE account_id = ?",
        vec![101_i64.into()],
    )
    .await;
    assert_eq!(enrolled_step, 1);

    Migrator::run(&db, migration_context(clock, None))
        .await
        .expect("the import is idempotent when Forge already has the factor");
    assert!(migration_is_applied(&db, IMPORT_TOTP_MIGRATION).await);
    assert_eq!(
        count_rows(&db, "aster_forge_auth_totp_factors").await,
        1,
        "the existing Forge factor is kept and not duplicated"
    );
    assert_eq!(count_rows(&db, "mfa_factors").await, 1);
}
