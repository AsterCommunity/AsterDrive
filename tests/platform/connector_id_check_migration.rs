//! Upgrading refuses stored storage connector ids that are not reverse-DNS names (#815).
use crate::common;
use sea_orm::sea_query::{Alias, Expr, ExprTrait, Query};
use sea_orm::{ConnectOptions, ConnectionTrait, Database, DatabaseConnection};

const MIGRATION: &str = "m20261208_000007_check_storage_connector_ids";

/// Connects with the single-connection pool SQLite migrations require.
async fn connect(url: String) -> DatabaseConnection {
    let mut options = ConnectOptions::new(url);
    options.max_connections(1);
    Database::connect(options).await.unwrap()
}

/// Migrates a fresh database, then marks the connector id check pending again so the next run
/// re-checks the rows a test inserts (the check is the latest migration of the release line).
async fn migrate_with_check_pending(db: &DatabaseConnection) {
    aster_drive_migration::run(db).await.unwrap();
    db.execute(
        &Query::delete()
            .from_table(Alias::new("seaql_migrations"))
            .and_where(Expr::col(Alias::new("version")).eq(MIGRATION))
            .to_owned(),
    )
    .await
    .unwrap();
}

async fn insert_policy(db: &DatabaseConnection, id: i64, column_id: &str, envelope_id: &str) {
    let storage_config = format!(
        r#"{{"format_version":1,"connector":{{"format_version":1,"connector_id":"{envelope_id}","schema_version":1,"values":{{}}}},"behavior":{{"format_version":1,"schema_version":1,"values":{{}}}}}}"#
    );
    let now = chrono::DateTime::from_timestamp(1_800_000_000, 0).unwrap();
    db.execute(
        &Query::insert()
            .into_table(Alias::new("storage_policies"))
            .columns(
                [
                    "id",
                    "name",
                    "connector_id",
                    "storage_config",
                    "max_file_size",
                    "allowed_types",
                    "is_default",
                    "chunk_size",
                    "created_at",
                    "updated_at",
                ]
                .map(Alias::new),
            )
            .values_panic([
                id.into(),
                format!("policy {id}").into(),
                column_id.into(),
                storage_config.into(),
                0_i64.into(),
                "[]".into(),
                false.into(),
                0_i64.into(),
                now.into(),
                now.into(),
            ])
            .to_owned(),
    )
    .await
    .unwrap();
}

async fn assert_builtin_ids_pass(db: &DatabaseConnection) {
    migrate_with_check_pending(db).await;
    insert_policy(
        db,
        41,
        "asterdrive.storage.local",
        "asterdrive.storage.local",
    )
    .await;
    insert_policy(
        db,
        42,
        "com.example.archive_storage",
        "com.example.archive_storage",
    )
    .await;
    aster_drive_migration::run(db)
        .await
        .expect("valid connector ids must not block the upgrade");
    // A rerun finds nothing pending and changes nothing.
    aster_drive_migration::run(db)
        .await
        .expect("a rerun is a no-op");
}

async fn assert_malformed_ids_block(db: &DatabaseConnection) {
    migrate_with_check_pending(db).await;
    insert_policy(
        db,
        41,
        "asterdrive.storage.local",
        "asterdrive.storage.local",
    )
    .await;
    insert_policy(db, 51, "legacy-local", "legacy-local").await;
    insert_policy(db, 52, "asterdrive.storage.s3", "asterdrive.9storage.s3").await;

    let error = aster_drive_migration::run(db)
        .await
        .expect_err("malformed connector ids must block the upgrade");
    let message = error.operator_detail().to_string();
    assert!(
        message.contains("3 stored storage connector id(s)"),
        "{message}"
    );
    assert!(
        message.contains("storage policy #51 (storage_policies): 'legacy-local'"),
        "{message}"
    );
    assert!(
        message.contains("storage policy #52 (storage_policies): 'asterdrive.9storage.s3'"),
        "{message}"
    );
    assert!(!message.contains("#41"), "{message}");
    // The refused check stays pending: the next run checks again.
    assert!(aster_drive_migration::run(db).await.is_err());
}

#[tokio::test]
async fn connector_id_check_passes_valid_ids_sqlite() {
    assert_builtin_ids_pass(&connect("sqlite::memory:".to_string()).await).await;
}

#[tokio::test]
async fn connector_id_check_passes_valid_ids_postgres() {
    assert_builtin_ids_pass(&connect(common::postgres_empty_test_database_url().await).await).await;
}

#[tokio::test]
async fn connector_id_check_passes_valid_ids_mysql() {
    assert_builtin_ids_pass(&connect(common::mysql_empty_test_database_url().await).await).await;
}

#[tokio::test]
async fn connector_id_check_blocks_malformed_ids_sqlite() {
    assert_malformed_ids_block(&connect("sqlite::memory:".to_string()).await).await;
}

#[tokio::test]
async fn connector_id_check_blocks_malformed_ids_postgres() {
    assert_malformed_ids_block(&connect(common::postgres_empty_test_database_url().await).await)
        .await;
}

#[tokio::test]
async fn connector_id_check_blocks_malformed_ids_mysql() {
    assert_malformed_ids_block(&connect(common::mysql_empty_test_database_url().await).await).await;
}
