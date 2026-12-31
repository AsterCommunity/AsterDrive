//! Integration tests: legacy plaintext external-auth client secrets are sealed during migration.

use crate::common;
use aster_drive_migration::provider_secrets::{
    OpenClientSecretError, open_client_secret, seal_client_secret,
};
use aster_drive_migration::{
    CurrentMigrator, MigrationContext, Migrator, MigratorTrait, SchemaManager,
    database_migration_lock_options, forge_migrations, system_clock,
};
use aster_forge_crypto::MasterKey;
use aster_forge_db_migration::run_product_migrations;
use sea_orm::sea_query::{Alias, Table};
use sea_orm::{ConnectionTrait, Database, DatabaseConnection, DbBackend, Statement};

const MIGRATION: &str = "m20261231_000001_seal_external_auth_client_secrets";
const PROVIDERS: &str = "external_auth_providers";
const TEST_KEY: &str = "drive-provider-secret-migration-test-key";
const OTHER_KEY: &str = "drive-provider-secret-migration-other-key";

struct MigratorBeforeClientSecretSealing;

impl MigratorTrait for MigratorBeforeClientSecretSealing {
    fn migrations() -> Vec<Box<dyn aster_drive_migration::MigrationTrait>> {
        let mut migrations = CurrentMigrator::migrations();
        let position = migrations
            .iter()
            .position(|migration| migration.name() == MIGRATION)
            .expect("the client-secret sealing migration should be registered");
        migrations.truncate(position);
        migrations
    }
}

fn master_key(value: &str) -> MasterKey {
    MasterKey::new(value.to_owned()).expect("fixture master key should be valid")
}

fn migration_context() -> MigrationContext {
    MigrationContext::new(master_key(TEST_KEY), None, system_clock())
}

async fn pre_sealing_database(db: &DatabaseConnection) {
    run_product_migrations::<MigratorBeforeClientSecretSealing>(
        db,
        forge_migrations(),
        &database_migration_lock_options(),
        system_clock(),
    )
    .await
    .expect("schema before the client-secret sealing migration should apply");
}

async fn insert_legacy_provider(
    db: &DatabaseConnection,
    id: i64,
    key: &str,
    client_secret: Option<&str>,
) {
    let backend = db.get_database_backend();
    let quoted_key = if backend == DbBackend::MySql {
        "`key`"
    } else {
        "key"
    };
    let p = |index: usize| placeholder(backend, index);
    let sql = format!(
        "INSERT INTO {PROVIDERS} (id, {quoted_key}, display_name, provider_kind, protocol, \
         options, client_id, client_secret, scopes, enabled, auto_provision_enabled, \
         created_at, updated_at) \
         VALUES ({}, {}, {}, 'oidc', 'oidc', '{{}}', 'client', {}, 'openid', TRUE, FALSE, \
         '2026-12-31 00:00:00', '2026-12-31 00:00:00')",
        p(1),
        p(2),
        p(3),
        p(4)
    );
    db.execute_raw(Statement::from_sql_and_values(
        backend,
        sql,
        vec![
            id.into(),
            key.into(),
            format!("{key} provider").into(),
            client_secret.into(),
        ],
    ))
    .await
    .expect("legacy provider row should insert");
}

fn placeholder(backend: DbBackend, index: usize) -> String {
    match backend {
        DbBackend::Postgres => format!("${index}"),
        DbBackend::Sqlite | DbBackend::MySql | _ => "?".to_owned(),
    }
}

async fn row_sealed(db: &DatabaseConnection, id: i64) -> Option<String> {
    let backend = db.get_database_backend();
    db.query_one_raw(Statement::from_sql_and_values(
        backend,
        format!(
            "SELECT sealed_client_secret FROM {PROVIDERS} WHERE id = {}",
            placeholder(backend, 1)
        ),
        vec![id.into()],
    ))
    .await
    .expect("sealed column should query")
    .expect("provider row should exist")
    .try_get_by_index::<Option<String>>(0)
    .expect("sealed column should decode")
}

async fn row_plaintext(db: &DatabaseConnection, id: i64) -> Option<String> {
    let backend = db.get_database_backend();
    db.query_one_raw(Statement::from_sql_and_values(
        backend,
        format!(
            "SELECT client_secret FROM {PROVIDERS} WHERE id = {}",
            placeholder(backend, 1)
        ),
        vec![id.into()],
    ))
    .await
    .expect("plaintext column should query")
    .expect("provider row should exist")
    .try_get_by_index::<Option<String>>(0)
    .expect("plaintext column should decode")
}

async fn assert_sealed_migration(db: &DatabaseConnection) {
    pre_sealing_database(db).await;
    let manager = SchemaManager::new(db);
    assert!(
        manager
            .has_column(PROVIDERS, "client_secret")
            .await
            .unwrap(),
        "the plaintext column starts in place"
    );
    insert_legacy_provider(db, 1, "with-secret", Some("legacy-plain-secret")).await;
    insert_legacy_provider(db, 2, "empty-secret", Some("")).await;
    insert_legacy_provider(db, 3, "no-secret", None).await;

    Migrator::run(db, migration_context())
        .await
        .expect("the sealing migration should apply");
    assert!(
        !manager
            .has_column(PROVIDERS, "client_secret")
            .await
            .unwrap(),
        "the plaintext column should be dropped"
    );
    assert!(
        manager
            .has_column(PROVIDERS, "sealed_client_secret")
            .await
            .unwrap(),
        "the sealed column should exist"
    );
    let envelope = row_sealed(db, 1).await.expect("secret should be sealed");
    assert_ne!(envelope, "legacy-plain-secret");
    assert!(!envelope.contains("legacy-plain-secret"));
    assert_eq!(
        open_client_secret(&master_key(TEST_KEY), 1, &envelope).expect("envelope should open"),
        "legacy-plain-secret"
    );
    assert!(matches!(
        open_client_secret(&master_key(OTHER_KEY), 1, &envelope),
        Err(OpenClientSecretError::WrongMasterKey { provider_id: 1 })
    ));
    assert!(matches!(
        open_client_secret(&master_key(TEST_KEY), 2, &envelope),
        Err(OpenClientSecretError::WrongMasterKey { provider_id: 2 })
    ));
    assert_eq!(row_sealed(db, 2).await, None, "empty secret stays unset");
    assert_eq!(row_sealed(db, 3).await, None, "missing secret stays unset");

    // Re-running is a no-op and keeps the envelope byte-identical.
    Migrator::run(db, migration_context())
        .await
        .expect("a repeated migration run should be a no-op");
    assert_eq!(row_sealed(db, 1).await.as_deref(), Some(envelope.as_str()));
}

/// Without a master key the migration refuses before dropping plaintext, and the next run with
/// the key continues and seals it.
async fn assert_missing_key_refuses_and_retries(db: &DatabaseConnection) {
    pre_sealing_database(db).await;
    insert_legacy_provider(db, 1, "needs-key", Some("plaintext-until-key")).await;

    let error = Migrator::run(db, MigrationContext::without_master_key(system_clock()))
        .await
        .expect_err("a plaintext secret needs the master key");
    let detail = error.operator_detail().to_string();
    assert!(detail.contains("auth.mfa_secret_key"), "{detail}");
    assert!(
        !detail.contains("plaintext-until-key"),
        "the error must never echo the secret: {detail}"
    );
    let manager = SchemaManager::new(db);
    assert!(
        manager
            .has_column(PROVIDERS, "client_secret")
            .await
            .unwrap(),
        "the plaintext column stays until the secret is sealed"
    );
    assert_eq!(
        row_plaintext(db, 1).await.as_deref(),
        Some("plaintext-until-key")
    );

    Migrator::run(db, migration_context())
        .await
        .expect("a retry with the configured key should seal the secret");
    let envelope = row_sealed(db, 1).await.expect("secret should be sealed");
    assert_eq!(
        open_client_secret(&master_key(TEST_KEY), 1, &envelope).unwrap(),
        "plaintext-until-key"
    );
    assert!(
        !manager
            .has_column(PROVIDERS, "client_secret")
            .await
            .unwrap(),
        "the plaintext column is dropped after sealing"
    );
}

/// A crash between statements can leave the sealed column in place with some rows already sealed;
/// the next run seals only the remaining plaintext rows and keeps earlier envelopes.
async fn assert_partial_sealed_state_continues(db: &DatabaseConnection) {
    pre_sealing_database(db).await;
    insert_legacy_provider(db, 1, "already-sealed", Some("first-secret")).await;
    insert_legacy_provider(db, 2, "still-plaintext", Some("second-secret")).await;

    let manager = SchemaManager::new(db);
    manager
        .alter_table(
            Table::alter()
                .table(Alias::new(PROVIDERS))
                .add_column(
                    aster_forge_db_migration::ddl::large_text(
                        db.get_database_backend(),
                        Alias::new("sealed_client_secret"),
                    )
                    .null()
                    .to_owned(),
                )
                .to_owned(),
        )
        .await
        .expect("partial schema should add the sealed column");
    let first_envelope = seal_client_secret(&master_key(TEST_KEY), 1, "first-secret")
        .expect("partial envelope should seal");
    let backend = db.get_database_backend();
    db.execute_raw(Statement::from_sql_and_values(
        backend,
        format!(
            "UPDATE {PROVIDERS} SET sealed_client_secret = {} WHERE id = 1",
            placeholder(backend, 1)
        ),
        vec![first_envelope.clone().into()],
    ))
    .await
    .expect("partial sealed row should write");

    Migrator::run(db, migration_context())
        .await
        .expect("the migration should continue from the partial state");
    assert_eq!(
        row_sealed(db, 1).await.as_deref(),
        Some(first_envelope.as_str()),
        "an already sealed row is not sealed again"
    );
    let second = row_sealed(db, 2).await.expect("second secret should seal");
    assert_eq!(
        open_client_secret(&master_key(TEST_KEY), 2, &second).unwrap(),
        "second-secret"
    );
    assert!(
        !manager
            .has_column(PROVIDERS, "client_secret")
            .await
            .unwrap(),
        "the plaintext column is dropped after every row is sealed"
    );
}

/// The migration is irreversible: `down` refuses instead of restoring plaintext.
#[expect(
    clippy::disallowed_methods,
    reason = "test: the migration's down path is deliberately exercised to prove it refuses"
)]
async fn assert_down_refuses(db: &DatabaseConnection) {
    pre_sealing_database(db).await;
    Migrator::run(db, migration_context())
        .await
        .expect("the sealing migration should apply");
    let error = CurrentMigrator::down(db, Some(1))
        .await
        .expect_err("the sealing migration cannot roll back");
    assert!(error.to_string().contains("irreversible"), "{error}");
}

async fn fresh_sqlite() -> DatabaseConnection {
    Database::connect("sqlite::memory:").await.unwrap()
}

async fn fresh_postgres() -> DatabaseConnection {
    Database::connect(common::postgres_empty_test_database_url().await)
        .await
        .unwrap()
}

async fn fresh_mysql() -> DatabaseConnection {
    Database::connect(common::mysql_empty_test_database_url().await)
        .await
        .unwrap()
}

#[tokio::test]
async fn legacy_provider_secrets_are_sealed_sqlite() {
    assert_sealed_migration(&fresh_sqlite().await).await;
}

#[tokio::test]
async fn legacy_provider_secrets_are_sealed_postgres() {
    assert_sealed_migration(&fresh_postgres().await).await;
}

#[tokio::test]
async fn legacy_provider_secrets_are_sealed_mysql() {
    assert_sealed_migration(&fresh_mysql().await).await;
}

#[tokio::test]
async fn missing_master_key_refuses_and_retries_sqlite() {
    assert_missing_key_refuses_and_retries(&fresh_sqlite().await).await;
}

#[tokio::test]
async fn missing_master_key_refuses_and_retries_postgres() {
    assert_missing_key_refuses_and_retries(&fresh_postgres().await).await;
}

#[tokio::test]
async fn missing_master_key_refuses_and_retries_mysql() {
    assert_missing_key_refuses_and_retries(&fresh_mysql().await).await;
}

#[tokio::test]
async fn partial_sealed_state_continues_sqlite() {
    assert_partial_sealed_state_continues(&fresh_sqlite().await).await;
}

#[tokio::test]
async fn partial_sealed_state_continues_postgres() {
    assert_partial_sealed_state_continues(&fresh_postgres().await).await;
}

#[tokio::test]
async fn partial_sealed_state_continues_mysql() {
    assert_partial_sealed_state_continues(&fresh_mysql().await).await;
}

#[tokio::test]
async fn sealing_migration_is_irreversible_sqlite() {
    assert_down_refuses(&fresh_sqlite().await).await;
}

#[tokio::test]
async fn sealing_migration_is_irreversible_postgres() {
    assert_down_refuses(&fresh_postgres().await).await;
}

#[tokio::test]
async fn sealing_migration_is_irreversible_mysql() {
    assert_down_refuses(&fresh_mysql().await).await;
}
