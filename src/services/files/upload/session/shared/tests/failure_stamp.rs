//! A failed completion stage is stamped when it fails, not when the stage started.

use super::*;
use aster_drive_model::entities::user;
use aster_drive_model::types::{UploadSessionKind, UserRole, UserStatus};
use aster_forge_utils::time::{ManualClock, SystemClock, TimeSource as _};
use sea_orm::ActiveModelTrait;

#[tokio::test]
async fn failed_completion_stage_is_stamped_at_failure_time() {
    let state = crate::runtime::tasks::test_support::setup_primary_state().await;
    let db = state.writer_db().clone();
    let clock = ManualClock::new(SystemClock.now());
    let forge_clock = aster_forge_db::clock::Clock::new(std::sync::Arc::new(clock.clone()));
    let started = clock.now();
    let owner = user::ActiveModel {
        username: Set(format!("stamp-{}", uuid::Uuid::new_v4())),
        email: Set(format!("stamp-{}@test.invalid", uuid::Uuid::new_v4())),
        password_hash: Set("test".to_string()),
        role: Set(UserRole::User),
        status: Set(UserStatus::Active),
        must_change_password: Set(false),
        session_version: Set(0),
        email_verified_at: Set(Some(started)),
        pending_email: Set(None),
        storage_used: Set(0),
        storage_quota: Set(0),
        policy_group_id: Set(None),
        created_at: Set(started),
        updated_at: Set(started),
        config: Set(None),
        ..Default::default()
    }
    .insert(&db)
    .await
    .unwrap();
    let policy = crate::storage::connectors::test_support::insertable_policy(
        crate::storage::connectors::test_support::local_policy("/tmp/stamp-unused".to_string()),
    )
    .insert(&db)
    .await
    .unwrap();
    let session = upload_session_repo::create(
        &db,
        upload_session::ActiveModel {
            id: Set(uuid::Uuid::new_v4().to_string()),
            user_id: Set(owner.id),
            team_id: Set(None),
            frontend_client_id: Set(None),
            filename: Set("stamped.bin".to_string()),
            mime_type: Set("application/octet-stream".to_string()),
            total_size: Set(1),
            chunk_size: Set(1),
            total_chunks: Set(1),
            received_count: Set(1),
            folder_id: Set(None),
            policy_id: Set(policy.id),
            placement_profile_id: Set(1),
            placement_rule_id: Set(None),
            placement_revision: Set(1),
            placement_execution_preference: Set("automatic".to_string()),
            status: Set(UploadSessionStatus::Uploading),
            session_kind: Set(UploadSessionKind::OffsetStaging),
            object_temp_key: Set(None),
            object_multipart_id: Set(None),
            provider_session_ciphertext: Set(None),
            file_id: Set(None),
            created_at: Set(started),
            expires_at: Set(started + chrono::Duration::hours(1)),
            updated_at: Set(started),
        },
    )
    .await
    .unwrap();

    let result = run_upload_completion_stage(
        &db,
        &session,
        UploadSessionStatus::Uploading,
        "completed upload session",
        async {
            // The stage runs for ten minutes before it fails.
            clock.advance(chrono::Duration::minutes(10));
            Err(AsterError::validation_error("completion rejected"))
        },
        &forge_clock,
    )
    .await;
    assert!(result.is_err());
    let failed = upload_session_repo::find_by_id(&db, &session.id)
        .await
        .unwrap();
    assert_eq!(failed.status, UploadSessionStatus::Failed);
    assert_eq!(failed.updated_at, started + chrono::Duration::minutes(10));
}
