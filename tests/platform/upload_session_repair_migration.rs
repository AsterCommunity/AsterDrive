//! #922: the data repair restores sessions that #897 marked failed after they
//! completed, and changes nothing else. Runs on the backend selected by
//! `ASTER_TEST_DATABASE_BACKEND`, like the CI integration matrix.
#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]
use crate::common;

use aster_drive::db::repository::{file_repo, policy_repo, upload_session_repo};
use aster_drive_model::entities::upload_session::{self, Entity as UploadSession};
use aster_drive_model::types::{UploadSessionKind, UploadSessionStatus};
use chrono::{Duration, Utc};
use sea_orm::{EntityTrait, QueryOrder, Set};

struct SessionRow {
    id: &'static str,
    status: UploadSessionStatus,
    kind: UploadSessionKind,
    object_temp_key: Option<String>,
    object_multipart_id: Option<&'static str>,
    file_id: Option<i64>,
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn insert_session(
    state: &aster_drive::runtime::PrimaryAppState,
    user_id: i64,
    policy_id: i64,
    row: SessionRow,
) {
    let now = Utc::now();
    upload_session_repo::create(
        state.writer_db(),
        upload_session::ActiveModel {
            id: Set(row.id.to_string()),
            user_id: Set(user_id),
            team_id: Set(None),
            frontend_client_id: Set(None),
            filename: Set(format!("{}.bin", row.id)),
            mime_type: Set("application/octet-stream".to_string()),
            total_size: Set(10),
            chunk_size: Set(5),
            total_chunks: Set(2),
            received_count: Set(2),
            folder_id: Set(None),
            policy_id: Set(policy_id),
            placement_profile_id: Set(1),
            placement_rule_id: Set(None),
            placement_revision: Set(1),
            placement_execution_preference: Set("automatic".to_string()),
            status: Set(row.status),
            session_kind: Set(row.kind),
            object_temp_key: Set(row.object_temp_key),
            object_multipart_id: Set(row.object_multipart_id.map(str::to_string)),
            provider_session_ciphertext: Set(None),
            file_id: Set(row.file_id),
            created_at: Set(now - Duration::days(2)),
            expires_at: Set(now - Duration::days(1)),
            updated_at: Set(now - Duration::days(1)),
        },
    )
    .await
    .unwrap();
}

async fn all_sessions(state: &aster_drive::runtime::PrimaryAppState) -> Vec<upload_session::Model> {
    UploadSession::find()
        .order_by_asc(upload_session::Column::Id)
        .all(state.writer_db())
        .await
        .unwrap()
}

#[tokio::test]
async fn upload_session_repair_restores_only_failed_sessions_with_a_file() {
    let state = common::setup().await;
    let user = common::create_test_account(&state, "repairfixture", "repair@test.com", "pass1234")
        .await
        .unwrap();
    let policy = policy_repo::find_default(state.writer_db())
        .await
        .unwrap()
        .expect("default policy should exist");
    let temp_path = aster_forge_utils::paths::join_path(
        &state.config.server.temp_dir,
        &uuid::Uuid::new_v4().to_string(),
    );
    tokio::fs::create_dir_all(&state.config.server.temp_dir)
        .await
        .unwrap();
    tokio::fs::write(&temp_path, b"published").await.unwrap();
    let file = aster_drive::services::files::file::store_from_temp(
        &state,
        user.id,
        aster_drive::services::files::file::StoreFromTempRequest::new(
            None,
            "published.bin",
            &temp_path,
            9,
        ),
    )
    .await
    .unwrap();
    let blob = file_repo::find_blob_by_id(state.writer_db(), file.blob_id)
        .await
        .unwrap();
    let blob_path = blob.storage_path.clone().expect("stored blob has a path");

    let rows = [
        // #897 victims: completed, then rewritten to failed.
        SessionRow {
            id: "repair-1-relay-multipart",
            status: UploadSessionStatus::Failed,
            kind: UploadSessionKind::ProviderRelayMultipart,
            object_temp_key: Some(blob_path.clone()),
            object_multipart_id: Some("multipart-1"),
            file_id: Some(file.id),
        },
        SessionRow {
            id: "repair-2-provider-resumable",
            status: UploadSessionStatus::Failed,
            kind: UploadSessionKind::ProviderRelayResumable,
            object_temp_key: None,
            object_multipart_id: None,
            file_id: Some(file.id),
        },
        // Untouched rows.
        SessionRow {
            id: "repair-3-failed-unpublished",
            status: UploadSessionStatus::Failed,
            kind: UploadSessionKind::ProviderRelayMultipart,
            object_temp_key: Some("unpublished/temp".to_string()),
            object_multipart_id: Some("multipart-3"),
            file_id: None,
        },
        SessionRow {
            id: "repair-4-completed",
            status: UploadSessionStatus::Completed,
            kind: UploadSessionKind::OffsetStaging,
            object_temp_key: None,
            object_multipart_id: None,
            file_id: Some(file.id),
        },
        // No real flow writes a file_id on an open session. It has one here
        // so that a predicate also matching `uploading` would change the row.
        SessionRow {
            id: "repair-5-uploading",
            status: UploadSessionStatus::Uploading,
            kind: UploadSessionKind::OffsetStaging,
            object_temp_key: None,
            object_multipart_id: None,
            file_id: Some(file.id),
        },
    ];
    for row in rows {
        insert_session(&state, user.id, policy.id, row).await;
    }
    let before = all_sessions(&state).await;
    assert_eq!(before.len(), 5);

    common::rerun_migration(state.writer_db(), common::UPLOAD_SESSION_REPAIR_MIGRATION).await;

    let after = all_sessions(&state).await;
    let expected = before
        .iter()
        .cloned()
        .map(|mut row| {
            if row.id.starts_with("repair-1-") || row.id.starts_with("repair-2-") {
                row.status = UploadSessionStatus::Completed;
            }
            row
        })
        .collect::<Vec<_>>();
    for (actual, expected) in after.iter().zip(&expected) {
        assert_eq!(
            actual, expected,
            "only the status of #897 victims may change"
        );
    }
    assert_eq!(after.len(), expected.len());

    common::rerun_migration(state.writer_db(), common::UPLOAD_SESSION_REPAIR_MIGRATION).await;
    assert_eq!(
        all_sessions(&state).await,
        after,
        "a second run changes nothing"
    );
}
