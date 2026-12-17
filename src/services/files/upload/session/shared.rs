//! 上传服务子模块：`shared`。

use chrono::Utc;
use sea_orm::ConnectionTrait;
use std::future::Future;
use std::time::Instant;

use crate::api::api_error_code::ApiErrorCode;
use crate::db::repository::{file_repo, upload_session_repo};
use crate::errors::{
    AsterError, Result, chunk_upload_error_with_code, upload_assembly_error_with_code,
    validation_error_with_code,
};
use crate::runtime::SharedRuntimeState;
use aster_drive_model::entities::{file, upload_session};
use aster_drive_model::types::UploadSessionStatus;
use aster_drive_storage::MultipartStorageDriver;
use aster_drive_storage::StorageErrorKind;
use aster_forge_utils::id;
use aster_forge_utils::paths;

const INIT_MULTIPART_ABORT_MAX_ATTEMPTS: u32 = 3;
const INIT_MULTIPART_ABORT_INITIAL_BACKOFF_MS: u64 = 50;

pub(crate) use id::UniqueUuidAttempt;

pub(crate) async fn with_unique_upload_id<F, Fut, T>(mut try_upload_id: F) -> Result<T>
where
    F: FnMut(String) -> Fut,
    Fut: Future<Output = Result<UniqueUuidAttempt<T>>>,
{
    for attempt in 1..=id::UNIQUE_UUID_MAX_ATTEMPTS {
        let candidate = uuid::Uuid::now_v7().to_string();
        match try_upload_id(candidate.clone()).await? {
            UniqueUuidAttempt::Accepted(value) => return Ok(value),
            UniqueUuidAttempt::Collision => {
                tracing::warn!(
                    attempt,
                    upload_id = %candidate,
                    "upload session UUIDv7 collision, retrying"
                );
            }
        }
    }

    Err(AsterError::database_operation(format!(
        "failed to create unique upload session UUIDv7 after {} attempts",
        id::UNIQUE_UUID_MAX_ATTEMPTS
    )))
}

pub(crate) async fn delete_upload_session_record_after_init_error<C: ConnectionTrait>(
    db: &C,
    upload_id: &str,
    context: &str,
) {
    if let Err(error) = upload_session_repo::delete(db, upload_id).await {
        tracing::warn!(
            upload_id,
            "failed to delete upload session after {context}: {error}"
        );
    }
}

pub(crate) async fn abort_created_multipart_upload_after_init_error(
    multipart: &dyn MultipartStorageDriver,
    temp_key: &str,
    multipart_id: &str,
    upload_id: &str,
    context: &str,
) -> Result<()> {
    let mut last_error = None;
    for attempt in 1..=INIT_MULTIPART_ABORT_MAX_ATTEMPTS {
        match multipart
            .abort_multipart_upload(temp_key, multipart_id)
            .await
        {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == StorageErrorKind::NotFound => {
                return Ok(());
            }
            Err(error) => {
                if attempt == INIT_MULTIPART_ABORT_MAX_ATTEMPTS {
                    last_error = Some(error);
                    break;
                }
                let backoff_ms = INIT_MULTIPART_ABORT_INITIAL_BACKOFF_MS * (1_u64 << (attempt - 1));
                tracing::warn!(
                    upload_id,
                    temp_key,
                    multipart_id,
                    attempt,
                    max_attempts = INIT_MULTIPART_ABORT_MAX_ATTEMPTS,
                    backoff_ms,
                    "failed to abort multipart upload after {context}, retrying: {error}"
                );
                tokio::time::sleep(std::time::Duration::from_millis(backoff_ms)).await;
            }
        }
    }

    let error = last_error.unwrap_or_else(|| {
        aster_drive_storage::storage_driver_error(
            StorageErrorKind::Unknown,
            "multipart abort failed without an error",
        )
    });
    tracing::warn!(
        upload_id,
        temp_key,
        multipart_id,
        max_attempts = INIT_MULTIPART_ABORT_MAX_ATTEMPTS,
        "failed to abort multipart upload after {context}: {error}"
    );
    Err(error.into())
}

pub(crate) fn upload_session_chunk_unavailable_error(
    session: &upload_session::Model,
) -> AsterError {
    match session.status {
        UploadSessionStatus::Failed => {
            AsterError::upload_session_expired("session was canceled or failed")
        }
        UploadSessionStatus::Assembling => {
            AsterError::upload_session_expired("session is assembling and no longer accepts chunks")
        }
        UploadSessionStatus::Completed => {
            AsterError::upload_session_expired("session already completed")
        }
        UploadSessionStatus::Presigned => validation_error_with_code(
            ApiErrorCode::UploadChunkTransportMismatch,
            "session does not accept relay chunk uploads",
        ),
        UploadSessionStatus::Uploading => {
            AsterError::upload_session_not_found(format!("session {}", session.id))
        }
    }
}

pub(crate) fn expected_chunk_size_for_upload(
    session: &upload_session::Model,
    chunk_number: i32,
) -> Result<i64> {
    if session.total_chunks <= 0 || session.chunk_size <= 0 {
        return Err(chunk_upload_error_with_code(
            ApiErrorCode::UploadChunkSessionInvalid,
            format!(
                "invalid upload session chunk metadata: total_chunks={}, chunk_size={}",
                session.total_chunks, session.chunk_size
            ),
        ));
    }

    if chunk_number < session.total_chunks - 1 {
        return Ok(session.chunk_size);
    }

    let preceding = session.chunk_size * i64::from(session.total_chunks - 1);
    let expected = session.total_size - preceding;
    if expected <= 0 {
        return Err(chunk_upload_error_with_code(
            ApiErrorCode::UploadChunkSessionInvalid,
            format!(
                "invalid final chunk size for upload {}: total_size={}, preceding={preceding}",
                session.id, session.total_size
            ),
        ));
    }
    Ok(expected)
}

pub(crate) fn upload_session_status_label(status: UploadSessionStatus) -> &'static str {
    match status {
        UploadSessionStatus::Uploading => "uploading",
        UploadSessionStatus::Assembling => "assembling",
        UploadSessionStatus::Completed => "completed",
        UploadSessionStatus::Failed => "failed",
        UploadSessionStatus::Presigned => "presigned",
    }
}

pub(crate) async fn transition_upload_session_to_assembling<C: ConnectionTrait>(
    db: &C,
    upload_id: &str,
    actual_status: UploadSessionStatus,
    expected_status: UploadSessionStatus,
) -> Result<()> {
    let now = Utc::now();
    let transitioned = upload_session_repo::try_transition_status_before_expiry(
        db,
        upload_id,
        expected_status,
        UploadSessionStatus::Assembling,
        now,
    )
    .await?;
    if !transitioned {
        if let Ok(session) = upload_session_repo::find_by_id(db, upload_id).await {
            if session.status == expected_status && session.expires_at <= now {
                return Err(AsterError::upload_session_expired("session expired"));
            }
            return Err(super::super::upload_status_conflict(
                session.status,
                expected_status,
            ));
        }
        return Err(super::super::upload_status_conflict(
            actual_status,
            expected_status,
        ));
    }
    Ok(())
}

pub(crate) async fn run_upload_completion_stage<C, Fut>(
    db: &C,
    session: &upload_session::Model,
    expected_status: UploadSessionStatus,
    success_log_message: &'static str,
    completion_future: Fut,
) -> Result<file::Model>
where
    C: ConnectionTrait,
    Fut: Future<Output = Result<file::Model>>,
{
    let upload_id = session.id.as_str();
    let stage_started_at = Instant::now();
    let transition_started_at = Instant::now();
    transition_upload_session_to_assembling(db, upload_id, session.status, expected_status).await?;
    let transition_elapsed_ms = transition_started_at.elapsed().as_millis();

    let completion_started_at = Instant::now();
    match completion_future.await {
        Ok(file) => {
            let completion_elapsed_ms = completion_started_at.elapsed().as_millis();
            let total_elapsed_ms = stage_started_at.elapsed().as_millis();
            tracing::debug!(
                upload_id,
                file_id = file.id,
                blob_id = file.blob_id,
                size = file.size,
                transition_elapsed_ms,
                completion_elapsed_ms,
                total_elapsed_ms,
                "{}",
                success_log_message
            );
            Ok(file)
        }
        Err(error) => {
            let completion_elapsed_ms = completion_started_at.elapsed().as_millis();
            handle_completion_error(db, upload_id, expected_status, &error).await;
            tracing::debug!(
                upload_id,
                expected_status = ?expected_status,
                transition_elapsed_ms,
                completion_elapsed_ms,
                total_elapsed_ms = stage_started_at.elapsed().as_millis(),
                error_code = error.code(),
                "upload completion stage failed"
            );
            Err(error)
        }
    }
}

pub(crate) async fn cleanup_upload_temp_dir(state: &impl SharedRuntimeState, upload_id: &str) {
    let temp_dir = paths::upload_temp_dir(&state.config().server.upload_temp_dir, upload_id);
    aster_forge_utils::fs::cleanup_temp_dir(&temp_dir).await;
}

/// 根据 session 查找已完成的文件（幂等重试用）
pub(crate) async fn find_file_by_session<C: ConnectionTrait>(
    db: &C,
    session: &upload_session::Model,
) -> Result<file::Model> {
    let file_id = session.file_id.ok_or_else(|| {
        upload_assembly_error_with_code(
            ApiErrorCode::UploadCompletedFileMissing,
            "upload already completed but file_id not found; please refresh",
        )
    })?;
    file_repo::find_by_id(db, file_id).await
}

/// Fails a session only while it is still `Assembling`, the state the completion stage put it in;
/// a session in any other status keeps it.
///
/// When the publishing transaction committed and only its answer was lost, the session is already
/// `completed` with its file and its quota charge in place. Writing `failed` over it makes the next
/// request answer `UploadPreviousFailure`, and the client uploads the same content a second time.
async fn fail_assembling_session<C: ConnectionTrait>(db: &C, upload_id: &str) {
    match upload_session_repo::try_transition_status(
        db,
        upload_id,
        UploadSessionStatus::Assembling,
        UploadSessionStatus::Failed,
    )
    .await
    {
        Ok(true) => {}
        Ok(false) => match upload_session_repo::find_by_id(db, upload_id).await {
            Ok(session) => tracing::warn!(
                upload_id,
                status = ?session.status,
                "upload session left assembling before a completion error could fail it; status left unchanged"
            ),
            Err(error) => tracing::warn!(
                upload_id,
                "upload session was not in assembling when a completion error tried to fail it, and could not be reloaded: {error}"
            ),
        },
        Err(error) => {
            tracing::warn!(
                upload_id,
                "failed to mark upload session failed after a completion error: {error}"
            );
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UploadStorageErrorClass {
    Retryable,
    RequiresIntervention,
    NotFound,
    Terminal,
}

pub(crate) fn classify_storage_error_kind(kind: StorageErrorKind) -> UploadStorageErrorClass {
    match kind {
        StorageErrorKind::Transient | StorageErrorKind::RateLimited => {
            UploadStorageErrorClass::Retryable
        }
        StorageErrorKind::Auth
        | StorageErrorKind::Permission
        | StorageErrorKind::Misconfigured
        | StorageErrorKind::Unsupported
        | StorageErrorKind::Precondition => UploadStorageErrorClass::RequiresIntervention,
        StorageErrorKind::NotFound => UploadStorageErrorClass::NotFound,
        StorageErrorKind::Unknown => UploadStorageErrorClass::Terminal,
    }
}

pub(crate) fn classify_upload_storage_error(error: &AsterError) -> UploadStorageErrorClass {
    match error {
        AsterError::RecordNotFound(_) => UploadStorageErrorClass::NotFound,
        AsterError::PreconditionFailed(_)
        | AsterError::ValidationError(_)
        | AsterError::UnsupportedDriver(_) => UploadStorageErrorClass::RequiresIntervention,
        AsterError::StorageDriverError(_) => error
            .storage_error_kind()
            .map(classify_storage_error_kind)
            .unwrap_or(UploadStorageErrorClass::Terminal),
        _ => UploadStorageErrorClass::Terminal,
    }
}

pub(crate) fn upload_completion_error_is_retryable(error: &AsterError) -> bool {
    matches!(
        classify_upload_storage_error(error),
        UploadStorageErrorClass::Retryable
    )
}

pub(crate) fn upload_storage_error_class_label(class: UploadStorageErrorClass) -> &'static str {
    match class {
        UploadStorageErrorClass::Retryable => "retryable",
        UploadStorageErrorClass::RequiresIntervention => "requires_operator_intervention",
        UploadStorageErrorClass::NotFound => "not_found",
        UploadStorageErrorClass::Terminal => "terminal",
    }
}

async fn restore_session_status_after_retryable_completion_error<C: ConnectionTrait>(
    db: &C,
    upload_id: &str,
    restore_status: UploadSessionStatus,
) -> Result<()> {
    if upload_session_repo::try_transition_status(
        db,
        upload_id,
        UploadSessionStatus::Assembling,
        restore_status,
    )
    .await?
    {
        return Ok(());
    }

    match upload_session_repo::find_by_id(db, upload_id).await {
        Ok(session) if session.status == restore_status => {}
        Ok(session) if session.status == UploadSessionStatus::Assembling => {
            tracing::warn!(
                upload_id,
                restore_status = ?restore_status,
                current_status = ?session.status,
                "upload session remained in assembling after a retryable completion error"
            );
        }
        Ok(session) => {
            tracing::debug!(
                upload_id,
                restore_status = ?restore_status,
                current_status = ?session.status,
                "upload session status changed before retryable completion error recovery finished"
            );
        }
        Err(error) => {
            tracing::warn!(
                upload_id,
                restore_status = ?restore_status,
                "failed to reload upload session after retryable completion error: {error}"
            );
        }
    }

    Ok(())
}

pub(crate) async fn handle_completion_error<C: ConnectionTrait>(
    db: &C,
    upload_id: &str,
    restore_status: UploadSessionStatus,
    error: &AsterError,
) {
    if upload_completion_error_is_retryable(error) {
        if let Err(restore_error) =
            restore_session_status_after_retryable_completion_error(db, upload_id, restore_status)
                .await
        {
            tracing::warn!(
                upload_id,
                restore_status = ?restore_status,
                "failed to restore upload session after retryable completion error: {restore_error}"
            );
        }
        return;
    }

    fail_assembling_session(db, upload_id).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use aster_drive_migration::Migrator;
    use aster_drive_model::types::UploadSessionStatus;
    use sea_orm::Set;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    #[tokio::test]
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
            aster_drive_metrics::NoopMetrics::arc(),
        )
        .await
        .expect("completion error test database should connect");
        Migrator::up(&db, None)
            .await
            .expect("completion error test migrations should run");
        db
    }

    /// A session that the completion stage has claimed: `assembling`, as `run_upload_completion_stage`
    /// leaves it while the publishing transaction runs.
    async fn insert_assembling_session(db: &sea_orm::DatabaseConnection) -> upload_session::Model {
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
        let active: upload_session::ActiveModel = session.into();
        let inserted = active.insert(db).await.expect("session should insert");
        transition_upload_session_to_assembling(
            db,
            &inserted.id,
            UploadSessionStatus::Uploading,
            UploadSessionStatus::Uploading,
        )
        .await
        .expect("the completion stage claims the session");
        upload_session_repo::find_by_id(db, &inserted.id)
            .await
            .expect("the claimed session reloads")
    }

    /// The error a publishing transaction reports when the answer to its `COMMIT` was lost: the
    /// outcome is unknown, and the error is not retryable.
    fn lost_commit_answer() -> AsterError {
        AsterError::from(aster_forge_db::DbError::CommitOutcomeUnknown {
            message: "the connection closed while COMMIT ran".to_string(),
            kind: None,
        })
    }

    async fn session_status(db: &sea_orm::DatabaseConnection, id: &str) -> UploadSessionStatus {
        upload_session_repo::find_by_id(db, id)
            .await
            .expect("the session reloads")
            .status
    }

    #[tokio::test]
    async fn a_lost_commit_answer_after_the_completion_committed_leaves_the_session_completed() {
        let db = completion_error_database().await;
        let session = insert_assembling_session(&db).await;

        // The publishing transaction committed (the session is `completed` inside it) and its
        // answer was lost: the stage reports the unknown outcome.
        let result = run_upload_completion_stage(
            &db,
            &session,
            UploadSessionStatus::Uploading,
            "test completion committed",
            async {
                assert!(
                    upload_session_repo::try_transition_status(
                        &db,
                        &session.id,
                        UploadSessionStatus::Assembling,
                        UploadSessionStatus::Completed,
                    )
                    .await
                    .expect("the publishing transaction completes the session")
                );
                Err::<file::Model, _>(lost_commit_answer())
            },
        )
        .await;

        let error = result.expect_err("the stage reports the unknown outcome");
        assert!(error.database_commit_outcome_uncertain(), "{error}");
        // `completed`: the next request recognises the session and replays its file, where a
        // `failed` session would be refused with `UploadPreviousFailure` and uploaded again.
        assert_eq!(
            session_status(&db, &session.id).await,
            UploadSessionStatus::Completed
        );
    }

    #[tokio::test]
    async fn a_lost_commit_answer_after_the_completion_rolled_back_fails_the_session() {
        let db = completion_error_database().await;
        let session = insert_assembling_session(&db).await;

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
        async fn create_multipart_upload(
            &self,
            _path: &str,
        ) -> aster_drive_storage::Result<String> {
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
        ) -> aster_drive_storage::Result<Vec<aster_drive_storage::traits::UploadedMultipartPart>>
        {
            panic!("not used")
        }
    }

    /// Build an upload-session fixture with required placement bindings and the state under test.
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
        let error =
            AsterError::storage_driver_error("S3 abort_multipart_upload failed: NoSuchUpload");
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
}
