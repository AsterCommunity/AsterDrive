//! Credential reload publication: a failed read publishes nothing, and one
//! credential that cannot be decoded does not block the others.

use super::*;
use crate::storage::connectors::qiniu::QiniuConnector;
use crate::storage::connectors::test_support;
use aster_drive_storage::ConnectorId;
use sea_orm::{ActiveModelTrait, ConnectionTrait, DatabaseConnection};

const MASTER_KEY: &str = "credential-reload-test-master-key";

fn config() -> Config {
    let mut config = Config::default();
    config.auth.storage_credential_secret_key = MASTER_KEY.into();
    config
}

async fn migrated_database() -> DatabaseConnection {
    let db = sea_orm::Database::connect("sqlite::memory:").await.unwrap();
    test_support::migrate_current_storage_test_schema(&db).await;
    db
}

async fn insert_qiniu_policy(db: &DatabaseConnection, name: &str) -> storage_policy::Model {
    let mut policy = test_support::policy(
        QiniuConnector::ID,
        2,
        serde_json::json!({
            "bucket": "archive",
            "base_path": "tenant",
            "download_origin": "https://origin.example.test",
            "download_delivery": "origin",
            "provider_resumable_upload_strategy": "server_relay",
            "object_storage_download_strategy": "presigned",
        }),
        Default::default(),
    );
    policy.name = name.to_string();
    test_support::insertable_policy(policy)
        .insert(db)
        .await
        .unwrap()
}

async fn persist_credential(db: &DatabaseConnection, encryption_key: &str, policy_id: i64) {
    crate::storage::connectors::persist_connector_credential_payload(
        db,
        encryption_key,
        policy_id,
        &ConnectorId::declared(QiniuConnector::ID),
        1,
        &serde_json::json!({"qiniu_access_key": "AK", "qiniu_secret_key": "SK"}),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn a_failed_policy_read_keeps_the_published_credentials_and_drivers() {
    let db = migrated_database().await;
    let config = config();
    let policy = insert_qiniu_policy(&db, "reload kept").await;
    persist_credential(&db, MASTER_KEY, policy.id).await;
    let persistence = test_support::credential_persistence(&db).await;
    let registry = DriverRegistry::noop(crate::storage::test_clock()).unwrap();
    registry
        .reload_storage_policy_credentials(&persistence, &config)
        .await
        .unwrap();
    assert!(registry.get_runtime_credential(policy.id).is_some());
    let driver = registry
        .get_driver(&policy)
        .expect("the loaded credential should build the driver");
    let generation = registry.credential_generation.load(Ordering::Acquire);

    // Only the policy read fails: the credential table stays readable.
    db.execute_unprepared("ALTER TABLE storage_policies RENAME TO storage_policies_unavailable")
        .await
        .unwrap();
    assert_eq!(
        crate::db::repository::storage_policy_connector_credential_repo::find_all(&db)
            .await
            .unwrap()
            .len(),
        1
    );

    registry
        .reload_storage_policy_credentials(&persistence, &config)
        .await
        .expect_err("a failed policy read must fail the reload");

    assert_eq!(
        registry.credential_generation.load(Ordering::Acquire),
        generation,
        "a failed reload must not publish a new generation"
    );
    assert!(
        registry.get_runtime_credential(policy.id).is_some(),
        "a failed reload must keep serving the previous credential"
    );
    let cached = registry
        .get_cached_driver(&policy)
        .expect("a failed reload must keep the cached driver");
    assert!(Arc::ptr_eq(&driver, &cached));
}

#[tokio::test]
async fn an_undecodable_credential_is_skipped_and_the_others_load() {
    let db = migrated_database().await;
    let config = config();
    // The bad row comes first, so the reload has to continue past it.
    let undecodable = insert_qiniu_policy(&db, "reload undecodable").await;
    persist_credential(&db, "a-different-master-key-for-this-row", undecodable.id).await;
    let loads = insert_qiniu_policy(&db, "reload loads").await;
    persist_credential(&db, MASTER_KEY, loads.id).await;
    let registry = DriverRegistry::noop(crate::storage::test_clock()).unwrap();

    registry
        .reload_storage_policy_credentials(
            &test_support::credential_persistence(&db).await,
            &config,
        )
        .await
        .expect("one undecodable credential must not fail the reload");

    assert!(registry.get_runtime_credential(undecodable.id).is_none());
    assert!(registry.get_runtime_credential(loads.id).is_some());
    assert!(registry.get_driver(&loads).is_ok());
    assert!(
        registry.get_driver(&undecodable).is_err(),
        "a policy whose credential was skipped has no runtime credential to build with"
    );
}
