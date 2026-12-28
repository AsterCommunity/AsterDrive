//! #922: what happens to a session the repair restored. Each test completes a
//! relay multipart upload on rustfs, whose published blob uses the session's
//! temp key as its `storage_path`, rewrites the session to `failed` the way
//! #897 did, and then runs the repair migration again.
#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]
use crate::common;

use aster_drive::db::repository::{file_repo, policy_repo, upload_session_repo};
use aster_drive::services::files::upload;
use aster_drive::services::storage_policy::policy;
use aster_drive_model::types::{UploadSessionKind, UploadSessionStatus};
use chrono::{Duration, Utc};
use sea_orm::{ActiveModelTrait, IntoActiveModel, Set};

const PART: usize = 5_242_880;

// Completion is called directly rather than through an HTTP handler, which
// actix boxes. Inlined into the test future, the completion future overflows
// the 2 MiB test thread stack in debug builds, so these calls are boxed.

struct Fixture {
    state: aster_drive::runtime::PrimaryAppState,
    // Keeps the container alive for the test.
    _rustfs: common::RustfsBucket,
}

/// rustfs as the default storage policy group, so personal and team uploads
/// both use relay multipart on S3.
async fn fixture(bucket: &str) -> Fixture {
    let rustfs = common::start_rustfs_bucket(bucket).await;
    let state = common::setup().await;
    let s3 = common::create_s3_policy_at(
        &state,
        "Repair S3",
        &rustfs.endpoint,
        &rustfs.bucket,
        1_048_576,
    )
    .await;
    policy::create_group(
        &state,
        policy::CreateStoragePolicyGroupInput {
            name: "Repair S3 group".to_string(),
            description: None,
            is_enabled: true,
            is_default: true,
            admission: None,
            execution_preference: None,
            rules: Some(vec![policy::StoragePlacementRuleInput {
                name: "S3".to_string(),
                description: None,
                priority: 1,
                is_enabled: true,
                matcher: Default::default(),
                selection_mode: Default::default(),
                unavailable_behavior: Default::default(),
                targets: vec![policy::StoragePlacementTargetInput {
                    policy_id: s3.id,
                    weight: 100,
                    accepting_new_writes: true,
                    stable_order: 1,
                }],
            }]),
        },
    )
    .await
    .unwrap();
    Fixture {
        state,
        _rustfs: rustfs,
    }
}

enum Scope {
    Personal,
    Team(i64),
}

/// Publishes a two-part relay multipart upload, then rewrites its session the
/// way #897 did: `failed`, with the published `file_id` and temp key kept.
async fn publish_then_mark_failed(
    state: &aster_drive::runtime::PrimaryAppState,
    scope: &Scope,
    user_id: i64,
    name: &str,
    expires_at: chrono::DateTime<Utc>,
) -> (String, i64) {
    let mut data = vec![b'R'; PART];
    data.extend_from_slice(name.as_bytes());
    let size = i64::try_from(data.len()).unwrap();
    let (first, second) = data.split_at(PART);
    let (upload_id, file) = match scope {
        Scope::Personal => {
            let init = upload::init_upload(state, user_id, name, size, None, None)
                .await
                .unwrap();
            let upload_id = init.upload_id.unwrap();
            upload::upload_chunk(state, &upload_id, 0, user_id, first)
                .await
                .unwrap();
            upload::upload_chunk(state, &upload_id, 1, user_id, second)
                .await
                .unwrap();
            let file = Box::pin(upload::complete_upload(state, &upload_id, user_id, None))
                .await
                .unwrap();
            (upload_id, file)
        }
        Scope::Team(team_id) => {
            let init =
                upload::init_upload_for_team(state, *team_id, user_id, name, size, None, None)
                    .await
                    .unwrap();
            let upload_id = init.upload_id.unwrap();
            upload::upload_chunk_for_team(state, *team_id, &upload_id, 0, user_id, first)
                .await
                .unwrap();
            upload::upload_chunk_for_team(state, *team_id, &upload_id, 1, user_id, second)
                .await
                .unwrap();
            let file = Box::pin(upload::complete_upload_for_team(
                state, *team_id, &upload_id, user_id, None,
            ))
            .await
            .unwrap();
            (upload_id, file)
        }
    };
    let session = upload_session_repo::find_by_id(state.writer_db(), &upload_id)
        .await
        .unwrap();
    let blob = file_repo::find_blob_by_id(state.writer_db(), file.blob_id)
        .await
        .unwrap();
    assert_eq!(
        session.session_kind,
        UploadSessionKind::ProviderRelayMultipart
    );
    assert_eq!(
        session.object_temp_key, blob.storage_path,
        "the published blob uses the session temp key (#916)"
    );
    let mut active = session.into_active_model();
    active.status = Set(UploadSessionStatus::Failed);
    active.expires_at = Set(expires_at);
    active.update(state.writer_db()).await.unwrap();
    (upload_id, file.id)
}

async fn blob_object_exists(state: &aster_drive::runtime::PrimaryAppState, file_id: i64) -> bool {
    let file = file_repo::find_by_id(state.writer_db(), file_id)
        .await
        .unwrap();
    let blob = file_repo::find_blob_by_id(state.writer_db(), file.blob_id)
        .await
        .unwrap();
    let policy = policy_repo::find_by_id(state.writer_db(), blob.policy_id)
        .await
        .unwrap();
    state
        .driver_registry
        .get_driver(&policy)
        .unwrap()
        .exists(blob.storage_path.as_deref().unwrap())
        .await
        .unwrap()
}

async fn session_status(
    state: &aster_drive::runtime::PrimaryAppState,
    upload_id: &str,
) -> Option<UploadSessionStatus> {
    upload_session_repo::find_by_id(state.writer_db(), upload_id)
        .await
        .ok()
        .map(|session| session.status)
}

/// A repaired session replays its file, and neither a cancel, the expired
/// sweep, the completed-session sweep nor deleting the uploader's account
/// deletes its object.
#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn repaired_sessions_replay_their_file_and_keep_their_objects() {
    let Fixture { state, _rustfs } = fixture("repair-cleanup-paths").await;
    let owner = common::create_test_account(&state, "repairowner", "owner@test.com", "pass1234")
        .await
        .unwrap();
    let member = common::create_test_account(&state, "repairmember", "member@test.com", "pass1234")
        .await
        .unwrap();
    let team = aster_drive::services::workspace::team::create_team(
        &state,
        owner.id,
        aster_drive::services::workspace::team::CreateTeamInput {
            name: "Repair team".to_string(),
            description: None,
        },
    )
    .await
    .unwrap();
    aster_drive::services::workspace::team::add_member(
        &state,
        team.id,
        owner.id,
        aster_drive::services::workspace::team::AddTeamMemberInput {
            user_id: Some(member.id),
            identifier: None,
            role: aster_drive_model::types::TeamMemberRole::Member,
        },
    )
    .await
    .unwrap();
    let scope = Scope::Team(team.id);
    let now = Utc::now();
    let (expired_id, expired_file) = publish_then_mark_failed(
        &state,
        &scope,
        member.id,
        "expired.bin",
        now - Duration::hours(1),
    )
    .await;
    let (live_id, live_file) = publish_then_mark_failed(
        &state,
        &scope,
        member.id,
        "live.bin",
        now + Duration::hours(1),
    )
    .await;

    common::rerun_migration(state.writer_db(), common::UPLOAD_SESSION_REPAIR_MIGRATION).await;

    // The unexpired session first: without the repair it answers
    // `upload.previous_failure`, the error #897 left clients with.
    for (upload_id, file_id) in [(&live_id, live_file), (&expired_id, expired_file)] {
        let replayed = Box::pin(upload::complete_upload_for_team(
            &state, team.id, upload_id, member.id, None,
        ))
        .await
        .expect("a repaired session replays its file");
        assert_eq!(replayed.id, file_id);
        upload::cancel_upload_for_team(&state, team.id, upload_id, member.id)
            .await
            .unwrap();
        assert_eq!(
            session_status(&state, upload_id).await,
            Some(UploadSessionStatus::Completed)
        );
    }
    upload::cleanup_expired(&state).await.unwrap();
    assert_eq!(
        session_status(&state, &expired_id).await,
        Some(UploadSessionStatus::Completed),
        "the expired sweep skips completed sessions"
    );
    aster_drive::services::ops::maintenance::cleanup_expired_completed_upload_sessions(&state)
        .await
        .unwrap();
    assert_eq!(session_status(&state, &expired_id).await, None);
    aster_drive::services::user::account::force_delete(&state, member.id)
        .await
        .unwrap();
    common::drain_tasks(&state).await;
    assert_eq!(session_status(&state, &live_id).await, None);

    assert!(blob_object_exists(&state, expired_file).await);
    assert!(blob_object_exists(&state, live_file).await);
}

/// The user deleted the published file while its session was failed, and a
/// copy still shares the blob: the replay reports the missing file, and the
/// completed-session sweep keeps the object the copy uses.
#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn repaired_session_of_a_deleted_file_keeps_the_object_a_copy_shares() {
    let Fixture { state, _rustfs } = fixture("repair-deleted-file").await;
    let user = common::create_test_account(&state, "repairdeleted", "deleted@test.com", "pass1234")
        .await
        .unwrap();
    let (upload_id, file_id) = publish_then_mark_failed(
        &state,
        &Scope::Personal,
        user.id,
        "deleted.bin",
        Utc::now() - Duration::hours(1),
    )
    .await;
    let copy = aster_drive::services::files::file::copy_file(&state, file_id, user.id, None)
        .await
        .unwrap();
    aster_drive::services::files::file::delete(&state, file_id, user.id)
        .await
        .unwrap();
    aster_drive::services::files::trash::purge_file(&state, file_id, user.id)
        .await
        .unwrap();

    common::rerun_migration(state.writer_db(), common::UPLOAD_SESSION_REPAIR_MIGRATION).await;

    assert_eq!(
        session_status(&state, &upload_id).await,
        Some(UploadSessionStatus::Completed)
    );
    let replay = Box::pin(upload::complete_upload(&state, &upload_id, user.id, None)).await;
    assert!(
        matches!(
            replay,
            Err(aster_drive::errors::AsterError::FileNotFound(_))
        ),
        "a repaired session whose file was deleted answers file_not_found: {replay:?}"
    );
    aster_drive::services::ops::maintenance::cleanup_expired_completed_upload_sessions(&state)
        .await
        .unwrap();
    assert_eq!(session_status(&state, &upload_id).await, None);
    assert!(blob_object_exists(&state, copy.id).await);
}

/// The object was already deleted before the upgrade: the repair still
/// restores the row, and the storage audit behind `doctor --deep` reports the
/// blob under `tracked_blob_objects`.
#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn repaired_session_whose_object_is_gone_is_reported_by_the_storage_audit() {
    let Fixture { state, _rustfs } = fixture("repair-object-gone").await;
    let user = common::create_test_account(&state, "repairgone", "gone@test.com", "pass1234")
        .await
        .unwrap();
    let (upload_id, file_id) = publish_then_mark_failed(
        &state,
        &Scope::Personal,
        user.id,
        "gone.bin",
        Utc::now() + Duration::hours(1),
    )
    .await;
    let file = file_repo::find_by_id(state.writer_db(), file_id)
        .await
        .unwrap();
    let blob = file_repo::find_blob_by_id(state.writer_db(), file.blob_id)
        .await
        .unwrap();
    let blob_policy = policy_repo::find_by_id(state.writer_db(), blob.policy_id)
        .await
        .unwrap();
    state
        .driver_registry
        .get_driver(&blob_policy)
        .unwrap()
        .delete(blob.storage_path.as_deref().unwrap())
        .await
        .unwrap();

    common::rerun_migration(state.writer_db(), common::UPLOAD_SESSION_REPAIR_MIGRATION).await;

    assert_eq!(
        session_status(&state, &upload_id).await,
        Some(UploadSessionStatus::Completed)
    );
    let audit = aster_drive::services::ops::integrity::audit_storage_objects(
        state.writer_db(),
        state.driver_registry.as_ref(),
        Some(blob_policy.id),
        aster_drive::config::operations::thumbnail_max_dimension(state.runtime_config()),
        aster_drive::config::operations::image_preview_max_dimension(state.runtime_config()),
    )
    .await
    .unwrap();
    assert!(
        audit
            .missing_blob_objects
            .iter()
            .any(|issue| issue.blob_id == Some(blob.id)),
        "the lost object is reported under tracked_blob_objects: {audit:?}"
    );
}
