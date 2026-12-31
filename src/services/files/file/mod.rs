//! 文件服务聚合入口。

mod common;
mod content;
pub(crate) mod deletion;
mod download;
mod download_audit;
mod lock;
mod metadata;
pub(crate) use metadata::build_authorized_file_info;
mod resource_handle;
/// Resolved file-resource access types.
pub mod resource_types;
mod thumbnail;
mod transfer;

use std::future::Future;

use serde_json::json;

use crate::errors::{AsterError, Result};
use crate::runtime::{PrimaryAppState, SharedRuntimeState, StorageChangeRuntimeState};
use crate::services::ops::audit::{self, AuditContext};
use crate::services::workspace::models::FileInfo;
use crate::services::workspace::storage::{self, WorkspaceStorageScope};
use aster_drive_model::entities::file;
use aster_forge_api::NullablePatch;

pub(crate) use crate::services::files::download_headers::DownloadDisposition;
pub use crate::services::media::metadata::{MediaMetadataInfo, MediaMetadataLookup};
pub(crate) use common::{
    ensure_personal_file_scope, if_none_match_matches, if_none_match_matches_value,
    inline_sandbox_csp, requires_inline_sandbox,
};
pub use content::{StoreFromTempRequest, store_from_temp, update_content};
pub(crate) use content::{
    StreamedTempUpload, stream_request_body_to_temp_upload, update_content_stream_in_scope,
};
pub(crate) use deletion::{
    BatchPurgeSummary, PurgeUsageAccount, batch_purge_in_resource_scope,
    batch_purge_in_resource_scope_silent, batch_purge_in_scope, cleanup_unreferenced_blob,
    cleanup_unreferenced_blob_with_driver, delete_in_scope, delete_in_scope_on,
    ensure_blob_cleanup_if_unreferenced, purge_files_on, report_claimed_blob_decrements,
};
pub use deletion::{batch_purge, delete, purge};
pub use download::{DownloadOutcome, StreamedFile, download, download_raw};
pub(crate) use download::{
    build_download_outcome_with_disposition_and_range, build_stream_outcome_with_disposition,
    build_stream_outcome_with_disposition_and_range, download_in_scope_with_range_header_and_file,
    load_current_download_snapshot, outcome_to_response, resolve_range_for_download_snapshot,
};
pub(crate) use download_audit::{
    WebdavDownloadAuditInput, WebdavDownloadRequestKind, record_webdav_download,
};
pub use lock::set_lock;
pub(crate) use lock::set_lock_in_scope;
pub(crate) use metadata::{get_info_with_storage_used_in_scope, update_in_scope};
pub use metadata::{move_file, update};
pub(crate) use resource_handle::{
    FileResourcePathSet, resolve_file_resource_handle, resolve_file_resource_handle_for_file,
};
pub use thumbnail::{ImagePreviewResult, ThumbnailResult};
pub(crate) use thumbnail::{
    get_image_preview_data_in_scope, get_thumbnail_data_in_scope, image_preview_for_file,
    thumbnail_for_file,
};
pub(crate) use transfer::{
    BatchDuplicateFileRecordSpec, BatchDuplicateFileRecordTargetSpec, CopiedFilePropertyMode,
    batch_duplicate_file_records_to_mixed_folders_in_scope,
    batch_duplicate_file_records_with_specs_in_scope, copy_file_in_scope,
    duplicate_file_record_without_initial_revision_in_scope_on,
};
pub use transfer::{batch_duplicate_file_records, copy_file, duplicate_file_record};

/// Authorize the actor against the writer before creating a metadata-only file.
/// Preserve idempotency, workspace activity and audit ordering across root and relative-path creation.
pub(crate) async fn create_empty_in_scope_with_audit(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    folder_id: Option<i64>,
    name: &str,
    relative_path: Option<&str>,
    idempotency_key: Option<&str>,
    audit_ctx: &AuditContext,
) -> Result<FileInfo> {
    crate::services::workspace::scope::authorize_workspace_on(
        state.writer_db(),
        scope,
        crate::services::workspace::scope::WorkspaceOperation::ReadMetadata,
        &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
    )
    .await?;
    let (parsed_path, name, name_mode, actor_username, canonical_relative_path) =
        match relative_path {
            Some(path) => {
                let parsed =
                    storage::parse_relative_upload_path(state, scope, folder_id, path).await?;
                let actor_username = if parsed.parent_segments.is_empty() {
                    None
                } else {
                    Some(storage::load_scope_actor_username_cached(state, scope).await?)
                };
                let canonical_relative_path = parsed
                    .parent_segments
                    .iter()
                    .chain(std::iter::once(&parsed.filename))
                    .cloned()
                    .collect::<Vec<_>>()
                    .join("/");
                let parsed_name = parsed.filename.clone();
                (
                    Some(parsed),
                    parsed_name,
                    storage::EmptyFileNameMode::Exact,
                    actor_username,
                    canonical_relative_path,
                )
            }
            None => {
                let name = aster_forge_validation::filename::normalize_validate_name(name)?;
                (
                    None,
                    name,
                    storage::EmptyFileNameMode::ResolveUnique,
                    None,
                    String::new(),
                )
            }
        };
    let request_fingerprint = idempotency_key.map(|_| {
        let scope_fingerprint = match scope {
            WorkspaceStorageScope::Personal { user_id } => format!("personal:{user_id}"),
            WorkspaceStorageScope::Team { team_id, .. } => format!("team:{team_id}"),
        };
        let material = format!(
            "asterdrive:create-empty:v1\\0{scope_fingerprint}\\0{folder_id:?}\\0{name_mode:?}\\0{name}\\0{}",
            canonical_relative_path,
        );
        aster_forge_crypto::sha256_hex(material.as_bytes())
    });
    let key_hash = idempotency_key.map(|key| aster_forge_crypto::sha256_hex(key.as_bytes()));
    let idempotency = key_hash.as_deref().zip(request_fingerprint.as_deref());
    let created = match parsed_path {
        Some(parsed) => {
            storage::create_empty_from_relative_path_with_idempotency(
                state,
                scope,
                parsed,
                actor_username,
                idempotency,
            )
            .await?
        }
        None => {
            storage::create_empty_with_idempotency(
                state,
                scope,
                folder_id,
                &name,
                name_mode,
                idempotency,
            )
            .await?
        }
    };
    let file = created.file;
    if created.replayed {
        return Ok(file.into());
    }
    if audit::should_record(state, audit::AuditAction::FileCreate) {
        let details = audit_location_details_for_model(state, scope, &file).await;
        audit::log_with_details(
            state,
            audit_ctx,
            audit::AuditAction::FileCreate,
            crate::services::ops::audit::AuditEntityType::File,
            Some(file.id),
            Some(&file.name),
            || details,
        )
        .await;
    }
    Ok(file.into())
}

pub(crate) async fn delete_in_scope_with_audit(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    file_id: i64,
    audit_ctx: &AuditContext,
) -> Result<()> {
    let audit_file = if audit::should_record(state, audit::AuditAction::FileDelete) {
        Some(storage::verify_file_access_for_read(state, scope, file_id).await?)
    } else {
        None
    };
    let details = match &audit_file {
        Some(file) => audit_location_details_for_model(state, scope, file).await,
        None => None,
    };
    delete_in_scope(
        state,
        scope,
        file_id,
        crate::services::workspace::activity::ActivitySource::Rest,
    )
    .await?;
    if let Some(file) = audit_file {
        audit::log_with_details(
            state,
            audit_ctx,
            audit::AuditAction::FileDelete,
            crate::services::ops::audit::AuditEntityType::File,
            Some(file_id),
            Some(&file.name),
            || details,
        )
        .await;
    }
    Ok(())
}

pub(crate) async fn update_in_scope_with_audit(
    state: &impl StorageChangeRuntimeState,
    scope: WorkspaceStorageScope,
    file_id: i64,
    name: Option<String>,
    folder_id: NullablePatch<i64>,
    audit_ctx: &AuditContext,
) -> Result<FileInfo> {
    let action = if folder_id.is_present() {
        audit::AuditAction::FileMove
    } else {
        audit::AuditAction::FileRename
    };
    let previous_file = if audit::should_record(state, action) {
        Some(storage::verify_file_access_for_read(state, scope, file_id).await?)
    } else {
        None
    };
    let file = update_in_scope(
        state,
        scope,
        Default::default(),
        file_id,
        name,
        folder_id,
        crate::services::workspace::activity::ActivitySource::Rest,
    )
    .await?;
    if let Some(previous_file) = previous_file {
        let details = audit_transfer_details_for_models(state, scope, &previous_file, &file).await;
        audit::log_with_details(
            state,
            audit_ctx,
            action,
            crate::services::ops::audit::AuditEntityType::File,
            Some(file.id),
            Some(&file.name),
            || details,
        )
        .await;
    }
    let lock_states = crate::services::files::lock::load_for_scope(
        state,
        scope.into(),
        std::slice::from_ref(&file),
        &[],
    )
    .await?;
    Ok(
        FileInfo::from(file).with_lock_state(crate::services::files::lock::state_for(
            &lock_states,
            aster_drive_model::types::EntityType::File,
            file_id,
        )),
    )
}

pub(crate) async fn update_content_stream_in_scope_with_audit(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    file_id: i64,
    payload: &mut actix_web::web::Payload,
    declared_size: Option<i64>,
    if_match: Option<&str>,
    audit_ctx: &AuditContext,
) -> Result<(FileInfo, String)> {
    let (file, new_hash) = update_content_stream_in_scope(
        state,
        scope,
        Default::default(),
        file_id,
        payload,
        declared_size,
        if_match,
        crate::services::files::lock::LockMutationCredentials::HolderUser(scope.actor_user_id()),
        aster_drive_metrics::TransferSource::File,
    )
    .await?;
    if audit::should_record(state, audit::AuditAction::FileEdit) {
        let details = audit_location_details_for_model(state, scope, &file).await;
        audit::log_with_details(
            state,
            audit_ctx,
            audit::AuditAction::FileEdit,
            crate::services::ops::audit::AuditEntityType::File,
            Some(file.id),
            Some(&file.name),
            || details,
        )
        .await;
    }
    let lock_states = crate::services::files::lock::load_for_scope(
        state,
        scope.into(),
        std::slice::from_ref(&file),
        &[],
    )
    .await?;
    let lock_state = crate::services::files::lock::state_for(
        &lock_states,
        aster_drive_model::types::EntityType::File,
        file.id,
    );
    Ok((FileInfo::from(file).with_lock_state(lock_state), new_hash))
}

pub(crate) async fn set_lock_in_scope_with_audit(
    state: &impl StorageChangeRuntimeState,
    scope: WorkspaceStorageScope,
    file_id: i64,
    locked: bool,
    audit_ctx: &AuditContext,
) -> Result<FileInfo> {
    let file = set_lock_in_scope(state, scope, file_id, locked).await?;
    let details = audit_location_details_for_model(state, scope, &file).await;
    audit::log_with_details(
        state,
        audit_ctx,
        if locked {
            audit::AuditAction::FileLock
        } else {
            audit::AuditAction::FileUnlock
        },
        crate::services::ops::audit::AuditEntityType::File,
        Some(file.id),
        Some(&file.name),
        || details,
    )
    .await;
    let lock_states = crate::services::files::lock::load_for_scope(
        state,
        scope.into(),
        std::slice::from_ref(&file),
        &[],
    )
    .await?;
    Ok(
        FileInfo::from(file).with_lock_state(crate::services::files::lock::state_for(
            &lock_states,
            aster_drive_model::types::EntityType::File,
            file_id,
        )),
    )
}

pub(crate) async fn copy_file_in_scope_with_audit(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    file_id: i64,
    target_folder_id: Option<i64>,
    audit_ctx: &AuditContext,
) -> Result<FileInfo> {
    let source_file = if audit::should_record(state, audit::AuditAction::FileCopy) {
        Some(storage::verify_file_access_for_read(state, scope, file_id).await?)
    } else {
        None
    };
    let file = copy_file_in_scope(state, scope, file_id, target_folder_id).await?;
    if let Some(source_file) = source_file {
        let details = audit_transfer_details_for_models(state, scope, &source_file, &file).await;
        audit::log_with_details(
            state,
            audit_ctx,
            audit::AuditAction::FileCopy,
            crate::services::ops::audit::AuditEntityType::File,
            Some(file.id),
            Some(&file.name),
            || details,
        )
        .await;
    }
    Ok(file.into())
}

pub(crate) async fn download_in_scope_with_file_and_audit(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    file: aster_drive_model::entities::file::Model,
    disposition: DownloadDisposition,
    if_none_match: Option<&str>,
    range_header: Option<&actix_web::http::header::HeaderValue>,
    audit_ctx: &AuditContext,
) -> Result<DownloadOutcome> {
    let file_id = file.id;
    let entity_name = file.name.clone();
    let details = audit_location_details_for_model(state, scope, &file).await;
    let has_range = range_header.is_some();
    let outcome = record_download_result(
        state,
        "authenticated",
        has_range,
        download_in_scope_with_range_header_and_file(
            state,
            scope,
            file_id,
            Some(file),
            if_none_match,
            range_header,
            disposition,
        ),
    )
    .await?;
    audit::log_with_details(
        state,
        audit_ctx,
        audit::AuditAction::FileDownload,
        crate::services::ops::audit::AuditEntityType::File,
        Some(file_id),
        Some(&entity_name),
        || details,
    )
    .await;
    Ok(outcome)
}

pub(crate) async fn audit_location_details_for_model(
    state: &impl SharedRuntimeState,
    scope: WorkspaceStorageScope,
    file: &file::Model,
) -> Option<serde_json::Value> {
    match file_path_for_audit(state, file).await {
        Ok(path) => Some(json!({
            "folder_id": file.folder_id,
            "path": path,
            "team_id": scope_team_id(scope),
        })),
        Err(error) => {
            tracing::warn!(
                file_id = file.id,
                "failed to build file audit location details: {error}"
            );
            None
        }
    }
}

pub(crate) async fn audit_transfer_details_for_models(
    state: &impl SharedRuntimeState,
    scope: WorkspaceStorageScope,
    source_file: &file::Model,
    target_file: &file::Model,
) -> Option<serde_json::Value> {
    let source_path = match file_path_for_audit(state, source_file).await {
        Ok(path) => path,
        Err(error) => {
            tracing::warn!(
                file_id = source_file.id,
                "failed to build source file audit path: {error}"
            );
            return None;
        }
    };
    let target_path = match file_path_for_audit(state, target_file).await {
        Ok(path) => path,
        Err(error) => {
            tracing::warn!(
                file_id = target_file.id,
                "failed to build target file audit path: {error}"
            );
            return None;
        }
    };
    Some(json!({
        "source_folder_id": source_file.folder_id,
        "source_path": source_path,
        "target_folder_id": target_file.folder_id,
        "target_path": target_path,
        "previous_name": source_file.name,
        "next_name": target_file.name,
        "team_id": scope_team_id(scope),
    }))
}

async fn file_path_for_audit(
    state: &impl SharedRuntimeState,
    file: &file::Model,
) -> Result<String> {
    let parent_path = folder_path_for_audit(state, file.folder_id).await?;
    Ok(join_audit_path(&parent_path, &file.name))
}

async fn folder_path_for_audit(
    state: &impl SharedRuntimeState,
    folder_id: Option<i64>,
) -> Result<String> {
    let Some(folder_id) = folder_id else {
        return Ok("/".to_string());
    };
    let mut paths =
        crate::services::files::folder::build_folder_paths(state.reader_db(), &[folder_id]).await?;
    paths
        .remove(&folder_id)
        .ok_or_else(|| AsterError::record_not_found(format!("folder #{folder_id} audit path")))
}

fn join_audit_path(parent_path: &str, name: &str) -> String {
    if parent_path == "/" {
        format!("/{name}")
    } else {
        format!("{parent_path}/{name}")
    }
}

fn scope_team_id(scope: WorkspaceStorageScope) -> Option<i64> {
    match scope {
        WorkspaceStorageScope::Personal { .. } => None,
        WorkspaceStorageScope::Team { team_id, .. } => Some(team_id),
    }
}

/// Records the download metric for a completed outcome under `source`.
pub fn record_download_metric(
    state: &impl SharedRuntimeState,
    source: &'static str,
    outcome: &DownloadOutcome,
) {
    state
        .metrics()
        .record_file_download(source, outcome.metrics_outcome(), outcome.has_range());
}

/// Records a generic download failure metric under `source`.
pub fn record_download_failure_metric(state: &impl SharedRuntimeState, source: &'static str) {
    state
        .metrics()
        .record_file_download(source, "failure", false);
}

/// Records a download failure metric classified by `reason`, so callers
/// that fail before an outcome exists still produce a useful label.
pub fn record_download_failure_metric_with_reason(
    state: &impl SharedRuntimeState,
    source: &'static str,
    reason: &'static str,
    has_range: bool,
) {
    state
        .metrics()
        .record_file_download(source, download_failure_outcome(reason), has_range);
}

/// Awaits a download future, stamps the transfer source onto stream
/// outcomes, and records the resulting download metric.
///
/// Failures are mapped to failure metrics and re-raised unchanged.
pub async fn record_download_result<Fut>(
    state: &impl SharedRuntimeState,
    source: &'static str,
    has_range: bool,
    fut: Fut,
) -> Result<DownloadOutcome>
where
    Fut: Future<Output = Result<DownloadOutcome>>,
{
    match fut.await {
        Ok(mut outcome) => {
            if let DownloadOutcome::Stream(stream) = &mut outcome {
                stream.transfer_source = match source {
                    "share" | "share_stream" => aster_drive_metrics::TransferSource::Share,
                    _ => aster_drive_metrics::TransferSource::File,
                };
            }
            record_download_metric(state, source, &outcome);
            Ok(outcome)
        }
        Err(error) => {
            record_download_failure_metric_with_reason(
                state,
                source,
                download_failure_reason(&error),
                has_range,
            );
            Err(error)
        }
    }
}

fn download_failure_reason(error: &AsterError) -> &'static str {
    if let Some(kind) = error.storage_error_kind() {
        return kind.as_str();
    }

    match error {
        AsterError::FileNotFound(_)
        | AsterError::RecordNotFound(_)
        | AsterError::ShareNotFound(_) => "not_found",
        AsterError::ShareExpired(_) => "expired",
        AsterError::SharePasswordRequired(_) => "password_required",
        AsterError::ShareDownloadLimit(_) => "download_limit",
        AsterError::AuthForbidden(_) | AsterError::AuthPendingActivation(_) => "forbidden",
        AsterError::AuthTokenMissing(_) => "token_missing",
        AsterError::AuthTokenExpired(_) => "token_expired",
        AsterError::AuthTokenInvalid(_) => "token_invalid",
        AsterError::ValidationError(_) => "validation",
        AsterError::RateLimited(_) => "rate_limited",
        AsterError::DatabaseConnection(_)
        | AsterError::DatabaseOperation(_)
        | AsterError::ConfigError(_)
        | AsterError::InternalError(_)
        | AsterError::MailNotConfigured(_)
        | AsterError::MailDeliveryFailed(_)
        | AsterError::AuthInvalidCredentials(_)
        | AsterError::ContactVerificationInvalid(_)
        | AsterError::ContactVerificationExpired(_)
        | AsterError::AuthMfaFailed(_)
        | AsterError::AuthRefreshTokenStale(_)
        | AsterError::FileTooLarge(_)
        | AsterError::FileTypeNotAllowed(_)
        | AsterError::FileUploadFailed(_)
        | AsterError::PayloadTooLarge(_)
        | AsterError::StoragePolicyNotFound(_)
        | AsterError::StorageDriverError(_)
        | AsterError::StorageQuotaExceeded(_)
        | AsterError::UnsupportedDriver(_)
        | AsterError::FolderNotFound(_)
        | AsterError::UploadSessionNotFound(_)
        | AsterError::UploadSessionExpired(_)
        | AsterError::ChunkUploadFailed(_)
        | AsterError::UploadAssemblyFailed(_)
        | AsterError::ThumbnailGenerationFailed(_)
        | AsterError::ResourceLocked(_)
        | AsterError::PreconditionFailed(_)
        | AsterError::UploadAssembling(_)
        | AsterError::AuthRefreshTokenReuseDetected(_)
        | AsterError::OperationResourceLimitExceeded(_)
        | AsterError::Conflict(_)
        | AsterError::UploadTargetCapacityInsufficient(_)
        | AsterError::UploadStagingCapacityInsufficient(_)
        | AsterError::ExternalAuthProviderUnavailable(_)
        | AsterError::ExternalAuthProviderInvalid(_)
        | AsterError::TaskInterrupted(_)
        | AsterError::ServiceUnavailable(_) => "error",
    }
}

fn download_failure_outcome(reason: &'static str) -> &'static str {
    match reason {
        "auth" => "failure:auth",
        "misconfigured" => "failure:misconfigured",
        "not_found" => "failure:not_found",
        "permission" => "failure:permission",
        "precondition" => "failure:precondition",
        "rate_limited" => "failure:rate_limited",
        "transient" => "failure:transient",
        "unsupported" => "failure:unsupported",
        "unknown" => "failure:unknown",
        "expired" => "failure:expired",
        "password_required" => "failure:password_required",
        "download_limit" => "failure:download_limit",
        "forbidden" => "failure:forbidden",
        "token_missing" => "failure:token_missing",
        "token_expired" => "failure:token_expired",
        "token_invalid" => "failure:token_invalid",
        "validation" => "failure:validation",
        "error" => "failure:error",
        _ => "failure:error",
    }
}
