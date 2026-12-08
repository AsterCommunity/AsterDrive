//! Decisions read the clock after the locks they wait for: each test pauses an operation before
//! its locks with a pause point, moves a `ManualClock` across a boundary and releases it.

use crate::common;
use aster_drive::db::repository::{folder_repo, policy_repo, upload_session_repo};
use aster_drive::services::files::{folder, lock, upload};
use aster_drive_model::types::{EntityType, LockDepth, UploadSessionKind, UploadSessionStatus};
use aster_forge_db::interleave::Scenario;
use aster_forge_utils::time::{ManualClock, SystemClock, TimeSource as _};
use chrono::Duration;
use std::sync::Arc;

async fn clocked_state() -> (ManualClock, aster_drive::runtime::PrimaryAppState) {
    let clock = ManualClock::new(SystemClock.now());
    let state = common::setup_with_clock(Arc::new(clock.clone())).await;
    (clock, state)
}

#[tokio::test]
async fn lock_that_expires_while_the_check_waits_for_the_namespace_counts_as_expired() {
    let (clock, state) = clocked_state().await;
    let user = common::create_test_account(&state, "waitlock", "waitlock@example.com", "pass1234")
        .await
        .unwrap();
    let created = folder::create(&state, user.id, "Waited", None)
        .await
        .unwrap();
    lock::lock(
        &state,
        EntityType::Folder,
        created.id,
        Some(user.id),
        None,
        Some(Duration::seconds(60)),
    )
    .await
    .unwrap();
    let target = folder_repo::find_by_id(state.writer_db(), created.id)
        .await
        .unwrap();

    // Control: one second before expiry the lock blocks the mutation.
    clock.advance(Duration::seconds(59));
    assert!(matches!(
        lock::enforce_folder_mutation(
            state.writer_db(),
            &target,
            LockDepth::Resource,
            &lock::SubmittedLockCredentials::none(),
            &state.forge_stores.clock,
        )
        .await,
        Err(aster_drive::errors::AsterError::ResourceLocked(_))
    ));

    // The check stops before the namespace lock, the lock expires while it waits, and the
    // check's decision time must be read after it gets the lock.
    let scenario = Scenario::new();
    let before_lock = scenario
        .arm("lock_enforcement.before_namespace_lock")
        .unwrap();
    let check = scenario.spawn("check", {
        let db = state.writer_db().clone();
        let forge_clock = state.forge_stores.clock.clone();
        async move {
            lock::enforce_folder_mutation(
                &db,
                &target,
                LockDepth::Resource,
                &lock::SubmittedLockCredentials::none(),
                &forge_clock,
            )
            .await
        }
    });
    let paused = before_lock.reached().await.unwrap();
    clock.advance(Duration::seconds(2));
    paused.release();
    check
        .join()
        .await
        .unwrap()
        .expect("a lock that expired during the wait must not block the mutation");
}

#[tokio::test]
async fn stale_assembly_failure_and_grace_start_when_the_sweep_transitions_it() {
    use sea_orm::Set;

    let (clock, state) = clocked_state().await;
    let user =
        common::create_test_account(&state, "waitsweep", "waitsweep@example.com", "pass1234")
            .await
            .unwrap();
    let policy = policy_repo::find_default(state.writer_db())
        .await
        .unwrap()
        .expect("default policy should exist in test setup");
    let upload_id = uuid::Uuid::new_v4().to_string();
    let created_at = clock.now();
    upload_session_repo::create(
        state.writer_db(),
        aster_drive_model::entities::upload_session::ActiveModel {
            id: Set(upload_id.clone()),
            user_id: Set(user.id),
            team_id: Set(None),
            frontend_client_id: Set(None),
            filename: Set("stale.bin".to_string()),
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
            created_at: Set(created_at),
            expires_at: Set(created_at + Duration::seconds(10)),
            updated_at: Set(created_at),
        },
    )
    .await
    .unwrap();
    clock.advance(Duration::seconds(61));

    let scenario = Scenario::new();
    let before = scenario
        .arm("upload_sweep.before_stale_assembly_transition")
        .unwrap();
    let after = scenario
        .arm("upload_sweep.after_stale_assembly_transition")
        .unwrap();
    let sweep = scenario.spawn("sweep", {
        let state = state.clone();
        async move { upload::cleanup_expired(&state).await }
    });
    let waiting = before.reached().await.unwrap();
    clock.advance(Duration::seconds(30));
    let transitioned_at = clock.now();
    waiting.release();
    let transitioned = after.reached().await.unwrap();
    let failed = upload_session_repo::find_by_id(state.writer_db(), &upload_id)
        .await
        .unwrap();
    assert_eq!(failed.status, UploadSessionStatus::Failed);
    assert_eq!(failed.updated_at, transitioned_at);
    // The deferred cleanup grace (15 seconds) starts at the transition, not at the sweep's start.
    assert_eq!(failed.expires_at, transitioned_at + Duration::seconds(15));
    transitioned.release();
    sweep.join().await.unwrap().unwrap();
}
