//! 上传服务子模块：`lifecycle`。

use std::future::Future;

use chrono::{Duration, Utc};

use crate::api::api_error_code::ApiErrorCode;
use crate::db::repository::upload_session_repo;
use crate::errors::{AsterError, Result};
use crate::runtime::{PrimaryAppState, SharedRuntimeState};
use crate::services::files::upload::session::kind::resolve_upload_session_kind;
use crate::services::files::upload::session::provider::decrypt_provider_session;
use crate::services::files::upload::session::scope::{
    load_upload_session, personal_scope, team_scope,
};
use crate::services::files::upload::session::shared::{
    UploadStorageErrorClass, classify_storage_error_kind, classify_upload_storage_error,
    cleanup_upload_temp_dir, upload_storage_error_class_label,
};
use aster_drive_model::entities::upload_session;
use aster_drive_model::types::{UploadSessionKind, UploadSessionStatus};
use aster_drive_storage::{StorageDriver, StorageError};
use aster_forge_utils::numbers::usize_to_u32;

const DEFERRED_UPLOAD_SESSION_CLEANUP_GRACE_SECS: i64 = 15;
const ASSEMBLY_LEASE_TIMEOUT_SECS: i64 = 60;

fn assembly_cancellation_expiry(now: chrono::DateTime<Utc>) -> chrono::DateTime<Utc> {
    now + Duration::seconds(ASSEMBLY_LEASE_TIMEOUT_SECS)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UploadStageErrorDisposition {
    PreserveSession,
    TerminateSession,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UploadRemoteCleanupOutcome {
    Complete,
    DeferredRetry,
    DeferredIntervention,
}

/// Outcome of force-cleaning the upload sessions bound to a deleted storage policy.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ForceCleanupByPolicyResult {
    /// Number of local upload-session rows removed.
    pub cleaned: u64,
    /// Remote object keys handed to the deferred background sweep that re-deletes
    /// the temp uploads after presigned URLs have expired.
    pub deferred_temp_keys: Vec<String>,
    /// Remote multipart uploads as `(object key, multipart id)` pairs for the same
    /// deferred background sweep.
    pub deferred_multipart_uploads: Vec<(String, String)>,
}

impl UploadRemoteCleanupOutcome {
    fn is_complete(self) -> bool {
        matches!(self, Self::Complete)
    }
}

fn cleanup_outcome_for_class(class: UploadStorageErrorClass) -> UploadRemoteCleanupOutcome {
    match class {
        UploadStorageErrorClass::Retryable => UploadRemoteCleanupOutcome::DeferredRetry,
        UploadStorageErrorClass::RequiresIntervention | UploadStorageErrorClass::Terminal => {
            UploadRemoteCleanupOutcome::DeferredIntervention
        }
        UploadStorageErrorClass::NotFound => UploadRemoteCleanupOutcome::Complete,
    }
}

fn upload_stage_error_disposition(error: &AsterError) -> UploadStageErrorDisposition {
    if error.api_error_info().retryable {
        return UploadStageErrorDisposition::PreserveSession;
    }

    // Database/auth failures do not prove that the owned upload data plane is broken. A later
    // retry or recovery request can still reconcile the same session, while destructive cleanup
    // during an uncertain infrastructure failure would discard valid receipts or provider state.
    if matches!(
        error,
        AsterError::DatabaseConnection(_)
            | AsterError::DatabaseOperation(_)
            | AsterError::AuthInvalidCredentials(_)
            | AsterError::AuthTokenExpired(_)
            | AsterError::AuthTokenInvalid(_)
            | AsterError::AuthForbidden(_)
            | AsterError::AuthTokenMissing(_)
            | AsterError::UploadSessionNotFound(_)
            | AsterError::UploadAssembling(_)
    ) {
        return UploadStageErrorDisposition::PreserveSession;
    }

    // These errors describe a correctable request shape or use of the wrong operation. They do
    // not corrupt an otherwise valid session, so API retry hints and lifecycle disposition stay
    // deliberately separate.
    if matches!(
        error.api_error_code(),
        ApiErrorCode::UploadChunkNumberOutOfRange
            | ApiErrorCode::UploadChunkTransportMismatch
            | ApiErrorCode::UploadStatusConflict
            | ApiErrorCode::UploadPartNumbersEmpty
            | ApiErrorCode::UploadPartNumbersTooMany
            | ApiErrorCode::UploadPartNumberOutOfRange
    ) {
        return UploadStageErrorDisposition::PreserveSession;
    }

    UploadStageErrorDisposition::TerminateSession
}

fn log_blocked_remote_cleanup(
    session_id: &str,
    temp_key: Option<&str>,
    context: &str,
    error: &StorageError,
) -> UploadRemoteCleanupOutcome {
    let outcome = cleanup_outcome_for_class(classify_storage_error_kind(error.kind()));
    if outcome.is_complete() {
        tracing::warn!(
            session_id,
            temp_key = temp_key.unwrap_or_default(),
            "{context}: remote object is already absent: {error}"
        );
        return outcome;
    }

    tracing::warn!(
        session_id,
        temp_key = temp_key.unwrap_or_default(),
        error_class = upload_storage_error_class_label(classify_storage_error_kind(error.kind())),
        "{context}: remote cleanup is blocked, keeping session for follow-up: {error}"
    );
    outcome
}

async fn delete_temp_object_for_cleanup(
    driver: &dyn StorageDriver,
    session_id: &str,
    temp_key: &str,
    context: &str,
) -> UploadRemoteCleanupOutcome {
    match driver.delete(temp_key).await {
        Ok(()) => UploadRemoteCleanupOutcome::Complete,
        Err(error) => match driver.exists(temp_key).await {
            Ok(false) => {
                tracing::warn!(
                    session_id,
                    temp_key = %temp_key,
                    "{context}: delete returned error but object is already absent: {error}"
                );
                UploadRemoteCleanupOutcome::Complete
            }
            Ok(true) => log_blocked_remote_cleanup(session_id, Some(temp_key), context, &error),
            Err(exists_error) => {
                let outcome = cleanup_outcome_for_class(classify_storage_error_kind(error.kind()));
                tracing::warn!(
                    session_id,
                    temp_key = %temp_key,
                    error_class = upload_storage_error_class_label(classify_storage_error_kind(error.kind())),
                    "{context}: failed to delete temp object and verify existence, keeping session for follow-up: delete_error={error}, exists_error={exists_error}"
                );
                outcome
            }
        },
    }
}

async fn cleanup_remote_upload_state(
    state: &impl SharedRuntimeState,
    session: &upload_session::Model,
    allow_corrupted_object_fields: bool,
) -> UploadRemoteCleanupOutcome {
    // The policy reservation is committed before provider session creation. A
    // process may stop in that window, before it receives any provider URL or
    // returns a client capability. Retire its owned object key without treating
    // the pending reservation as a corrupted initialized upload.
    let pending_provider_init = matches!(
        session.session_kind,
        UploadSessionKind::ProviderDirectResumable | UploadSessionKind::ProviderRelayResumable
    ) && session.provider_session_ciphertext.is_none()
        && session.object_temp_key.is_some();
    let kind = match (pending_provider_init, resolve_upload_session_kind(session)) {
        (true, _) => None,
        (false, Ok(kind)) => Some(kind),
        (false, Err(error)) if allow_corrupted_object_fields => {
            // A corrupted classifier must not block administrative deletion. Recorded object
            // fields are cleaned below; sessions without a temp key have no remote state.
            tracing::warn!(
                session_id = %session.id,
                "using recorded object fields for forced policy cleanup after classification failure: {error}"
            );
            None
        }
        (false, Err(error)) => {
            tracing::warn!(
                session_id = %session.id,
                "failed to classify upload session before remote cleanup: {error}"
            );
            return UploadRemoteCleanupOutcome::DeferredIntervention;
        }
    };
    if let Some(kind) = kind
        && !matches!(
            kind,
            UploadSessionKind::ProviderRelayMultipart
                | UploadSessionKind::ProviderPresignedSingle
                | UploadSessionKind::ProviderPresignedMultipart
                | UploadSessionKind::RemoteRelayMultipart
                | UploadSessionKind::RemotePresignedSingle
                | UploadSessionKind::RemotePresignedMultipart
                | UploadSessionKind::ProviderDirectResumable
                | UploadSessionKind::ProviderRelayResumable
        )
    {
        return UploadRemoteCleanupOutcome::Complete;
    }

    let Some(temp_key) = session.object_temp_key.as_deref() else {
        return UploadRemoteCleanupOutcome::Complete;
    };

    let Some(policy) = state.policy_snapshot().get_policy(session.policy_id) else {
        tracing::warn!(
            session_id = %session.id,
            policy_id = session.policy_id,
            "failed to load storage policy for upload cleanup, keeping session for operator follow-up"
        );
        return UploadRemoteCleanupOutcome::DeferredIntervention;
    };

    let driver = match state.driver_registry().get_driver(&policy) {
        Ok(driver) => driver,
        Err(error) => {
            tracing::warn!(
                session_id = %session.id,
                policy_id = session.policy_id,
                error_class = upload_storage_error_class_label(classify_upload_storage_error(&error)),
                "failed to resolve storage driver for upload cleanup, keeping session for follow-up: {error}"
            );
            return cleanup_outcome_for_class(classify_upload_storage_error(&error));
        }
    };

    let provider_upload_url = if matches!(
        kind,
        Some(
            UploadSessionKind::ProviderDirectResumable | UploadSessionKind::ProviderRelayResumable
        )
    ) {
        let secret = match decrypt_provider_session(state, session) {
            Ok(secret) => secret,
            Err(error) => {
                tracing::warn!(
                    session_id = %session.id,
                    "failed to decrypt provider upload session for cleanup: {error}"
                );
                return UploadRemoteCleanupOutcome::DeferredIntervention;
            }
        };
        Some(secret.upload_url)
    } else {
        None
    };

    cleanup_resolved_remote_upload_state(
        &session.id,
        kind,
        driver.as_ref(),
        provider_upload_url.as_deref(),
        temp_key,
        session.object_multipart_id.as_deref(),
    )
    .await
}

async fn cleanup_resolved_remote_upload_state(
    session_id: &str,
    kind: Option<UploadSessionKind>,
    driver: &dyn StorageDriver,
    provider_upload_url: Option<&str>,
    temp_key: &str,
    multipart_id: Option<&str>,
) -> UploadRemoteCleanupOutcome {
    if matches!(
        kind,
        Some(
            UploadSessionKind::ProviderDirectResumable | UploadSessionKind::ProviderRelayResumable
        )
    ) {
        let Some(upload_url) = provider_upload_url else {
            tracing::warn!(
                session_id,
                "provider upload session URL is unavailable during upload cleanup"
            );
            return UploadRemoteCleanupOutcome::DeferredIntervention;
        };
        let Some(provider) = driver.extensions().provider_resumable else {
            tracing::warn!(
                session_id,
                "provider resumable driver is unavailable during upload cleanup"
            );
            return UploadRemoteCleanupOutcome::DeferredIntervention;
        };
        if let Err(error) = provider.abort_upload_session(upload_url).await {
            let outcome = log_blocked_remote_cleanup(
                session_id,
                Some(temp_key),
                "failed to abort provider upload session",
                &error,
            );
            if !outcome.is_complete() {
                return outcome;
            }
        }
    }

    if let Some(multipart_id) = multipart_id {
        if let Some(multipart) = driver.extensions().multipart
            && let Err(error) = multipart
                .abort_multipart_upload(temp_key, multipart_id)
                .await
        {
            let outcome = log_blocked_remote_cleanup(
                session_id,
                Some(temp_key),
                "failed to abort multipart upload",
                &error,
            );
            if !outcome.is_complete() {
                return outcome;
            }
        }

        return delete_temp_object_for_cleanup(
            driver,
            session_id,
            temp_key,
            "multipart upload cleanup",
        )
        .await;
    }

    delete_temp_object_for_cleanup(driver, session_id, temp_key, "upload cleanup").await
}

async fn terminate_upload_stage_session(
    state: &PrimaryAppState,
    session: &upload_session::Model,
    error: &AsterError,
) {
    if upload_stage_error_disposition(error) == UploadStageErrorDisposition::PreserveSession
        || !matches!(
            session.status,
            UploadSessionStatus::Uploading | UploadSessionStatus::Presigned
        )
    {
        return;
    }

    let upload_id = session.id.as_str();
    let failed_at =
        match state
            .forge_stores
            .clock
            .now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
                "an upload session transaction",
            )) {
            Ok(failed_at) => failed_at,
            Err(clock_error) => {
                tracing::warn!(
                    upload_id,
                    error = %clock_error,
                    "upload session left to expire: its failure has no clock reading"
                );
                return;
            }
        };
    let expires_at = failed_at + Duration::seconds(DEFERRED_UPLOAD_SESSION_CLEANUP_GRACE_SECS);
    match upload_session_repo::try_fail_with_expiration(
        state.writer_db(),
        upload_id,
        session.status,
        expires_at,
        failed_at,
    )
    .await
    {
        Ok(true) => {}
        Ok(false) => {
            tracing::debug!(
                upload_id,
                expected_status = ?session.status,
                error_code = %error.api_error_code().as_str(),
                "upload session changed state before terminal upload-stage cleanup"
            );
            return;
        }
        Err(transition_error) => {
            tracing::warn!(
                upload_id,
                expected_status = ?session.status,
                error_code = %error.api_error_code().as_str(),
                "failed to atomically terminate upload session after upload-stage error: {transition_error}"
            );
            return;
        }
    }

    let cleanup_outcome = cleanup_remote_upload_state(state, session, false).await;
    cleanup_upload_temp_dir(state, upload_id).await;
    if cleanup_outcome.is_complete() {
        if let Err(cleanup_error) = upload_session_repo::delete(state.writer_db(), upload_id).await
        {
            tracing::warn!(
                upload_id,
                expires_at = %expires_at,
                error_code = %error.api_error_code().as_str(),
                "terminal upload-stage cleanup removed temporary state but failed to delete the session row: {cleanup_error}"
            );
        }
        return;
    }

    tracing::warn!(
        upload_id,
        expires_at = %expires_at,
        cleanup_outcome = ?cleanup_outcome,
        error_code = %error.api_error_code().as_str(),
        "terminal upload-stage cleanup is deferred; failed session is hidden from recovery"
    );
}

pub(super) async fn run_upload_stage_operation<T, Fut>(
    state: &PrimaryAppState,
    session: &upload_session::Model,
    operation: Fut,
) -> Result<T>
where
    Fut: Future<Output = Result<T>>,
{
    match operation.await {
        Ok(value) => Ok(value),
        Err(error) => {
            terminate_upload_stage_session(state, session, &error).await;
            Err(error)
        }
    }
}

/// 取消上传
async fn cancel_upload_impl(state: &PrimaryAppState, session: upload_session::Model) -> Result<()> {
    let upload_id = session.id.as_str();
    tracing::debug!(
        upload_id,
        status = ?session.status,
        policy_id = session.policy_id,
        has_temp_key = session.object_temp_key.is_some(),
        has_multipart_id = session.object_multipart_id.is_some(),
        "canceling upload session"
    );

    match session.status {
        UploadSessionStatus::Completed => {
            tracing::debug!(
                upload_id,
                file_id = session.file_id,
                "completed upload session cancel is an idempotent no-op"
            );
            return Ok(());
        }
        UploadSessionStatus::Assembling => {
            let transitioned = upload_session_repo::try_fail_with_expiration(
                state.writer_db(),
                upload_id,
                UploadSessionStatus::Assembling,
                assembly_cancellation_expiry(state.forge_stores.clock.now_unlocked(
                    aster_forge_db::clock::WaitBound::RowLocksOf("an upload session transaction"),
                )?),
                state.forge_stores.clock.now_unlocked(
                    aster_forge_db::clock::WaitBound::RowLocksOf("an upload session transaction"),
                )?,
            )
            .await?;
            if transitioned {
                cleanup_upload_temp_dir(state, upload_id).await;
                tracing::debug!(
                    upload_id,
                    has_multipart_id = session.object_multipart_id.is_some(),
                    "canceled assembling upload session; deferred destructive cleanup"
                );
            } else {
                let latest = upload_session_repo::find_by_id(state.writer_db(), upload_id).await?;
                tracing::debug!(
                    upload_id,
                    current_status = ?latest.status,
                    file_id = latest.file_id,
                    "assembling upload session changed state during cancellation"
                );
            }
            return Ok(());
        }
        UploadSessionStatus::Uploading
        | UploadSessionStatus::Presigned
        | UploadSessionStatus::Failed => {}
    }

    let expires_at =
        state
            .forge_stores
            .clock
            .now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
                "an upload session transaction",
            ))?
            + Duration::seconds(DEFERRED_UPLOAD_SESSION_CLEANUP_GRACE_SECS);
    let claimed = upload_session_repo::try_fail_with_expiration(
        state.writer_db(),
        upload_id,
        session.status,
        expires_at,
        state
            .forge_stores
            .clock
            .now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
                "an upload session transaction",
            ))?,
    )
    .await?;
    if !claimed {
        let latest = upload_session_repo::find_by_id(state.writer_db(), upload_id).await?;
        tracing::debug!(
            upload_id,
            expected_status = ?session.status,
            current_status = ?latest.status,
            file_id = latest.file_id,
            "upload session changed state before cancellation claim"
        );
        return Ok(());
    }

    let cleanup_outcome = cleanup_remote_upload_state(state, &session, false).await;
    if !cleanup_outcome.is_complete() {
        cleanup_upload_temp_dir(state, upload_id).await;
        tracing::debug!(
            upload_id,
            expires_at = %expires_at,
            cleanup_outcome = ?cleanup_outcome,
            "canceled upload cleanup deferred"
        );
        return Ok(());
    }

    cleanup_upload_temp_dir(state, upload_id).await;
    let _ = upload_session_repo::delete_if_cancellable(state.writer_db(), upload_id).await?;
    tracing::debug!(upload_id, "canceled upload session");
    Ok(())
}

/// 取消个人空间的上传会话：加载会话后进入统一的取消路径，并按会话模式记录取消指标。
pub async fn cancel_upload(state: &PrimaryAppState, upload_id: &str, user_id: i64) -> Result<()> {
    let session =
        load_upload_session(state, state.writer_db(), personal_scope(user_id), upload_id).await?;
    let mode = upload_session_mode_label_for_cancel(&session);
    cancel_upload_impl(state, session)
        .await
        .inspect(|_| record_upload_cancel_metric(state, mode, true))
        .inspect_err(|_| record_upload_cancel_metric(state, mode, false))
}

/// 取消团队空间的上传会话：加载走团队 scope 校验，其余语义与 [`cancel_upload`] 一致。
pub async fn cancel_upload_for_team(
    state: &PrimaryAppState,
    team_id: i64,
    upload_id: &str,
    user_id: i64,
) -> Result<()> {
    let session = load_upload_session(
        state,
        state.writer_db(),
        team_scope(team_id, user_id),
        upload_id,
    )
    .await?;
    let mode = upload_session_mode_label_for_cancel(&session);
    cancel_upload_impl(state, session)
        .await
        .inspect(|_| record_upload_cancel_metric(state, mode, true))
        .inspect_err(|_| record_upload_cancel_metric(state, mode, false))
}

fn upload_session_mode_label_for_cancel(session: &upload_session::Model) -> &'static str {
    match upload_session_mode_label(session) {
        Ok(mode) => mode,
        Err(error) => {
            // Metrics classification failure is recorded explicitly instead of blocking cleanup.
            tracing::warn!(
                upload_id = %session.id,
                "failed to classify upload session for cancel metrics: {error}"
            );
            "corrupted"
        }
    }
}

fn upload_session_mode_label(session: &upload_session::Model) -> Result<&'static str> {
    Ok(resolve_upload_session_kind(session)?.as_str())
}

fn record_upload_cancel_metric(state: &impl SharedRuntimeState, mode: &'static str, success: bool) {
    state.metrics().record_upload_session_event(
        mode,
        "cancel",
        if success { "success" } else { "failure" },
    );
}

/// Cleans the remote and local temporary state of an upload session whose row
/// a committed transaction already deleted (account deletion).
///
/// The deleted row was the only durable handle, so a remote cleanup that does
/// not complete is logged and leaves an orphan for `doctor storage_scan`.
/// Completed sessions own no deletion right on their recorded object key: an
/// older provider-resumable completion stored the published object there.
pub(crate) async fn cleanup_detached_upload_session(
    state: &impl SharedRuntimeState,
    session: &upload_session::Model,
) {
    if session.status != UploadSessionStatus::Completed {
        let outcome = cleanup_remote_upload_state(state, session, true).await;
        if !outcome.is_complete() {
            tracing::warn!(
                session_id = %session.id,
                cleanup_outcome = ?outcome,
                "remote cleanup of a deleted upload session is incomplete; the temp object may be orphaned"
            );
        }
    }
    cleanup_upload_temp_dir(state, &session.id).await;
}

/// Strictly cleans remote and local upload state before an ordinary forced policy delete.
pub async fn cleanup_before_forced_policy_delete(
    state: &impl SharedRuntimeState,
    policy_id: i64,
) -> Result<ForceCleanupByPolicyResult> {
    let sessions = upload_session_repo::find_by_policy(state.writer_db(), policy_id).await?;
    let mut result = ForceCleanupByPolicyResult::default();

    for session in &sessions {
        if let Some(temp_key) = session.object_temp_key.as_ref() {
            result.deferred_temp_keys.push(temp_key.clone());
            if let Some(multipart_id) = session.object_multipart_id.as_ref() {
                result
                    .deferred_multipart_uploads
                    .push((temp_key.clone(), multipart_id.clone()));
            }
        }

        let cleanup_outcome = cleanup_remote_upload_state(state, session, true).await;
        if !cleanup_outcome.is_complete() {
            return Err(AsterError::validation_error(format!(
                "cannot force delete policy: upload session {} still has remote cleanup pending",
                session.id
            )));
        }
    }

    for session in sessions {
        cleanup_upload_temp_dir(state, &session.id).await;
        upload_session_repo::delete(state.writer_db(), &session.id).await?;
        result.cleaned += 1;
    }

    Ok(result)
}

/// Abandons every local upload session for a policy during confirmed disaster purge.
///
/// Unlike ordinary force cleanup, this break-glass operation deliberately performs
/// no connector I/O: the administrator has chosen permanent policy destruction after
/// recovery failed. It removes local session state and temporary directories so stale
/// completed rows and unreachable remote cleanup cannot block the destructive task.
pub async fn abandon_for_disaster_policy_purge(
    state: &impl SharedRuntimeState,
    policy_id: i64,
) -> Result<u64> {
    let sessions = upload_session_repo::find_by_policy(state.writer_db(), policy_id).await?;
    let mut abandoned = 0_u64;
    for session in sessions {
        cleanup_upload_temp_dir(state, &session.id).await;
        upload_session_repo::delete(state.writer_db(), &session.id).await?;
        abandoned = abandoned.saturating_add(1);
    }
    Ok(abandoned)
}

/// 清理过期的上传 session（后台任务调用）
pub async fn cleanup_expired(state: &PrimaryAppState) -> Result<u32> {
    // The sweep's decision time selects expired sessions and judges lease staleness; each
    // transition re-reads the clock for its own failure stamp and deferred grace.
    let now =
        state
            .forge_stores
            .clock
            .now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
                "an upload session transaction",
            ))?;
    let expired = upload_session_repo::find_expired(state.writer_db(), now).await?;
    let mut cleaned = 0usize;
    let mut failed = 0usize;
    for session in expired {
        if session.status == UploadSessionStatus::Failed
            && session.updated_at > now - Duration::seconds(ASSEMBLY_LEASE_TIMEOUT_SECS)
        {
            tracing::debug!(
                session_id = %session.id,
                "skipping failed upload session while cancellation cleanup lease is active"
            );
            continue;
        }
        if session.status == UploadSessionStatus::Assembling {
            let lease_deadline = now - Duration::seconds(ASSEMBLY_LEASE_TIMEOUT_SECS);
            if session.updated_at > lease_deadline {
                tracing::debug!(
                    session_id = %session.id,
                    session_kind = ?session.session_kind,
                    "skipping expired upload session while assembly lease is active"
                );
                continue;
            }
            // The lease check keeps the sweep's decision time (the stricter cut); the failure
            // stamps and the deferred grace start when this session is actually transitioned.
            aster_forge_db::pause_point!("upload_sweep.before_stale_assembly_transition");
            let transitioned_at = state.forge_stores.clock.now_unlocked(
                aster_forge_db::clock::WaitBound::RowLocksOf("an upload session transaction"),
            )?;
            let transitioned = match upload_session_repo::try_fail_with_expiration_if_lease_stale(
                state.writer_db(),
                &session.id,
                lease_deadline,
                transitioned_at + Duration::seconds(DEFERRED_UPLOAD_SESSION_CLEANUP_GRACE_SECS),
                transitioned_at,
            )
            .await
            {
                Ok(transitioned) => transitioned,
                Err(error) => {
                    tracing::warn!(
                        session_id = %session.id,
                        "failed to move a stale assembling upload session to failed; continuing the sweep: {error}"
                    );
                    failed += 1;
                    continue;
                }
            };
            aster_forge_db::pause_point!("upload_sweep.after_stale_assembly_transition");
            if !transitioned {
                tracing::debug!(
                    session_id = %session.id,
                    "assembly session changed state before expiry cleanup"
                );
                continue;
            }
            tracing::debug!(
                session_id = %session.id,
                session_kind = ?session.session_kind,
                "stale assembling upload session moved to failed for cleanup"
            );
        }
        let cleanup_outcome = cleanup_remote_upload_state(state, &session, false).await;
        cleanup_upload_temp_dir(state, &session.id).await;
        if !cleanup_outcome.is_complete() {
            tracing::warn!(
                session_id = %session.id,
                status = ?session.status,
                cleanup_outcome = ?cleanup_outcome,
                "expired upload cleanup is incomplete, keeping session for follow-up"
            );
            continue;
        }

        if let Err(error) = upload_session_repo::delete(state.writer_db(), &session.id).await {
            tracing::warn!(
                "failed to delete expired upload session {}: {error}",
                session.id
            );
            failed += 1;
            continue;
        }
        cleaned += 1;
    }
    if failed > 0 {
        // The sweep finished every other session; report the run as failed so
        // the runtime task history shows it, and retry on the next run.
        return Err(AsterError::database_operation(format!(
            "expired upload session sweep cleaned {cleaned} sessions and left {failed} for the next run after database errors"
        )));
    }
    let count = usize_to_u32(cleaned, "expired upload session cleanup count")?;
    if count > 0 {
        tracing::info!("cleaned up {count} expired upload sessions");
    }
    Ok(count)
}

#[cfg(test)]
mod tests;
