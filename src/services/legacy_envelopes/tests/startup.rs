//! The startup step end to end: which purposes run on which node, the remote storage target
//! credentials through the database, and the short-lived rows it lists.

use aster_drive_model::entities::{
    master_binding, remote_storage_target, remote_storage_target_credential,
    storage_policy_authorization_flow, storage_policy_connector_credential, upload_session,
};
use aster_drive_model::types::{
    ResolvedRemoteTransport, StorageAuthorizationFlowStatus, StorageCredentialProvider,
    UploadSessionKind, UploadSessionStatus,
};
use chrono::Duration;
use sea_orm::{ActiveModelTrait, DatabaseConnection, EntityTrait, Set};

use super::storage::{
    CREDENTIAL, S3, insert_connector_credential, insert_policy, legacy_connector_envelope,
    storage_keys,
};
use super::{
    CURRENT_KEY, LEGACY_KEY, auth, database, factor_aad, insert_factor, insert_user,
    legacy_mfa_seal, now,
};
use crate::config::node_mode::NodeRuntimeMode;
use crate::db::repository::legacy_envelope_repo;
use crate::services::legacy_envelopes::storage::RemoteTargetCredentials;
use crate::services::legacy_envelopes::{reseal_on_startup, reseal_source};
use crate::services::storage_policy::credential::crypto;

async fn insert_remote_target(db: &DatabaseConnection, key: &str) -> i64 {
    let binding = master_binding::ActiveModel {
        name: Set(format!("binding-{key}")),
        master_url: Set("https://primary.example.test".to_owned()),
        access_key: Set(format!("access-{key}")),
        secret_key: Set(format!("secret-{key}")),
        storage_namespace: Set(format!("ns-{key}")),
        is_enabled: Set(true),
        resolved_transport: Set(ResolvedRemoteTransport::Direct),
        desired_revision: Set(0),
        applied_revision: Set(0),
        created_at: Set(now()),
        updated_at: Set(now()),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("master binding should insert");
    remote_storage_target::ActiveModel {
        master_binding_id: Set(binding.id),
        target_key: Set(format!("target-{key}")),
        name: Set(format!("target {key}")),
        connector_id: Set(Some(S3.to_owned())),
        connector_config: Set(None),
        desired_revision: Set(0),
        applied_revision: Set(0),
        last_error: Set(String::new()),
        created_at: Set(now()),
        updated_at: Set(now()),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("remote storage target should insert")
    .id
}

async fn insert_target_credential(db: &DatabaseConnection, target_id: i64, ciphertext: String) {
    remote_storage_target_credential::ActiveModel {
        target_id: Set(target_id),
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
    .expect("remote target credential should insert");
}

#[tokio::test]
async fn remote_target_credentials_are_paged_resealed_and_reported_by_target() {
    let db = database().await;
    // A target without a credential first, so credential row ids differ from target ids.
    insert_remote_target(&db, "unrelated").await;
    let readable = insert_remote_target(&db, "readable").await;
    let lost = insert_remote_target(&db, "lost").await;
    insert_target_credential(
        &db,
        readable,
        legacy_connector_envelope(LEGACY_KEY, readable, S3),
    )
    .await;
    insert_target_credential(
        &db,
        lost,
        legacy_connector_envelope("another-lost-key-value", lost, S3),
    )
    .await;

    let report = reseal_source(
        &db,
        &storage_keys(Some(LEGACY_KEY)),
        &RemoteTargetCredentials,
    )
    .await
    .unwrap();

    assert_eq!(report.resealed, 1);
    assert_eq!(report.unreadable, vec![lost]);
    let rows = remote_storage_target_credential::Entity::find()
        .all(&db)
        .await
        .unwrap();
    let row = rows.iter().find(|row| row.target_id == readable).unwrap();
    // Reported by target, never by credential row.
    assert_ne!(row.id, readable);
    let lost_row = rows.iter().find(|row| row.target_id == lost).unwrap();
    assert_ne!(lost_row.id, lost);
    assert_eq!(
        crypto::decrypt_connector_credential(CURRENT_KEY, readable, S3, 1, &row.ciphertext)
            .unwrap(),
        CREDENTIAL
    );
}

#[tokio::test]
async fn storage_secrets_reseal_on_every_node_and_mfa_only_on_a_primary() {
    let db = database().await;
    let policy_id = insert_policy(&db).await;
    insert_connector_credential(
        &db,
        policy_id,
        legacy_connector_envelope(LEGACY_KEY, policy_id, S3),
    )
    .await;
    insert_user(&db, "unrelated").await;
    let user_id = insert_user(&db, "follower-mfa").await;
    let factor = legacy_mfa_seal(LEGACY_KEY, &factor_aad(user_id));
    let factor_id = insert_factor(&db, user_id, factor.clone()).await;
    assert_ne!(factor_id, user_id);
    // Only the storage legacy key: a follower never reads MFA secrets, so their legacy
    // envelopes must not refuse its startup.
    let mut config = auth(Some(LEGACY_KEY));
    config.legacy_mfa_secret_key = None;

    reseal_on_startup(&db, &config, NodeRuntimeMode::Follower, now())
        .await
        .expect("a follower reseals storage secrets only");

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
    let error = reseal_on_startup(&db, &config, NodeRuntimeMode::Primary, now())
        .await
        .expect_err("a primary refuses MFA secrets it cannot open")
        .to_string();
    assert!(
        error.contains(&format!("mfa_factors (user_id {user_id})")),
        "{error}"
    );

    config.legacy_mfa_secret_key = Some(LEGACY_KEY.to_owned());
    reseal_on_startup(&db, &config, NodeRuntimeMode::Primary, now())
        .await
        .expect("with the legacy MFA key a primary reseals them");
}

#[tokio::test]
async fn in_progress_short_lived_rows_are_listed_and_finished_ones_are_not() {
    let db = database().await;
    let policy_id = insert_policy(&db).await;
    let user_id = insert_user(&db, "short-lived").await;
    let mut pending = Vec::new();
    for (status, expires_in) in [
        (
            StorageAuthorizationFlowStatus::Pending,
            Duration::minutes(5),
        ),
        (
            StorageAuthorizationFlowStatus::Pending,
            Duration::minutes(-5),
        ),
        (
            StorageAuthorizationFlowStatus::Consumed,
            Duration::minutes(5),
        ),
    ] {
        let flow = storage_policy_authorization_flow::ActiveModel {
            provider: Set(StorageCredentialProvider::MicrosoftGraph),
            policy_id: Set(Some(policy_id)),
            created_by_user_id: Set(user_id),
            state_hash: Set(format!("state-{status:?}-{expires_in}")),
            pkce_verifier: Set(None),
            redirect_uri: Set("https://drive.example.test/callback".to_owned()),
            scopes: Set("files".to_owned()),
            context: Set("{}".to_owned()),
            status: Set(status),
            created_at: Set(now()),
            expires_at: Set(now() + expires_in),
            consumed_at: Set(None),
            ..Default::default()
        }
        .insert(&db)
        .await
        .expect("authorization flow should insert");
        if status == StorageAuthorizationFlowStatus::Pending && expires_in > Duration::zero() {
            pending.push(flow.id);
        }
    }
    for (id, status, sealed) in [
        ("uploading", UploadSessionStatus::Uploading, true),
        ("no-provider-state", UploadSessionStatus::Uploading, false),
        ("failed", UploadSessionStatus::Failed, true),
    ] {
        upload_session::ActiveModel {
            id: Set(id.to_owned()),
            user_id: Set(user_id),
            team_id: Set(None),
            frontend_client_id: Set(None),
            filename: Set(format!("{id}.bin")),
            mime_type: Set("application/octet-stream".to_owned()),
            total_size: Set(1),
            chunk_size: Set(1),
            total_chunks: Set(1),
            received_count: Set(0),
            folder_id: Set(None),
            policy_id: Set(policy_id),
            placement_profile_id: Set(1),
            placement_rule_id: Set(None),
            placement_revision: Set(1),
            placement_execution_preference: Set("automatic".to_owned()),
            status: Set(status),
            session_kind: Set(UploadSessionKind::Stream),
            object_temp_key: Set(None),
            object_multipart_id: Set(None),
            provider_session_ciphertext: Set(sealed.then(|| "sealed-state".to_owned())),
            file_id: Set(None),
            created_at: Set(now()),
            expires_at: Set(now() + Duration::hours(1)),
            updated_at: Set(now()),
        }
        .insert(&db)
        .await
        .expect("upload session should insert");
    }

    assert_eq!(
        legacy_envelope_repo::pending_storage_authorization_ids(&db, now())
            .await
            .unwrap(),
        pending
    );
    assert_eq!(
        legacy_envelope_repo::in_progress_provider_upload_ids(&db)
            .await
            .unwrap(),
        vec!["uploading".to_owned()]
    );
    // Listing never refuses startup.
    reseal_on_startup(
        &db,
        &auth(Some(LEGACY_KEY)),
        NodeRuntimeMode::Primary,
        now(),
    )
    .await
    .expect("short-lived rows are listed, not fatal");
}
