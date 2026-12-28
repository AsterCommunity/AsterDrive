//! 上传服务子模块：`shared`。

use aster_forge_db::clock::{Clock, WaitBound};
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
use crate::services::files::upload::temp_layout;
use aster_drive_model::entities::{file, upload_session};
use aster_drive_model::types::UploadSessionStatus;
use aster_drive_storage::MultipartStorageDriver;
use aster_drive_storage::StorageErrorKind;
use aster_forge_utils::id;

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
                let backoff_ms = INIT_MULTIPART_ABORT_INITIAL_BACKOFF_MS
                    .saturating_mul(1_u64.checked_shl(attempt.saturating_sub(1)).unwrap_or(0));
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

    if chunk_number < session.total_chunks.saturating_sub(1) {
        return Ok(session.chunk_size);
    }

    let preceding = session
        .chunk_size
        .saturating_mul(i64::from(session.total_chunks.saturating_sub(1)));
    let expected = session.total_size.saturating_sub(preceding);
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
    clock: &Clock,
) -> Result<()> {
    let now = clock.now_unlocked(WaitBound::RowLocksOf("an upload session transition"))?;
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
    clock: &Clock,
) -> Result<file::Model>
where
    C: ConnectionTrait,
    Fut: Future<Output = Result<file::Model>>,
{
    let upload_id = session.id.as_str();
    let stage_started_at = Instant::now();
    let transition_started_at = Instant::now();
    transition_upload_session_to_assembling(db, upload_id, session.status, expected_status, clock)
        .await?;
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
            handle_completion_error(db, upload_id, expected_status, &error, clock).await;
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
    let temp_dir = temp_layout::session_dir(&state.config().server.upload_temp_dir, upload_id);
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
async fn fail_assembling_session<C: ConnectionTrait>(db: &C, upload_id: &str, clock: &Clock) {
    let now = match clock.now_unlocked(WaitBound::RowLocksOf("an upload session transition")) {
        Ok(now) => now,
        Err(error) => {
            tracing::warn!(upload_id, %error, "failed to read clock while failing upload session");
            return;
        }
    };
    match upload_session_repo::try_transition_status(
        db,
        upload_id,
        UploadSessionStatus::Assembling,
        UploadSessionStatus::Failed,
        now,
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
        AsterError::DatabaseConnection(_)
        | AsterError::DatabaseOperation(_)
        | AsterError::ConfigError(_)
        | AsterError::InternalError(_)
        | AsterError::RateLimited(_)
        | AsterError::MailNotConfigured(_)
        | AsterError::MailDeliveryFailed(_)
        | AsterError::AuthInvalidCredentials(_)
        | AsterError::AuthTokenExpired(_)
        | AsterError::AuthTokenInvalid(_)
        | AsterError::AuthForbidden(_)
        | AsterError::AuthPendingActivation(_)
        | AsterError::ContactVerificationInvalid(_)
        | AsterError::ContactVerificationExpired(_)
        | AsterError::AuthTokenMissing(_)
        | AsterError::AuthMfaFailed(_)
        | AsterError::AuthRefreshTokenStale(_)
        | AsterError::FileNotFound(_)
        | AsterError::FileTooLarge(_)
        | AsterError::FileTypeNotAllowed(_)
        | AsterError::FileUploadFailed(_)
        | AsterError::PayloadTooLarge(_)
        | AsterError::StoragePolicyNotFound(_)
        | AsterError::StorageQuotaExceeded(_)
        | AsterError::FolderNotFound(_)
        | AsterError::ShareNotFound(_)
        | AsterError::ShareExpired(_)
        | AsterError::SharePasswordRequired(_)
        | AsterError::ShareDownloadLimit(_)
        | AsterError::UploadSessionNotFound(_)
        | AsterError::UploadSessionExpired(_)
        | AsterError::ChunkUploadFailed(_)
        | AsterError::UploadAssemblyFailed(_)
        | AsterError::ThumbnailGenerationFailed(_)
        | AsterError::ResourceLocked(_)
        | AsterError::UploadAssembling(_)
        | AsterError::AuthRefreshTokenReuseDetected(_)
        | AsterError::OperationResourceLimitExceeded(_)
        | AsterError::Conflict(_)
        | AsterError::UploadTargetCapacityInsufficient(_)
        | AsterError::UploadStagingCapacityInsufficient(_)
        | AsterError::ExternalAuthProviderUnavailable(_)
        | AsterError::ExternalAuthProviderInvalid(_)
        | AsterError::TaskInterrupted(_)
        | AsterError::ServiceUnavailable(_) => UploadStorageErrorClass::Terminal,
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
    clock: &Clock,
) -> Result<()> {
    let now = clock.now_unlocked(WaitBound::RowLocksOf("an upload session transition"))?;
    if upload_session_repo::try_transition_status(
        db,
        upload_id,
        UploadSessionStatus::Assembling,
        restore_status,
        now,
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
    clock: &Clock,
) {
    if upload_completion_error_is_retryable(error) {
        if let Err(restore_error) = restore_session_status_after_retryable_completion_error(
            db,
            upload_id,
            restore_status,
            clock,
        )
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

    fail_assembling_session(db, upload_id, clock).await;
}

#[cfg(test)]
mod tests;
