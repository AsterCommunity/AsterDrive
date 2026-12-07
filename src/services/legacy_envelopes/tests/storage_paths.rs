//! Storage reseal paths: the trimmed legacy key, malformed rows, obsolete pre-v0.5 cleanup
//! tasks, retryable cleanup tasks and the remote snapshot fields.

use aster_drive_model::entities::{background_task, storage_policy_connector_credential};
use aster_drive_model::types::{BackgroundTaskStatus, StoredTaskPayload};
use sea_orm::{ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, Set};
use serde_json::{Value, json};

use super::storage::{
    CREDENTIAL, REMOTE, S3, cleanup_payload, insert_cleanup_task, insert_connector_credential,
    insert_policy, legacy_connector_envelope, legacy_token, storage_keys, task_payload,
};
use super::{CURRENT_KEY, LEGACY_KEY, legacy_seal};
use crate::services::legacy_envelopes::storage::{
    CleanupTasks, ConnectorCredentials, reseal_snapshot,
};
use crate::services::legacy_envelopes::{RowReseal, finish, reseal_source};
use crate::services::storage_policy::credential::crypto::{self, STORAGE_CREDENTIAL_CONTEXT};

async fn set_task_status(db: &DatabaseConnection, id: i64, status: BackgroundTaskStatus) {
    background_task::Entity::update_many()
        .col_expr(
            background_task::Column::Status,
            sea_orm::sea_query::Expr::value(status),
        )
        .filter(background_task::Column::Id.eq(id))
        .exec(db)
        .await
        .expect("task status should update");
}

async fn insert_raw_task(db: &DatabaseConnection, payload: &str) -> i64 {
    let id = insert_cleanup_task(db, &json!({})).await;
    let mut task: background_task::ActiveModel = background_task::Entity::find_by_id(id)
        .one(db)
        .await
        .unwrap()
        .expect("task exists")
        .into();
    task.payload_json = Set(StoredTaskPayload(payload.to_owned()));
    task.update(db).await.expect("task payload should update");
    id
}

#[tokio::test]
async fn a_padded_legacy_storage_key_opens_what_the_trimming_wrapper_sealed() {
    let (db, policy_id) = database_with_policy().await;
    // Earlier storage wrappers trimmed their key before sealing: the configured padded value
    // opens it, as the legacy setting is trimmed the same way.
    insert_connector_credential(
        &db,
        policy_id,
        legacy_connector_envelope(LEGACY_KEY, policy_id, S3),
    )
    .await;
    assert_ne!(LEGACY_KEY, LEGACY_KEY.trim());

    let report = reseal_source(&db, &storage_keys(Some(LEGACY_KEY)), &ConnectorCredentials)
        .await
        .unwrap();

    assert_eq!(report.resealed, 1);
    let row = storage_policy_connector_credential::Entity::find()
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        crypto::decrypt_connector_credential(CURRENT_KEY, policy_id, S3, 1, &row.ciphertext)
            .unwrap(),
        CREDENTIAL
    );

    // An envelope sealed under the untrimmed bytes was never written by a release, and the
    // trimmed legacy key does not open it.
    let untrimmed = legacy_seal(LEGACY_KEY, STORAGE_CREDENTIAL_CONTEXT, "aad", b"secret");
    assert_eq!(
        storage_keys(Some(LEGACY_KEY))
            .reseal(b"aad", &untrimmed)
            .unwrap(),
        crate::services::legacy_envelopes::Resealed::Unreadable
    );
}

/// A database with a storage policy whose id differs from its credential's row id: an unrelated
/// policy without a credential is inserted first.
async fn database_with_policy() -> (DatabaseConnection, i64) {
    let db = super::database().await;
    insert_policy(&db).await;
    let policy_id = insert_policy(&db).await;
    (db, policy_id)
}

#[tokio::test]
async fn malformed_rows_refuse_startup_naming_them_without_a_key_hint() {
    let (db, policy_id) = database_with_policy().await;
    let credential_id =
        insert_connector_credential(&db, policy_id, "not an envelope".to_owned()).await;
    assert_ne!(credential_id, policy_id);
    let bad_json = insert_raw_task(&db, "{ not json").await;
    let mut no_connector = cleanup_payload(policy_id, S3, json!({}));
    no_connector["driver_snapshot"]
        .as_object_mut()
        .unwrap()
        .remove("connector_id");
    let no_connector = insert_cleanup_task(&db, &no_connector).await;
    let mut no_payload = cleanup_payload(policy_id, S3, json!({}));
    no_payload["driver_snapshot"]
        .as_object_mut()
        .unwrap()
        .remove("payload");
    let no_payload = insert_cleanup_task(&db, &no_payload).await;

    // With or without the legacy key: no key can open a malformed row.
    for legacy in [Some(LEGACY_KEY), None] {
        let keys = storage_keys(legacy);
        let reports = [
            reseal_source(&db, &keys, &ConnectorCredentials)
                .await
                .unwrap(),
            reseal_source(&db, &keys, &CleanupTasks).await.unwrap(),
        ];
        assert_eq!(reports[0].malformed, vec![policy_id]);
        let mut tasks = vec![bad_json, no_connector, no_payload];
        tasks.sort_unstable();
        assert_eq!(reports[1].malformed, tasks);
        assert!(reports.iter().all(|report| report.unreadable.is_empty()));

        let error = finish(&keys, &reports, &[])
            .expect_err("malformed rows must refuse startup")
            .to_string();
        assert!(error.contains("Repair or delete these rows"), "{error}");
        assert!(
            error.contains(&format!(
                "storage_policy_connector_credentials (policy_id {policy_id})"
            )),
            "{error}"
        );
        assert!(error.contains(&format!("task_id {}", tasks[0])), "{error}");
        assert!(!error.contains("legacy"), "no key hint: {error}");
    }
}

#[tokio::test]
async fn failed_and_canceled_cleanup_tasks_are_resealed_and_succeeded_ones_are_left() {
    let (db, policy_id) = database_with_policy().await;
    let payload = cleanup_payload(
        policy_id,
        S3,
        json!({ "ciphertext": legacy_connector_envelope(LEGACY_KEY, policy_id, S3) }),
    );
    let mut tasks = Vec::new();
    for status in [
        BackgroundTaskStatus::Failed,
        BackgroundTaskStatus::Canceled,
        BackgroundTaskStatus::Succeeded,
    ] {
        let id = insert_cleanup_task(&db, &payload).await;
        set_task_status(&db, id, status).await;
        tasks.push(id);
    }

    let report = reseal_source(&db, &storage_keys(Some(LEGACY_KEY)), &CleanupTasks)
        .await
        .unwrap();

    assert_eq!(report.resealed, 2);
    for id in &tasks[..2] {
        let envelope = task_payload(&db, *id).await;
        let envelope = envelope
            .pointer("/driver_snapshot/payload/ciphertext")
            .and_then(Value::as_str)
            .unwrap()
            .to_owned();
        assert_eq!(
            crypto::decrypt_connector_credential(CURRENT_KEY, policy_id, S3, 1, &envelope).unwrap(),
            CREDENTIAL
        );
    }
    assert_eq!(task_payload(&db, tasks[2]).await, payload);
}

#[test]
fn remote_snapshot_fields_are_resealed_and_a_snapshot_without_its_node_is_malformed() {
    let keys = storage_keys(Some(LEGACY_KEY));
    let aad = |field: &str| format!("storage_policy_cleanup:5:remote_node:9:{field}");
    let mut payload = json!({
        "id": 9,
        "name": "node",
        "base_url": "https://node.example.test",
        "access_key_ciphertext": legacy_token(LEGACY_KEY, &aad("access_key"), "ak"),
        "secret_key_ciphertext": legacy_token(LEGACY_KEY, &aad("secret_key"), "sk"),
    });

    assert_eq!(
        reseal_snapshot(&keys, REMOTE, 5, &mut payload).unwrap(),
        RowReseal::Replace(())
    );
    for (field, value) in [("access_key", "ak"), ("secret_key", "sk")] {
        let sealed = payload[format!("{field}_ciphertext")].as_str().unwrap();
        assert_eq!(
            crypto::decrypt_token(CURRENT_KEY, aad(field).as_bytes(), sealed).unwrap(),
            value
        );
    }
    assert_eq!(payload["name"], "node");
    assert_eq!(
        reseal_snapshot(&keys, REMOTE, 5, &mut payload).unwrap(),
        RowReseal::Current
    );

    let mut without_node = payload.clone();
    without_node.as_object_mut().unwrap().remove("id");
    assert_eq!(
        reseal_snapshot(&keys, REMOTE, 5, &mut without_node).unwrap(),
        RowReseal::Malformed
    );
}

/// A storage cleanup task written by v0.4 (before #469): its snapshot is tagged by driver kind
/// and has no connector id, so no release since can run it. It holds no secret to reseal, is
/// listed once and never refuses startup, with or without the legacy key.
#[tokio::test]
async fn a_pre_v0_5_cleanup_task_is_obsolete_and_never_refuses_startup() {
    let (db, policy_id) = database_with_policy().await;
    let aad = |field: &str| format!("storage_policy_cleanup:{policy_id}:remote_node:9:{field}");
    // The shape v0.4.0 serialized (`StoragePolicyTempCleanupTaskPayload` with a kind-tagged
    // `StoragePolicyCleanupDriverSnapshot::RemoteNode`).
    let payload = json!({
        "policy": {
            "id": policy_id,
            "name": "deleted remote",
            "driver_type": "remote",
            "endpoint": "",
            "bucket": "",
            "access_key": "",
            "secret_key": "",
            "base_path": "",
            "remote_node_id": 9,
            "remote_storage_target_key": "target",
            "max_file_size": 0,
            "allowed_types": "[]",
            "options": "{}",
            "is_default": false,
            "chunk_size": 0
        },
        "driver_snapshot": {
            "kind": "remote_node",
            "id": 9,
            "name": "node",
            "base_url": "https://node.example.test",
            "transport_mode": "direct",
            "access_key_ciphertext": legacy_token(LEGACY_KEY, &aad("access_key"), "ak"),
            "secret_key_ciphertext": legacy_token(LEGACY_KEY, &aad("secret_key"), "sk"),
            "last_capabilities": ""
        },
        "onedrive_credential": null,
        "remote_node": null,
        "temp_keys": ["owned-object"],
        "multipart_uploads": []
    });
    let task = insert_cleanup_task(&db, &payload).await;

    for legacy in [Some(LEGACY_KEY), None] {
        let keys = storage_keys(legacy);
        let report = reseal_source(&db, &keys, &CleanupTasks).await.unwrap();
        assert_eq!(report.obsolete, vec![task]);
        assert!(report.unreadable.is_empty() && report.malformed.is_empty());
        assert_eq!(report.resealed, 0);
        finish(&keys, &[report], &[]).expect("an obsolete task never refuses startup");
        assert_eq!(task_payload(&db, task).await, payload);
    }
}

/// A v0.4 cleanup task of an S3 policy: no driver snapshot, plaintext keys in the policy
/// snapshot, a driver type and no connector. It is obsolete like the snapshot-carrying ones,
/// not silently current.
#[tokio::test]
async fn a_pre_v0_5_cleanup_task_without_a_snapshot_is_obsolete() {
    let (db, policy_id) = database_with_policy().await;
    let payload = json!({
        "policy": {
            "id": policy_id,
            "name": "deleted s3",
            "driver_type": "s3",
            "endpoint": "https://s3.example.test",
            "bucket": "archive",
            "access_key": "AKIA-plaintext",
            "secret_key": "plaintext-secret",
            "base_path": "",
            "remote_node_id": null,
            "remote_storage_target_key": null,
            "max_file_size": 0,
            "allowed_types": "[]",
            "options": "{}",
            "is_default": false,
            "chunk_size": 0
        },
        "driver_snapshot": null,
        "temp_keys": ["owned-object"],
        "multipart_uploads": []
    });
    let task = insert_cleanup_task(&db, &payload).await;

    let keys = storage_keys(None);
    let report = reseal_source(&db, &keys, &CleanupTasks).await.unwrap();

    assert_eq!(report.obsolete, vec![task]);
    assert!(
        report
            .obsolete_advice
            .is_some_and(|advice| advice.contains("before v0.5.0"))
    );
    finish(&keys, &[report], &[]).expect("an obsolete task never refuses startup");
    assert_eq!(task_payload(&db, task).await, payload);
}
