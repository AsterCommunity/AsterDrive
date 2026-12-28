//! WebDAV 子模块：`file`。

use std::sync::Arc;

use bytes::Bytes;
use tokio::io::AsyncWriteExt;

use crate::errors::Result as AsterResult;
use crate::runtime::{PrimaryAppState, SharedRuntimeState};
use crate::services::ops::audit::{self, AuditContext};
use crate::services::workspace::storage::{self, WorkspaceStorageScope};
use aster_drive_storage::StorageDriver;
use aster_forge_utils::numbers::{i64_to_u64, u64_to_i64};

use aster_forge_webdav::ports::backend::{
    DavBackendError, DavBackendErrorKind, DavLockRefusal, DavWriteError, DavWriteHandle,
};

mod receive_limits;
use receive_limits::ReceiveLimits;

const RELAY_DIRECT_BUFFER_SIZE: usize = 64 * 1024;

/// WebDAV 顺序写句柄，按后端能力选择临时文件或直连流写入。
pub struct AsterDavWriteHandle {
    mode: WriteMode,
    limits: ReceiveLimits,
    failure: Option<DavBackendError>,
}

pub(crate) struct DavWriteOpenContext {
    pub(crate) scope: WorkspaceStorageScope,
    pub(crate) access_constraints: crate::services::workspace::scope::WorkspaceAccessConstraints,
    pub(crate) folder_id: Option<i64>,
    pub(crate) filename: String,
    pub(crate) existing_file_id: Option<i64>,
    pub(crate) declared_size: Option<u64>,
    pub(crate) payload_limit: u64,
    pub(crate) submitted_lock_tokens: Vec<String>,
    pub(crate) audit_ctx: AuditContext,
    pub(crate) file_precondition: Option<storage::FileWritePrecondition>,
    pub(crate) create: bool,
    pub(crate) create_new: bool,
}

impl std::fmt::Debug for AsterDavWriteHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.mode {
            WriteMode::Write {
                filename,
                temp_path,
                ..
            } => f
                .debug_struct("AsterDavWriteHandle::Write")
                .field("filename", filename)
                .field("temp_path", temp_path)
                .finish(),
            WriteMode::WriteDirect {
                filename,
                prepared_upload,
                ..
            } => f
                .debug_struct("AsterDavWriteHandle::WriteDirect")
                .field("filename", filename)
                .field(
                    "storage_path",
                    &prepared_upload
                        .as_ref()
                        .map(|prepared| prepared.storage_path().to_string()),
                )
                .finish(),
        }
    }
}

enum WriteMode {
    Write {
        state: PrimaryAppState,
        scope: WorkspaceStorageScope,
        access_constraints: crate::services::workspace::scope::WorkspaceAccessConstraints,
        folder_id: Option<i64>,
        filename: String,
        existing_file_id: Option<i64>,
        file_precondition: Option<storage::FileWritePrecondition>,
        submitted_lock_tokens: Vec<String>,
        audit_ctx: AuditContext,
        declared_size: Option<i64>,
        resolved_policy: Option<aster_drive_model::entities::storage_policy::Model>,
        file: Option<tokio::fs::File>,
        temp_path: String,
        hasher: Option<aster_forge_crypto::Sha256Hasher>,
        written: u64,
    },
    WriteDirect {
        state: PrimaryAppState,
        scope: WorkspaceStorageScope,
        access_constraints: crate::services::workspace::scope::WorkspaceAccessConstraints,
        folder_id: Option<i64>,
        filename: String,
        existing_file_id: Option<i64>,
        file_precondition: Option<storage::FileWritePrecondition>,
        submitted_lock_tokens: Vec<String>,
        audit_ctx: AuditContext,
        declared_size: i64,
        policy: aster_drive_model::entities::storage_policy::Model,
        driver: Arc<dyn StorageDriver>,
        prepared_upload: Option<storage::PreparedNonDedupBlobUpload>,
        writer: Option<tokio::io::DuplexStream>,
        upload_task: Option<tokio::task::JoinHandle<AsterResult<String>>>,
        written: u64,
    },
}

impl AsterDavWriteHandle {
    /// 创建写模式文件（持有临时文件句柄）
    pub async fn for_write(
        state: PrimaryAppState,
        user_id: i64,
        folder_id: Option<i64>,
        filename: String,
        existing_file_id: Option<i64>,
        declared_size: Option<u64>,
    ) -> Result<Self, DavBackendError> {
        let payload_limit = state.config.webdav.payload_limit;
        Self::for_write_with_audit(
            state,
            DavWriteOpenContext {
                scope: WorkspaceStorageScope::Personal { user_id },
                access_constraints: Default::default(),
                folder_id,
                filename,
                existing_file_id,
                declared_size,
                payload_limit,
                submitted_lock_tokens: Vec::new(),
                file_precondition: None,
                create: true,
                create_new: false,
                audit_ctx: AuditContext {
                    user_id,
                    ip_address: None,
                    user_agent: None,
                },
            },
        )
        .await
    }

    pub(crate) async fn for_write_with_audit(
        state: PrimaryAppState,
        context: DavWriteOpenContext,
    ) -> Result<Self, DavBackendError> {
        let DavWriteOpenContext {
            scope,
            access_constraints,
            folder_id,
            filename,
            existing_file_id,
            declared_size,
            payload_limit,
            submitted_lock_tokens,
            audit_ctx,
            file_precondition,
            create,
            create_new,
        } = context;
        if create_new && existing_file_id.is_some() {
            return Err(DavBackendError::new(DavBackendErrorKind::AlreadyExists));
        }
        if !create && !create_new && existing_file_id.is_none() {
            return Err(DavBackendError::new(DavBackendErrorKind::NotFound));
        }
        let declared_size = declared_size
            .map(i64::try_from)
            .transpose()
            .map_err(|_| DavBackendError::new(DavBackendErrorKind::PayloadTooLarge))?;
        let filename = aster_forge_validation::filename::normalize_validate_name(&filename)
            .map_err(|_| DavBackendError::new(DavBackendErrorKind::InvalidInput))?;
        let mime_type = mime_guess::from_path(&filename)
            .first_or_octet_stream()
            .to_string();
        let policy_limit = storage::resolve_blob_write_size_limit(
            &state,
            storage::BlobPolicyRequest {
                scope,
                folder_id,
                folder_hint: None,
                filename: &filename,
                file_size: 0,
                mime_type: &mime_type,
                existing_file_id,
            },
        )
        .await
        .map_err(super::to_backend_error)?;
        let (used, quota) = storage::load_storage_limits(&state, scope)
            .await
            .map_err(super::to_backend_error)?;
        let limits = ReceiveLimits::new(payload_limit, policy_limit, used, quota)?;
        if let Some(size) = declared_size {
            limits.validate(declared_size_u64(size)?, None)?;
        }
        let resolved_policy = if existing_file_id.is_some() || declared_size.is_some() {
            Some(
                storage::resolve_blob_policy_for_write(
                    &state,
                    storage::BlobPolicyRequest {
                        scope,
                        folder_id,
                        folder_hint: None,
                        filename: &filename,
                        file_size: declared_size.unwrap_or(0),
                        mime_type: &mime_type,
                        existing_file_id,
                    },
                )
                .await
                .map_err(super::to_backend_error)?,
            )
        } else {
            None
        };
        let (file, temp_path, resolved_policy, hasher) = if let Some(size_hint) = declared_size {
            let policy = resolved_policy
                .as_ref()
                .map(|resolution| resolution.policy.clone())
                .ok_or(DavBackendError::new(DavBackendErrorKind::Internal))?;

            if let Some(local) = crate::storage::connectors::resolve_local_filesystem_projection(
                state.driver_registry().connectors(),
                &policy,
            )
            .map_err(|_| DavBackendError::new(DavBackendErrorKind::Internal))?
            {
                let staging_token = aster_drive_storage::object_path::new_upload_staging_name();
                let staging_path = crate::storage::drivers::local::upload_staging_path(
                    &local.base_path,
                    &staging_token,
                )
                .map_err(|_| DavBackendError::new(DavBackendErrorKind::Internal))?;
                if let Some(parent) = staging_path.parent() {
                    tokio::fs::create_dir_all(parent)
                        .await
                        .map_err(|_| DavBackendError::new(DavBackendErrorKind::Internal))?;
                }
                let file = tokio::fs::File::create(&staging_path)
                    .await
                    .map_err(|_| DavBackendError::new(DavBackendErrorKind::Internal))?;
                let hasher = local
                    .content_dedup
                    .then(aster_forge_crypto::Sha256Hasher::new);

                (
                    file,
                    staging_path.to_string_lossy().into_owned(),
                    Some(policy),
                    hasher,
                )
            } else if is_unconditional_write(file_precondition)
                && storage::streaming_direct_upload_eligible(
                    state.driver_registry().connectors(),
                    &policy,
                    size_hint,
                )
                .map_err(|error| streaming_direct_eligibility_error(&policy, &error))?
            {
                let driver = state
                    .driver_registry
                    .get_driver(&policy)
                    .map_err(|_| DavBackendError::new(DavBackendErrorKind::Internal))?;
                let _stream_driver = driver
                    .extensions()
                    .stream_upload
                    .ok_or(DavBackendError::new(DavBackendErrorKind::Internal))?;
                let prepared_upload = storage::prepare_non_dedup_blob_upload(
                    state.driver_registry().connectors(),
                    &policy,
                    size_hint,
                    Some(&filename),
                )
                .map_err(|error| {
                    tracing::warn!(
                        policy_id = policy.id,
                        connector_id = %policy.connector_id,
                        "failed to prepare WebDAV direct blob upload: {error}"
                    );
                    DavBackendError::new(DavBackendErrorKind::Internal)
                })?;
                let storage_path = prepared_upload.storage_path().to_string();
                let (writer, reader) = tokio::io::duplex(RELAY_DIRECT_BUFFER_SIZE);
                let driver_for_task = driver.clone();
                let storage_path_clone = storage_path.clone();
                let size_clone = size_hint;
                let upload_task = tokio::spawn(async move {
                    let Some(stream_driver) = driver_for_task.extensions().stream_upload else {
                        return Err(crate::errors::AsterError::storage_driver_error(
                            "stream upload driver is not available",
                        ));
                    };
                    stream_driver
                        .put_reader(&storage_path_clone, Box::new(reader), size_clone)
                        .await
                        .map_err(crate::errors::AsterError::from)
                });

                return Ok(Self {
                    limits,
                    failure: None,
                    mode: WriteMode::WriteDirect {
                        state,
                        scope,
                        access_constraints,
                        folder_id,
                        filename,
                        existing_file_id,
                        file_precondition,
                        submitted_lock_tokens,
                        audit_ctx,
                        declared_size: size_hint,
                        policy,
                        driver,
                        prepared_upload: Some(prepared_upload),
                        writer: Some(writer),
                        upload_task: Some(upload_task),
                        written: 0,
                    },
                });
            } else {
                let (file, temp_path) = Self::create_upload_temp_file(&state).await?;
                (file, temp_path, None, None)
            }
        } else {
            let (file, temp_path) = Self::create_upload_temp_file(&state).await?;
            (
                file,
                temp_path,
                resolved_policy.map(|resolution| resolution.policy),
                None,
            )
        };

        Ok(Self {
            limits,
            failure: None,
            mode: WriteMode::Write {
                state,
                scope,
                access_constraints,
                folder_id,
                filename,
                existing_file_id,
                file_precondition,
                submitted_lock_tokens,
                audit_ctx,
                declared_size,
                resolved_policy,
                file: Some(file),
                temp_path,
                hasher,
                written: 0,
            },
        })
    }

    async fn create_upload_temp_file(
        state: &impl SharedRuntimeState,
    ) -> Result<(tokio::fs::File, String), DavBackendError> {
        let upload_temp_dir = state.config().server.upload_temp_dir.clone();
        let temp_path = aster_forge_utils::paths::join_path(
            &upload_temp_dir,
            &format!("webdav-{}.upload", uuid::Uuid::new_v4()),
        );
        tokio::fs::create_dir_all(&upload_temp_dir)
            .await
            .map_err(|_| DavBackendError::new(DavBackendErrorKind::Internal))?;
        let file = tokio::fs::File::create(&temp_path)
            .await
            .map_err(|_| DavBackendError::new(DavBackendErrorKind::Internal))?;
        Ok((file, temp_path))
    }

    async fn cleanup(&mut self) {
        match &mut self.mode {
            WriteMode::Write {
                file, temp_path, ..
            } => {
                drop(file.take());
                aster_forge_utils::fs::cleanup_temp_file(&*temp_path).await;
                temp_path.clear();
            }
            WriteMode::WriteDirect {
                writer,
                upload_task,
                prepared_upload,
                driver,
                ..
            } => {
                drop(writer.take());
                if upload_task.is_some() || prepared_upload.is_some() {
                    let cleanup = Self::spawn_direct_cleanup(
                        driver.clone(),
                        upload_task.take(),
                        prepared_upload.take(),
                    );
                    if let Err(error) = cleanup.await {
                        tracing::warn!(%error, "WebDAV direct cleanup task failed");
                    }
                }
            }
        }
    }

    // Own the upload and object cleanup in a task: dropping an in-flight abort/write future
    // must not detach the upload before its partial object can be removed.
    fn spawn_direct_cleanup(
        driver: Arc<dyn StorageDriver>,
        upload_task: Option<tokio::task::JoinHandle<AsterResult<String>>>,
        prepared_upload: Option<storage::PreparedNonDedupBlobUpload>,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            if let Some(upload_task) = upload_task
                && let Err(error) = upload_task.await
            {
                tracing::warn!(%error, "failed to join cancelled WebDAV direct upload");
            }
            if let Some(prepared_upload) = prepared_upload {
                storage::cleanup_preuploaded_blob_upload(
                    driver.as_ref(),
                    &prepared_upload,
                    "cancelled WebDAV direct upload",
                )
                .await;
            }
        })
    }

    /// 清理临时文件（best-effort，异步后台执行）
    fn cleanup_temp(temp_path: &str) {
        let path = temp_path.to_string();
        tokio::spawn(async move {
            aster_forge_utils::fs::cleanup_temp_file(&path).await;
        });
    }
}

/// The audit action of the content just stored: an upload when the current revision was
/// created, an edit when it overwrote an existing file. Read from the committed revision so
/// an unconditional write reports whichever outcome its transaction reached.
async fn stored_content_audit_action(state: &PrimaryAppState, file_id: i64) -> audit::AuditAction {
    match crate::db::repository::revision_repo::find_current_by_file_id(state.writer_db(), file_id)
        .await
    {
        Ok(revision)
            if revision.reason
                == crate::db::repository::revision_repo::RevisionReason::Overwrite.as_str() =>
        {
            audit::AuditAction::FileEdit
        }
        _ => audit::AuditAction::FileUpload,
    }
}

/// Whether the write mode is an unconditional replacement, whose target is resolved in the
/// committing transaction.
fn is_unconditional_write(precondition: Option<storage::FileWritePrecondition>) -> bool {
    matches!(
        precondition,
        Some(storage::FileWritePrecondition::ReplaceOrCreate) | None
    )
}

fn streaming_direct_eligibility_error(
    policy: &aster_drive_model::entities::storage_policy::Model,
    error: &crate::errors::AsterError,
) -> DavBackendError {
    tracing::warn!(
        policy_id = policy.id,
        connector_id = %policy.connector_id,
        error = %error,
        "failed to resolve WebDAV streaming direct upload eligibility"
    );
    DavBackendError::new(DavBackendErrorKind::Internal)
}

fn declared_size_u64(value: i64) -> Result<u64, DavBackendError> {
    i64_to_u64(value, "webdav declared_size")
        .map_err(|_| DavBackendError::new(DavBackendErrorKind::Internal))
}

fn written_size_i64(value: u64) -> Result<i64, DavBackendError> {
    u64_to_i64(value, "webdav written bytes")
        .map_err(|_| DavBackendError::new(DavBackendErrorKind::Internal))
}

impl Drop for AsterDavWriteHandle {
    fn drop(&mut self) {
        let temp_path = match &self.mode {
            WriteMode::Write { temp_path, .. } => temp_path.clone(),
            WriteMode::WriteDirect { .. } => String::new(),
        };
        if !temp_path.is_empty() {
            Self::cleanup_temp(&temp_path);
        }

        if let WriteMode::WriteDirect {
            writer,
            upload_task,
            prepared_upload,
            driver,
            ..
        } = &mut self.mode
        {
            drop(writer.take());
            if upload_task.is_some() || prepared_upload.is_some() {
                Self::spawn_direct_cleanup(
                    driver.clone(),
                    upload_task.take(),
                    prepared_upload.take(),
                );
            }
        }
    }
}

impl DavWriteHandle for AsterDavWriteHandle {
    async fn write_bytes(&mut self, buf: Bytes) -> Result<(), DavBackendError> {
        if let Some(error) = self.failure.clone() {
            return Err(error);
        }
        let (written, declared) = match &self.mode {
            WriteMode::Write {
                written,
                declared_size,
                ..
            } => (*written, *declared_size),
            WriteMode::WriteDirect {
                written,
                declared_size,
                ..
            } => (*written, Some(*declared_size)),
        };
        let result: Result<(), DavBackendError> = async {
            // Validate before hashing, file I/O or passing bytes to a remote driver.
            let next_written = self.limits.next_size(written, buf.len(), declared)?;
            match &mut self.mode {
                WriteMode::Write {
                    file,
                    written,
                    hasher,
                    ..
                } => {
                    file.as_mut()
                        .ok_or(DavBackendError::new(DavBackendErrorKind::Internal))?
                        .write_all(&buf)
                        .await
                        .map_err(|_| DavBackendError::new(DavBackendErrorKind::Internal))?;
                    if let Some(hasher) = hasher {
                        hasher.update(&buf);
                    }
                    *written = next_written;
                }
                WriteMode::WriteDirect {
                    writer, written, ..
                } => {
                    writer
                        .as_mut()
                        .ok_or(DavBackendError::new(DavBackendErrorKind::Internal))?
                        .write_all(&buf)
                        .await
                        .map_err(|_| DavBackendError::new(DavBackendErrorKind::Internal))?;
                    *written = next_written;
                }
            }
            Ok(())
        }
        .await;
        if let Err(error) = &result {
            self.failure = Some(error.clone());
            self.cleanup().await;
        }
        result
    }

    async fn finish(mut self) -> Result<(), DavWriteError> {
        if let Some(error) = self.failure.clone() {
            return Err(DavWriteError::Backend(error));
        }
        let result: Result<(), DavWriteError> = match &mut self.mode {
            WriteMode::Write {
                state,
                scope,
                access_constraints,
                folder_id,
                filename,
                existing_file_id,
                file_precondition,
                submitted_lock_tokens,
                audit_ctx,
                declared_size,
                resolved_policy,
                file,
                temp_path,
                hasher,
                written,
                ..
            } => {
                file.as_mut()
                    .ok_or(DavBackendError::new(DavBackendErrorKind::Internal))?
                    .flush()
                    .await
                    .map_err(|_| DavBackendError::new(DavBackendErrorKind::Internal))?;
                drop(file.take());

                let written_size = written_size_i64(*written)?;
                if let Some(expected_size) = declared_size
                    && *expected_size != written_size
                {
                    tracing::warn!(
                        expected_size,
                        written_size,
                        filename,
                        "WebDAV upload size mismatch"
                    );
                    return Err(DavBackendError::new(DavBackendErrorKind::InvalidInput).into());
                }
                let precomputed_hash = hasher
                    .take()
                    .map(aster_forge_crypto::Sha256Hasher::finalize_hex);
                let resolved_policy_hint = resolved_policy
                    .clone()
                    .filter(|_| declared_size == &Some(written_size));

                aster_forge_db::pause_point!("webdav.put.before_final_transaction");
                let stored = storage::store_from_temp_with_hints(
                    state,
                    storage::StoreFromTempParams {
                        access_constraints: access_constraints.clone(),
                        scope: *scope,
                        folder_id: *folder_id,
                        filename,
                        temp_path,
                        size: written_size,
                        existing_file_id: *existing_file_id,
                        lock_credentials:
                            crate::services::files::lock::LockMutationCredentials::SubmittedTokens(
                                submitted_lock_tokens.clone(),
                            ),
                        file_precondition: *file_precondition,
                        expected_current_revision_id: None,
                        expected_current_revision_etag: None,
                    },
                    storage::StoreFromTempHints {
                        operation_context: storage::StorageOperationContext::default()
                            .with_activity_source(
                                crate::services::workspace::activity::ActivitySource::Webdav,
                            ),
                        resolved_policy: resolved_policy_hint,
                        precomputed_hash: precomputed_hash.as_deref(),
                        actor_username: None,
                        complete_upload_id: None,
                        ..Default::default()
                    },
                )
                .await
                .map_err(map_store_error_to_write)?;
                let audit_action = stored_content_audit_action(state, stored.id).await;
                let details = crate::services::files::file::audit_location_details_for_model(
                    state, *scope, &stored,
                )
                .await;
                audit::log_with_details(
                    state,
                    audit_ctx,
                    audit_action,
                    crate::services::ops::audit::AuditEntityType::File,
                    Some(stored.id),
                    Some(&stored.name),
                    || details.clone(),
                )
                .await;
                temp_path.clear();

                Ok(())
            }
            WriteMode::WriteDirect {
                state,
                scope,
                access_constraints,
                folder_id,
                filename,
                existing_file_id,
                file_precondition,
                submitted_lock_tokens,
                audit_ctx,
                declared_size,
                policy,
                driver,
                prepared_upload,
                writer,
                upload_task,
                written,
                ..
            } => {
                writer
                    .take()
                    .ok_or(DavBackendError::new(DavBackendErrorKind::Internal))?
                    .shutdown()
                    .await
                    .map_err(|_| DavBackendError::new(DavBackendErrorKind::Internal))?;

                let upload_result = upload_task
                    .as_mut()
                    .ok_or(DavBackendError::new(DavBackendErrorKind::Internal))?
                    .await;
                upload_task.take();
                let upload_result = upload_result
                    .map_err(|_| DavBackendError::new(DavBackendErrorKind::Internal))?;
                if let Err(error) = upload_result {
                    if let Some(prepared_upload) = prepared_upload.take() {
                        storage::cleanup_preuploaded_blob_upload(
                            driver.as_ref(),
                            &prepared_upload,
                            "WebDAV direct upload error",
                        )
                        .await;
                    }
                    return Err(map_store_error_to_write(error));
                }

                if *written != declared_size_u64(*declared_size)? {
                    if let Some(prepared_upload) = prepared_upload.take() {
                        storage::cleanup_preuploaded_blob_upload(
                            driver.as_ref(),
                            &prepared_upload,
                            "WebDAV direct upload size mismatch",
                        )
                        .await;
                    }
                    return Err(DavBackendError::new(DavBackendErrorKind::InvalidInput).into());
                }

                let prepared_upload = prepared_upload
                    .take()
                    .ok_or(DavBackendError::new(DavBackendErrorKind::Internal))?;
                aster_forge_db::pause_point!("webdav.put.before_final_transaction");
                let stored = storage::store_preuploaded_nondedup(
                    state,
                    storage::StorePreuploadedNondedupParams {
                        access_constraints: access_constraints.clone(),
                        activity_source:
                            crate::services::workspace::activity::ActivitySource::Webdav,
                        scope: *scope,
                        folder_id: *folder_id,
                        filename,
                        mime_type: None,
                        size: *declared_size,
                        existing_file_id: *existing_file_id,
                        replace_existing_by_name: matches!(
                            file_precondition,
                            Some(storage::FileWritePrecondition::ReplaceOrCreate)
                        ),
                        lock_credentials:
                            crate::services::files::lock::LockMutationCredentials::SubmittedTokens(
                                submitted_lock_tokens.clone(),
                            ),
                        policy,
                        preuploaded_blob: prepared_upload,
                        actor_username: None,
                        complete_upload_id: None,
                    },
                )
                .await
                .map_err(map_store_error_to_write)?;
                let audit_action = stored_content_audit_action(state, stored.id).await;
                let details = crate::services::files::file::audit_location_details_for_model(
                    state, *scope, &stored,
                )
                .await;
                audit::log_with_details(
                    state,
                    audit_ctx,
                    audit_action,
                    crate::services::ops::audit::AuditEntityType::File,
                    Some(stored.id),
                    Some(&stored.name),
                    || details.clone(),
                )
                .await;

                Ok(())
            }
        };
        result
    }

    async fn abort(mut self) -> Result<(), DavBackendError> {
        self.cleanup().await;
        Ok(())
    }
}

fn map_store_error_to_write(error: crate::errors::AsterError) -> DavWriteError {
    tracing::warn!("WebDAV store failed: {error}");
    match error {
        crate::errors::AsterError::PreconditionFailed(_) => DavWriteError::PreconditionFailed,
        crate::errors::AsterError::FolderNotFound(_) => {
            DavWriteError::Backend(DavBackendError::new(DavBackendErrorKind::Conflict))
        }
        crate::errors::AsterError::ResourceLocked(_) => {
            DavWriteError::Locked(DavLockRefusal::NotUsable {
                lock_root: aster_forge_webdav::path::DavPath::root(),
                checked: None,
            })
        }
        error @ crate::errors::AsterError::DatabaseConnection(_)
        | error @ crate::errors::AsterError::DatabaseOperation(_)
        | error @ crate::errors::AsterError::ConfigError(_)
        | error @ crate::errors::AsterError::InternalError(_)
        | error @ crate::errors::AsterError::ValidationError(_)
        | error @ crate::errors::AsterError::RecordNotFound(_)
        | error @ crate::errors::AsterError::RateLimited(_)
        | error @ crate::errors::AsterError::MailNotConfigured(_)
        | error @ crate::errors::AsterError::MailDeliveryFailed(_)
        | error @ crate::errors::AsterError::AuthInvalidCredentials(_)
        | error @ crate::errors::AsterError::AuthTokenExpired(_)
        | error @ crate::errors::AsterError::AuthTokenInvalid(_)
        | error @ crate::errors::AsterError::AuthForbidden(_)
        | error @ crate::errors::AsterError::AuthPendingActivation(_)
        | error @ crate::errors::AsterError::ContactVerificationInvalid(_)
        | error @ crate::errors::AsterError::ContactVerificationExpired(_)
        | error @ crate::errors::AsterError::AuthTokenMissing(_)
        | error @ crate::errors::AsterError::AuthMfaFailed(_)
        | error @ crate::errors::AsterError::AuthRefreshTokenStale(_)
        | error @ crate::errors::AsterError::FileNotFound(_)
        | error @ crate::errors::AsterError::FileTooLarge(_)
        | error @ crate::errors::AsterError::FileTypeNotAllowed(_)
        | error @ crate::errors::AsterError::FileUploadFailed(_)
        | error @ crate::errors::AsterError::PayloadTooLarge(_)
        | error @ crate::errors::AsterError::StoragePolicyNotFound(_)
        | error @ crate::errors::AsterError::StorageDriverError(_)
        | error @ crate::errors::AsterError::StorageQuotaExceeded(_)
        | error @ crate::errors::AsterError::UnsupportedDriver(_)
        | error @ crate::errors::AsterError::ShareNotFound(_)
        | error @ crate::errors::AsterError::ShareExpired(_)
        | error @ crate::errors::AsterError::SharePasswordRequired(_)
        | error @ crate::errors::AsterError::ShareDownloadLimit(_)
        | error @ crate::errors::AsterError::UploadSessionNotFound(_)
        | error @ crate::errors::AsterError::UploadSessionExpired(_)
        | error @ crate::errors::AsterError::ChunkUploadFailed(_)
        | error @ crate::errors::AsterError::UploadAssemblyFailed(_)
        | error @ crate::errors::AsterError::ThumbnailGenerationFailed(_)
        | error @ crate::errors::AsterError::UploadAssembling(_)
        | error @ crate::errors::AsterError::AuthRefreshTokenReuseDetected(_)
        | error @ crate::errors::AsterError::OperationResourceLimitExceeded(_)
        | error @ crate::errors::AsterError::Conflict(_)
        | error @ crate::errors::AsterError::UploadTargetCapacityInsufficient(_)
        | error @ crate::errors::AsterError::UploadStagingCapacityInsufficient(_)
        | error @ crate::errors::AsterError::ExternalAuthProviderUnavailable(_)
        | error @ crate::errors::AsterError::ExternalAuthProviderInvalid(_)
        | error @ crate::errors::AsterError::TaskInterrupted(_)
        | error @ crate::errors::AsterError::ServiceUnavailable(_) => {
            DavWriteError::Backend(super::to_backend_error(error))
        }
    }
}

#[cfg(test)]
mod tests;
