use aster_drive_model::entities::{
    background_task, remote_storage_target_credential, storage_policy_connector_credential,
};
use aster_drive_model::types::{
    BackgroundTaskKind, BackgroundTaskStatus, ObjectStorageDownloadStrategy,
    ObjectStorageUploadStrategy, StoredTaskPayload,
};
use sea_orm::{ActiveModelTrait, DatabaseConnection, EntityTrait, Set};
use serde_json::{Value, json};

use super::{CURRENT_KEY, LEGACY_KEY, auth, database, legacy_seal, now};
use crate::config::auth_secrets::MasterKeySetting;
use crate::services::legacy_envelopes::storage::{
    CleanupTasks, ConnectorCredentials, RemoteTargetCredentials,
};
use crate::services::legacy_envelopes::{
    EnvelopeKeys, EnvelopeSource, RowReseal, SourceReport, finish, reseal_source,
};
use crate::services::storage_policy::credential::crypto::{
    self, ConnectorCredentialCiphertextEnvelope, STORAGE_CREDENTIAL_CONTEXT,
};
use crate::storage::connectors::test_support;

pub(super) const S3: &str = "asterdrive.storage.s3";
pub(super) const ONEDRIVE: &str = "asterdrive.storage.onedrive";
pub(super) const REMOTE: &str = "asterdrive.storage.remote";
pub(super) const CREDENTIAL: &str = r#"{"s3_access_key_id":"ak","s3_secret_access_key":"sk"}"#;

pub(super) fn storage_keys(legacy: Option<&str>) -> EnvelopeKeys {
    EnvelopeKeys::new(
        &auth(legacy),
        MasterKeySetting::StorageCredential,
        STORAGE_CREDENTIAL_CONTEXT,
    )
    .expect("test keys are valid")
}

/// A connector credential envelope as the wrapper before the adoption sealed it: with the
/// trimmed key.
pub(super) fn legacy_connector_envelope(key: &str, owner_id: i64, connector_id: &str) -> String {
    let aad = crypto::connector_credential_aad(owner_id, connector_id, 1);
    serde_json::to_string(&ConnectorCredentialCiphertextEnvelope {
        format_version: 1,
        connector_id: connector_id.to_owned(),
        schema_version: 1,
        ciphertext: legacy_seal(
            key.trim(),
            STORAGE_CREDENTIAL_CONTEXT,
            &aad,
            CREDENTIAL.as_bytes(),
        ),
    })
    .unwrap()
}

/// A token envelope as the wrapper before the adoption sealed it: with the trimmed key.
pub(super) fn legacy_token(key: &str, aad: &str, token: &str) -> String {
    legacy_seal(
        key.trim(),
        STORAGE_CREDENTIAL_CONTEXT,
        aad,
        token.as_bytes(),
    )
}

pub(super) async fn insert_policy(db: &DatabaseConnection) -> i64 {
    test_support::insertable_policy(test_support::s3_policy(
        "https://s3.example.test",
        "archive",
        "reseal",
        ObjectStorageUploadStrategy::RelayStream,
        ObjectStorageDownloadStrategy::RelayStream,
    ))
    .insert(db)
    .await
    .expect("policy should insert")
    .id
}

pub(super) async fn insert_connector_credential(
    db: &DatabaseConnection,
    policy_id: i64,
    ciphertext: String,
) -> i64 {
    storage_policy_connector_credential::ActiveModel {
        policy_id: Set(policy_id),
        connector_id: Set(S3.to_owned()),
        schema_version: Set(1),
        revision: Set(1),
        ciphertext: Set(ciphertext),
        created_at: Set(now()),
        updated_at: Set(now()),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("connector credential should insert")
    .id
}

pub(super) async fn insert_cleanup_task(db: &DatabaseConnection, payload: &Value) -> i64 {
    background_task::ActiveModel {
        kind: Set(BackgroundTaskKind::StoragePolicyTempCleanup),
        status: Set(BackgroundTaskStatus::Pending),
        display_name: Set("cleanup".to_owned()),
        payload_json: Set(StoredTaskPayload(payload.to_string())),
        progress_current: Set(0),
        progress_total: Set(0),
        attempt_count: Set(0),
        max_attempts: Set(3),
        next_run_at: Set(now()),
        processing_token: Set(0),
        expires_at: Set(now()),
        created_at: Set(now()),
        updated_at: Set(now()),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("cleanup task should insert")
    .id
}

pub(super) fn cleanup_payload(policy_id: i64, connector_id: &str, snapshot: Value) -> Value {
    json!({
        "policy": {
            "id": policy_id,
            "name": "deleted",
            "connector_id": connector_id,
            "storage_config": "{}",
            "max_file_size": 0,
            "allowed_types": "[]",
            "is_default": false,
            "chunk_size": 0
        },
        "driver_snapshot": {
            "connector_id": connector_id,
            "schema_version": 1,
            "payload": snapshot
        },
        "temp_keys": [],
        "multipart_uploads": []
    })
}

pub(super) async fn task_payload(db: &DatabaseConnection, id: i64) -> Value {
    let task = background_task::Entity::find_by_id(id)
        .one(db)
        .await
        .unwrap()
        .expect("task exists");
    serde_json::from_str(task.payload_json.as_ref()).unwrap()
}

async fn reseal_storage(db: &DatabaseConnection, legacy: Option<&str>) -> [SourceReport; 2] {
    let keys = storage_keys(legacy);
    [
        reseal_source(db, &keys, &ConnectorCredentials)
            .await
            .unwrap(),
        reseal_source(db, &keys, &CleanupTasks).await.unwrap(),
    ]
}

#[tokio::test]
async fn legacy_connector_credentials_are_resealed_and_open_through_the_storage_wrapper() {
    let db = database().await;
    let policy_id = insert_policy(&db).await;
    let id = insert_connector_credential(
        &db,
        policy_id,
        legacy_connector_envelope(LEGACY_KEY, policy_id, S3),
    )
    .await;

    let [credentials, _] = reseal_storage(&db, Some(LEGACY_KEY)).await;
    assert_eq!(credentials.resealed, 1);
    assert!(credentials.unreadable.is_empty());

    let row = storage_policy_connector_credential::Entity::find_by_id(id)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        crypto::decrypt_connector_credential(CURRENT_KEY, policy_id, S3, 1, &row.ciphertext)
            .unwrap(),
        CREDENTIAL
    );

    // A rerun, with or without the legacy key, changes nothing.
    for legacy in [Some(LEGACY_KEY), None] {
        let reports = reseal_storage(&db, legacy).await;
        assert!(
            reports
                .iter()
                .all(|report| report.resealed == 0 && report.unreadable.is_empty())
        );
        finish(&storage_keys(legacy), &reports, &[]).expect("a migrated deployment starts");
    }
}

#[tokio::test]
async fn legacy_cleanup_snapshots_are_resealed_field_by_field() {
    let db = database().await;
    let policy_id = insert_policy(&db).await;
    let static_task = insert_cleanup_task(
        &db,
        &cleanup_payload(
            policy_id,
            S3,
            json!({ "ciphertext": legacy_connector_envelope(LEGACY_KEY, policy_id, S3) }),
        ),
    )
    .await;
    let graph = "microsoft_graph";
    let access_aad = crypto::token_aad(policy_id, graph, "access");
    let refresh_aad = crypto::token_aad(policy_id, graph, "refresh");
    let onedrive_task = insert_cleanup_task(
        &db,
        &cleanup_payload(
            policy_id,
            ONEDRIVE,
            json!({
                "cloud": "global",
                "drive_id": "drive",
                "root_item_id": "root",
                "access_token_ciphertext": legacy_token(LEGACY_KEY, &access_aad, "access-token"),
                "refresh_token_ciphertext": legacy_token(LEGACY_KEY, &refresh_aad, "refresh-token"),
            }),
        ),
    )
    .await;
    let remote_aad =
        |field: &str| format!("storage_policy_cleanup:{policy_id}:remote_node:9:{field}");
    let remote_task = insert_cleanup_task(
        &db,
        &cleanup_payload(
            policy_id,
            REMOTE,
            json!({
                "id": 9,
                "name": "node",
                "base_url": "https://node.example.test",
                "access_key_ciphertext": legacy_token(LEGACY_KEY, &remote_aad("access_key"), "ak"),
                "secret_key_ciphertext": legacy_token(LEGACY_KEY, &remote_aad("secret_key"), "sk"),
            }),
        ),
    )
    .await;

    let [_, tasks] = reseal_storage(&db, Some(LEGACY_KEY)).await;
    assert_eq!(tasks.resealed, 3);
    assert!(tasks.unreadable.is_empty());

    let snapshot = task_payload(&db, static_task).await;
    let envelope = snapshot
        .pointer("/driver_snapshot/payload/ciphertext")
        .and_then(Value::as_str)
        .unwrap();
    assert_eq!(
        crypto::decrypt_connector_credential(CURRENT_KEY, policy_id, S3, 1, envelope).unwrap(),
        CREDENTIAL
    );
    let snapshot = task_payload(&db, onedrive_task).await;
    for (field, aad, token) in [
        ("access_token_ciphertext", &access_aad, "access-token"),
        ("refresh_token_ciphertext", &refresh_aad, "refresh-token"),
    ] {
        let sealed = snapshot
            .pointer(&format!("/driver_snapshot/payload/{field}"))
            .and_then(Value::as_str)
            .unwrap();
        assert_eq!(
            crypto::decrypt_token(CURRENT_KEY, aad.as_bytes(), sealed).unwrap(),
            token
        );
    }
    let snapshot = task_payload(&db, remote_task).await;
    let sealed = snapshot
        .pointer("/driver_snapshot/payload/secret_key_ciphertext")
        .and_then(Value::as_str)
        .unwrap();
    assert_eq!(
        crypto::decrypt_token(CURRENT_KEY, remote_aad("secret_key").as_bytes(), sealed).unwrap(),
        "sk"
    );
    // The rest of the payload is kept as it was.
    assert_eq!(
        snapshot.pointer("/policy/id").and_then(Value::as_i64),
        Some(policy_id)
    );
}

#[tokio::test]
async fn a_snapshot_with_one_unreadable_field_is_left_unchanged() {
    let db = database().await;
    let policy_id = insert_policy(&db).await;
    let access_aad = crypto::token_aad(policy_id, "microsoft_graph", "access");
    let refresh_aad = crypto::token_aad(policy_id, "microsoft_graph", "refresh");
    let payload = cleanup_payload(
        policy_id,
        ONEDRIVE,
        json!({
            "access_token_ciphertext": legacy_token(LEGACY_KEY, &access_aad, "access-token"),
            "refresh_token_ciphertext": legacy_token("another-lost-key", &refresh_aad, "refresh"),
        }),
    );
    let task = insert_cleanup_task(&db, &payload).await;

    let [_, tasks] = reseal_storage(&db, Some(LEGACY_KEY)).await;

    assert_eq!(tasks.unreadable, vec![task]);
    assert_eq!(task_payload(&db, task).await, payload);
}

#[tokio::test]
async fn unreadable_storage_credentials_refuse_startup_without_the_legacy_key() {
    let db = database().await;
    let policy_id = insert_policy(&db).await;
    insert_connector_credential(
        &db,
        policy_id,
        legacy_connector_envelope(LEGACY_KEY, policy_id, S3),
    )
    .await;

    let reports = reseal_storage(&db, None).await;
    let error = finish(&storage_keys(None), &reports, &[])
        .expect_err("legacy storage envelopes without the old key must refuse startup")
        .to_string();

    assert!(
        error.contains("auth.legacy_storage_credential_secret_key"),
        "{error}"
    );
    assert!(
        error.contains(&format!(
            "storage_policy_connector_credentials (policy_id {policy_id})"
        )),
        "{error}"
    );
}

#[test]
fn remote_target_credentials_reseal_with_the_target_as_owner() {
    let row = remote_storage_target_credential::Model {
        id: 1,
        target_id: 42,
        connector_id: S3.to_owned(),
        schema_version: 1,
        revision: 1,
        ciphertext: legacy_connector_envelope(LEGACY_KEY, 42, S3),
        created_at: now(),
        updated_at: now(),
    };

    let RowReseal::Replace(resealed) = RemoteTargetCredentials
        .reseal(&storage_keys(Some(LEGACY_KEY)), &row)
        .unwrap()
    else {
        panic!("a legacy remote target credential is resealed");
    };

    assert_eq!(
        crypto::decrypt_connector_credential(CURRENT_KEY, 42, S3, 1, &resealed).unwrap(),
        CREDENTIAL
    );
}
