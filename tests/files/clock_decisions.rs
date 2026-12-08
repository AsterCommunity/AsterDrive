//! Expiry and retention decisions read the state clock: each test pins the state to a
//! `ManualClock`, moves it across a boundary and observes the decision flip, without sleeping.

use crate::common;
use aster_drive::db::repository::{folder_repo, policy_repo, upload_session_repo};
use aster_drive::services::files::{folder, lock, trash, upload};
use aster_drive::services::workspace::activity;
use aster_drive_model::types::{EntityType, UploadSessionKind, UploadSessionStatus};
use aster_forge_utils::time::{ManualClock, SystemClock, TimeSource as _};
use chrono::Duration;
use std::sync::Arc;

async fn clocked_state() -> (ManualClock, aster_drive::runtime::PrimaryAppState) {
    let clock = ManualClock::new(SystemClock.now());
    let state = common::setup_with_clock(Arc::new(clock.clone())).await;
    (clock, state)
}

#[actix_web::test]
async fn lock_expires_exactly_when_the_state_clock_reaches_its_timeout() {
    let (clock, state) = clocked_state().await;
    let user =
        common::create_test_account(&state, "clocklock", "clocklock@example.com", "pass1234")
            .await
            .unwrap();
    let locked = folder::create(&state, user.id, "Clocked", None)
        .await
        .unwrap();
    lock::lock(
        &state,
        EntityType::Folder,
        locked.id,
        Some(user.id),
        None,
        Some(Duration::seconds(60)),
    )
    .await
    .unwrap();

    clock.advance(Duration::seconds(59));
    assert_eq!(lock::cleanup_expired(&state).await.unwrap(), 0);
    assert!(
        folder::delete(&state, locked.id, user.id).await.is_err(),
        "an unexpired lock must still block the deletion"
    );

    clock.advance(Duration::seconds(1));
    folder::delete(&state, locked.id, user.id).await.unwrap();
    assert_eq!(lock::cleanup_expired(&state).await.unwrap(), 1);
}

#[actix_web::test]
async fn trash_is_purged_only_after_the_retention_measured_by_the_state_clock() {
    let (clock, state) = clocked_state().await;
    state
        .runtime_config
        .apply(common::system_config_model("trash_retention_days", "7"));
    let user =
        common::create_test_account(&state, "clocktrash", "clocktrash@example.com", "pass1234")
            .await
            .unwrap();
    let trashed = folder::create(&state, user.id, "Trashed", None)
        .await
        .unwrap();
    folder::delete(&state, trashed.id, user.id).await.unwrap();

    clock.advance(Duration::days(7) - Duration::seconds(1));
    assert_eq!(trash::cleanup_expired(&state).await.unwrap(), 0);
    assert!(
        folder_repo::find_by_id(state.writer_db(), trashed.id)
            .await
            .is_ok()
    );

    clock.advance(Duration::seconds(2));
    assert_eq!(trash::cleanup_expired(&state).await.unwrap(), 1);
    assert!(
        folder_repo::find_by_id(state.writer_db(), trashed.id)
            .await
            .is_err()
    );
}

#[actix_web::test]
async fn activity_retention_cutoff_is_measured_by_the_state_clock() {
    let (clock, state) = clocked_state().await;
    state.runtime_config.apply(common::system_config_model(
        "workspace_activity_retention_days",
        "1",
    ));
    let user = common::create_test_account(&state, "clockact", "clockact@example.com", "pass1234")
        .await
        .unwrap();
    folder::create(&state, user.id, "Recorded", None)
        .await
        .unwrap();

    clock.advance(Duration::days(1) - Duration::seconds(1));
    assert_eq!(activity::cleanup_expired(&state).await.unwrap(), 0);

    clock.advance(Duration::seconds(2));
    assert!(activity::cleanup_expired(&state).await.unwrap() >= 1);
}

#[actix_web::test]
async fn expired_assembling_upload_is_taken_over_only_after_its_assembly_lease_goes_stale() {
    use sea_orm::Set;

    let (clock, state) = clocked_state().await;
    let user =
        common::create_test_account(&state, "clockupload", "clockupload@example.com", "pass1234")
            .await
            .unwrap();
    let policy = policy_repo::find_default(state.writer_db())
        .await
        .unwrap()
        .expect("default policy should exist in test setup");
    let upload_id = uuid::Uuid::new_v4().to_string();
    let now = clock.now();
    upload_session_repo::create(
        state.writer_db(),
        aster_drive_model::entities::upload_session::ActiveModel {
            id: Set(upload_id.clone()),
            user_id: Set(user.id),
            team_id: Set(None),
            frontend_client_id: Set(None),
            filename: Set("leased.bin".to_string()),
            mime_type: Set("application/octet-stream".to_string()),
            total_size: Set(2),
            chunk_size: Set(1),
            total_chunks: Set(2),
            received_count: Set(2),
            folder_id: Set(None),
            policy_id: Set(policy.id),
            placement_profile_id: Set(1),
            placement_rule_id: Set(None),
            placement_revision: Set(1),
            placement_execution_preference: Set("automatic".to_string()),
            status: Set(UploadSessionStatus::Assembling),
            session_kind: Set(UploadSessionKind::OffsetStaging),
            object_temp_key: Set(None),
            object_multipart_id: Set(None),
            provider_session_ciphertext: Set(None),
            file_id: Set(None),
            created_at: Set(now),
            expires_at: Set(now + Duration::seconds(10)),
            updated_at: Set(now),
        },
    )
    .await
    .unwrap();

    // Expired but the assembler refreshed its lease within the last minute: left alone.
    clock.advance(Duration::seconds(59));
    assert_eq!(upload::cleanup_expired(&state).await.unwrap(), 0);
    let held = upload_session_repo::find_by_id(state.writer_db(), &upload_id)
        .await
        .unwrap();
    assert_eq!(held.status, UploadSessionStatus::Assembling);

    // Past the one-minute lease deadline the sweep takes the session over.
    clock.advance(Duration::seconds(2));
    upload::cleanup_expired(&state).await.unwrap();
    if let Ok(session) = upload_session_repo::find_by_id(state.writer_db(), &upload_id).await {
        assert_eq!(session.status, UploadSessionStatus::Failed);
    }
}
