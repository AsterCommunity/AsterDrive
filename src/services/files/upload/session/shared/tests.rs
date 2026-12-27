use super::*;
use aster_drive_migration::Migrator;
use aster_drive_model::types::UploadSessionStatus;
use sea_orm::Set;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`std::time::SystemTime::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn upload_session_ids_are_standard_uuid_v7_with_current_timestamp() {
    let before = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    let upload_id =
        with_unique_upload_id(
            |candidate| async move { Ok(UniqueUuidAttempt::Accepted(candidate)) },
        )
        .await
        .unwrap();
    let after = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis();

    let parsed = uuid::Uuid::parse_str(&upload_id).unwrap();
    assert_eq!(upload_id.len(), 36);
    assert_eq!(parsed.get_version_num(), 7);
    let (seconds, nanos) = parsed.get_timestamp().unwrap().to_unix();
    let timestamp_millis = u128::from(seconds) * 1000 + u128::from(nanos) / 1_000_000;
    assert!((before..=after).contains(&timestamp_millis));
}

#[tokio::test]
async fn missing_session_during_assembly_transition_returns_status_conflict() {
    let db = completion_error_database().await;

    let error = transition_upload_session_to_assembling(
        &db,
        "concurrently-deleted-session",
        UploadSessionStatus::Uploading,
        UploadSessionStatus::Uploading,
    )
    .await
    .expect_err("a deleted session cannot acquire the assembly claim");

    assert_eq!(error.http_status(), actix_web::http::StatusCode::CONFLICT);
    assert_eq!(error.api_error_code(), ApiErrorCode::UploadStatusConflict);
    assert!(error.message().contains("expected 'uploading'"));
}

/// An in-memory database with the product schema, as the completion stage sees it.
async fn completion_error_database() -> sea_orm::DatabaseConnection {
    let db = crate::db::connect_with_metrics(
        &crate::config::DatabaseConfig {
            url: "sqlite::memory:".into(),
            pool_size: 1,
            retry_count: 0,
        },
        &aster_drive_metrics::NoopMetrics::arc(),
    )
    .await
    .expect("completion error test database should connect");
    Migrator::up(&db, None)
        .await
        .expect("completion error test migrations should run");
    db
}

/// A session with every chunk received, owned by a real user and bound to a real policy:
/// `uploading`, the state `run_upload_completion_stage` claims.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn insert_uploading_session(db: &sea_orm::DatabaseConnection) -> upload_session::Model {
    use aster_drive_model::entities::user;
    use aster_drive_model::types::{UserRole, UserStatus};
    use sea_orm::ActiveModelTrait;

    let now = chrono::Utc::now();
    let user = user::ActiveModel {
        username: Set(format!("completion-error-{}", uuid::Uuid::new_v4())),
        email: Set(format!(
            "completion-error-{}@test.invalid",
            uuid::Uuid::new_v4()
        )),
        password_hash: Set("test".to_string()),
        role: Set(UserRole::User),
        status: Set(UserStatus::Active),
        must_change_password: Set(false),
        session_version: Set(0),
        email_verified_at: Set(Some(now)),
        pending_email: Set(None),
        storage_used: Set(0),
        storage_quota: Set(0),
        policy_group_id: Set(None),
        created_at: Set(now),
        updated_at: Set(now),
        config: Set(None),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("completion error test user should insert");

    let mut policy = crate::storage::connectors::test_support::onedrive_policy(
        crate::storage::connectors::OneDriveAccountMode::Personal,
        None,
        None,
        None,
        aster_drive_storage::StoragePolicyBehaviorConfig::default(),
    );
    policy.name = format!("completion-error-{}", uuid::Uuid::new_v4());
    policy.is_default = true;
    policy.chunk_size = 4;
    let policy = crate::storage::connectors::test_support::insertable_policy(policy)
        .insert(db)
        .await
        .expect("completion error test policy should insert");

    let mut session = mock_session(12, 4, 3);
    session.id = uuid::Uuid::new_v4().to_string();
    session.user_id = user.id;
    session.policy_id = policy.id;
    session.received_count = session.total_chunks;
    let active: upload_session::ActiveModel = session.into();
    active.insert(db).await.expect("session should insert")
}

/// A session that the completion stage has claimed: `assembling`, as `run_upload_completion_stage`
/// leaves it while the publishing transaction runs.
async fn insert_assembling_session(db: &sea_orm::DatabaseConnection) -> upload_session::Model {
    let session = insert_uploading_session(db).await;
    transition_upload_session_to_assembling(
        db,
        &session.id,
        UploadSessionStatus::Uploading,
        UploadSessionStatus::Uploading,
    )
    .await
    .expect("the completion stage claims the session");
    upload_session_repo::find_by_id(db, &session.id)
        .await
        .expect("the claimed session reloads")
}

/// The error a publishing transaction reports when the answer to its `COMMIT` was lost: the
/// outcome is unknown, and the error is not retryable.
fn lost_commit_answer() -> AsterError {
    AsterError::from(aster_forge_db::DbError::CommitOutcomeUnknown(
        aster_forge_db::DriverError::new(
            aster_forge_db::DriverStage::Commit,
            sea_orm::DbErr::Custom("the connection closed while COMMIT ran".to_string()),
        ),
    ))
}

async fn session_status(db: &sea_orm::DatabaseConnection, id: &str) -> UploadSessionStatus {
    upload_session_repo::find_by_id(db, id)
        .await
        .expect("the session reloads")
        .status
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn a_second_completion_after_a_lost_commit_answer_returns_the_published_file() {
    use sea_orm::{EntityTrait, PaginatorTrait};

    let state = crate::runtime::tasks::test_support::setup_primary_state().await;
    let db = state.writer_db();
    let session = insert_uploading_session(db).await;

    // The publishing transaction commits the file, its quota charge and the `completed` session,
    // and only the answer to its `COMMIT` is lost: the stage sees the unknown outcome.
    let error = run_upload_completion_stage(
        db,
        &session,
        UploadSessionStatus::Uploading,
        "test completion committed",
        async {
            crate::services::workspace::storage::finalize_upload_session_file(
                &state,
                crate::services::workspace::storage::FinalizeUploadSessionFileParams {
                    session: &session,
                    file_hash: "completion-error-blob",
                    size: session.total_size,
                    policy_id: session.policy_id,
                    storage_path: "completion-error/blob",
                    now: chrono::Utc::now(),
                    actor_username: None,
                },
            )
            .await
            .expect("the publishing transaction commits");
            Err::<file::Model, _>(lost_commit_answer())
        },
    )
    .await
    .expect_err("the stage reports the unknown outcome");
    assert!(error.database_commit_outcome_uncertain(), "{error}");
    let file_id = upload_session_repo::find_by_id(db, &session.id)
        .await
        .expect("the session reloads")
        .file_id
        .expect("the committed completion recorded its file");
    let files_before = file::Entity::find().count(db).await.expect("files count");
    let used_before = crate::db::repository::user_repo::find_by_id(db, state.account_store(), session.user_id)
        .await
        .expect("the user reloads")
        .storage_used;
    assert_eq!(used_before, session.total_size);

    // The client did not see the answer and asks to complete the same upload again. A `failed`
    // session would be refused here with `UploadPreviousFailure`, and the client would upload the
    // same content a second time.
    let replayed =
        crate::services::files::upload::complete_upload(&state, &session.id, session.user_id, None)
            .await
            .expect("the second request replays the published file");

    assert_eq!(replayed.id, file_id);
    assert_eq!(
        file::Entity::find().count(db).await.expect("files count"),
        files_before
    );
    assert_eq!(
        crate::db::repository::user_repo::find_by_id(db, state.account_store(), session.user_id)
            .await
            .expect("the user reloads")
            .storage_used,
        used_before
    );
    assert_eq!(
        session_status(db, &session.id).await,
        UploadSessionStatus::Completed
    );
}

#[tokio::test]
async fn a_lost_commit_answer_after_the_completion_rolled_back_fails_the_session() {
    let db = completion_error_database().await;
    let session = insert_uploading_session(&db).await;

    let result = run_upload_completion_stage(
        &db,
        &session,
        UploadSessionStatus::Uploading,
        "test completion rolled back",
        async { Err::<file::Model, _>(lost_commit_answer()) },
    )
    .await;

    assert!(
        result
            .expect_err("the stage reports the unknown outcome")
            .database_commit_outcome_uncertain()
    );
    assert_eq!(
        session_status(&db, &session.id).await,
        UploadSessionStatus::Failed
    );
}

#[tokio::test]
async fn a_completion_error_keeps_a_session_that_left_assembling() {
    let db = completion_error_database().await;
    let session = insert_assembling_session(&db).await;
    assert!(
        upload_session_repo::try_transition_status(
            &db,
            &session.id,
            UploadSessionStatus::Assembling,
            UploadSessionStatus::Completed,
        )
        .await
        .expect("the session completes")
    );

    handle_completion_error(
        &db,
        &session.id,
        UploadSessionStatus::Uploading,
        &AsterError::internal_error("storage failed after the session completed"),
    )
    .await;

    assert_eq!(
        session_status(&db, &session.id).await,
        UploadSessionStatus::Completed
    );
}

#[tokio::test]
async fn a_terminal_completion_error_fails_an_assembling_session() {
    let db = completion_error_database().await;
    let session = insert_assembling_session(&db).await;

    handle_completion_error(
        &db,
        &session.id,
        UploadSessionStatus::Uploading,
        &AsterError::internal_error("storage failed"),
    )
    .await;

    assert_eq!(
        session_status(&db, &session.id).await,
        UploadSessionStatus::Failed
    );
}

#[tokio::test]
async fn upload_session_uuid_v7_generation_retries_collisions() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let candidates = Arc::new(Mutex::new(Vec::new()));
    let upload_id = with_unique_upload_id({
        let attempts = Arc::clone(&attempts);
        let candidates = Arc::clone(&candidates);
        move |candidate| {
            let attempts = Arc::clone(&attempts);
            let candidates = Arc::clone(&candidates);
            async move {
                candidates.lock().unwrap().push(candidate.clone());
                if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                    Ok(UniqueUuidAttempt::Collision)
                } else {
                    Ok(UniqueUuidAttempt::Accepted(candidate))
                }
            }
        }
    })
    .await
    .unwrap();

    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    let candidates = candidates.lock().unwrap();
    assert_eq!(candidates.len(), 2);
    assert_eq!(upload_id, candidates[1]);
    assert!(candidates.iter().all(|candidate| {
        uuid::Uuid::parse_str(candidate).is_ok_and(|parsed| parsed.get_version_num() == 7)
    }));
}

struct NotFoundAbortMultipart {
    abort_calls: AtomicUsize,
}

#[async_trait::async_trait]
impl MultipartStorageDriver for NotFoundAbortMultipart {
    async fn create_multipart_upload(&self, _path: &str) -> aster_drive_storage::Result<String> {
        panic!("not used")
    }

    async fn presigned_upload_part_request(
        &self,
        _path: &str,
        _upload_id: &str,
        _part_number: i32,
        _expires: std::time::Duration,
    ) -> aster_drive_storage::Result<aster_drive_storage::PresignedUploadRequest> {
        panic!("not used")
    }

    async fn complete_multipart_upload(
        &self,
        _path: &str,
        _upload_id: &str,
        _parts: Vec<(i32, String)>,
    ) -> aster_drive_storage::Result<()> {
        panic!("not used")
    }

    async fn upload_multipart_part(
        &self,
        _path: &str,
        _upload_id: &str,
        _part_number: i32,
        _data: &[u8],
    ) -> aster_drive_storage::Result<String> {
        panic!("not used")
    }

    async fn abort_multipart_upload(
        &self,
        _path: &str,
        _upload_id: &str,
    ) -> aster_drive_storage::Result<()> {
        self.abort_calls.fetch_add(1, Ordering::SeqCst);
        Err(aster_drive_storage::StorageError::new(
            StorageErrorKind::NotFound,
            "S3 abort_multipart_upload failed: NoSuchUpload",
        ))
    }

    async fn list_uploaded_part_details(
        &self,
        _path: &str,
        _upload_id: &str,
    ) -> aster_drive_storage::Result<Vec<aster_drive_storage::traits::UploadedMultipartPart>> {
        panic!("not used")
    }
}

/// Build an upload-session fixture with required placement bindings and the state under test.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
fn mock_session(total_size: i64, chunk_size: i64, total_chunks: i32) -> upload_session::Model {
    upload_session::Model {
        id: "test-session".to_string(),
        user_id: 1,
        team_id: None,
        frontend_client_id: None,
        filename: "test.bin".to_string(),
        mime_type: "application/octet-stream".to_string(),
        total_size,
        chunk_size,
        total_chunks,
        received_count: 0,
        folder_id: None,
        policy_id: 1,
        placement_profile_id: 1,
        placement_rule_id: None,
        placement_revision: 1,
        placement_execution_preference: "automatic".to_string(),
        status: UploadSessionStatus::Uploading,
        session_kind: aster_drive_model::types::UploadSessionKind::OffsetStaging,
        object_temp_key: None,
        object_multipart_id: None,
        provider_session_ciphertext: None,
        file_id: None,
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
        expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
    }
}

#[test]
fn expected_chunk_size_non_final() {
    // 5 chunks, 1MB each, total 5MB
    let session = mock_session(5_242_880, 1_048_576, 5);
    let size = expected_chunk_size_for_upload(&session, 0).unwrap();
    assert_eq!(size, 1_048_576);
    let size = expected_chunk_size_for_upload(&session, 3).unwrap();
    assert_eq!(size, 1_048_576);
}

#[test]
fn expected_chunk_size_final() {
    // 5 chunks, 1MB each, total 5MB-1 (non-even division)
    let total = 1_048_576 * 4 + 500_000;
    let session = mock_session(total, 1_048_576, 5);
    let size = expected_chunk_size_for_upload(&session, 4).unwrap();
    assert_eq!(size, 500_000);
}

#[test]
fn expected_chunk_size_invalid_metadata() {
    let session = mock_session(100, 0, 10); // chunk_size = 0
    let err = expected_chunk_size_for_upload(&session, 0).unwrap_err();
    assert_eq!(err.code(), "E056"); // ChunkUploadFailed
    assert_eq!(
        err.api_error_code_override(),
        Some(ApiErrorCode::UploadChunkSessionInvalid)
    );
}

#[test]
fn expected_chunk_size_final_negative() {
    // total_size < preceding (corrupted session)
    let session = mock_session(1_000_000, 1_048_576, 2); // 2 chunks, but total < 1 chunk
    let err = expected_chunk_size_for_upload(&session, 1).unwrap_err();
    assert_eq!(err.code(), "E056");
    assert_eq!(
        err.api_error_code_override(),
        Some(ApiErrorCode::UploadChunkSessionInvalid)
    );
}

#[test]
fn upload_session_chunk_unavailable_error_matrix() {
    use UploadSessionStatus::*;

    let mut session = mock_session(100, 10, 10);

    session.status = Failed;
    let e = upload_session_chunk_unavailable_error(&session);
    assert_eq!(e.code(), "E055"); // UploadSessionExpired

    session.status = Assembling;
    let e = upload_session_chunk_unavailable_error(&session);
    assert_eq!(e.code(), "E055");

    session.status = Completed;
    let e = upload_session_chunk_unavailable_error(&session);
    assert_eq!(e.code(), "E055");

    session.status = Presigned;
    let e = upload_session_chunk_unavailable_error(&session);
    assert_eq!(e.code(), "E005"); // ValidationError
    assert_eq!(
        e.api_error_code_override(),
        Some(ApiErrorCode::UploadChunkTransportMismatch)
    );

    session.status = Uploading;
    let e = upload_session_chunk_unavailable_error(&session);
    assert_eq!(e.code(), "E054"); // UploadSessionNotFound
}

#[test]
fn upload_session_status_label_mapping() {
    use UploadSessionStatus::*;
    assert_eq!(upload_session_status_label(Uploading), "uploading");
    assert_eq!(upload_session_status_label(Assembling), "assembling");
    assert_eq!(upload_session_status_label(Completed), "completed");
    assert_eq!(upload_session_status_label(Failed), "failed");
    assert_eq!(upload_session_status_label(Presigned), "presigned");
}

#[test]
fn classify_upload_storage_error_marks_transient_remote_failures_retryable() {
    let error = AsterError::storage_driver_error(
        "remote storage request failed: error sending request for url (http://127.0.0.1:9)",
    );
    assert_eq!(
        classify_upload_storage_error(&error),
        UploadStorageErrorClass::Retryable
    );
}

#[test]
fn classify_upload_storage_error_marks_remote_auth_failures_as_intervention() {
    let error = AsterError::storage_driver_error(
        "remote node authentication failed: delete remote storage object: denied",
    );
    assert_eq!(
        classify_upload_storage_error(&error),
        UploadStorageErrorClass::RequiresIntervention
    );
}

#[test]
fn classify_upload_storage_error_marks_precondition_failures_as_intervention() {
    let error = AsterError::precondition_failed("remote node #1 is disabled");
    assert_eq!(
        classify_upload_storage_error(&error),
        UploadStorageErrorClass::RequiresIntervention
    );
}

#[test]
fn classify_upload_storage_error_marks_not_found_errors() {
    let error = AsterError::storage_driver_error("S3 abort_multipart_upload failed: NoSuchUpload");
    assert_eq!(
        classify_upload_storage_error(&error),
        UploadStorageErrorClass::NotFound
    );
}

#[tokio::test]
async fn abort_created_multipart_upload_treats_not_found_as_success() {
    let multipart = NotFoundAbortMultipart {
        abort_calls: AtomicUsize::new(0),
    };

    abort_created_multipart_upload_after_init_error(
        &multipart,
        "tmp/upload",
        "multipart-1",
        "upload-1",
        "test cleanup",
    )
    .await
    .expect("not found multipart abort should be treated as already cleaned up");

    assert_eq!(multipart.abort_calls.load(Ordering::SeqCst), 1);
}
