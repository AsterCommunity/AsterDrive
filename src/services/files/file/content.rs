//! 文件服务子模块：`content`。

use actix_web::web::{Bytes, Payload};
use futures::StreamExt;
use tokio::io::{AsyncWriteExt, BufWriter};

use crate::api::api_error_code::ApiErrorCode;
use crate::errors::{
    AsterError, MapAsterErr, Result, file_upload_error_with_code, precondition_failed_with_code,
    validation_error_with_code,
};
use crate::runtime::PrimaryAppState;
use crate::services::{
    workspace::models::FileInfo,
    workspace::storage::{
        self, NewFileMode, StoreFromTempHints, StoreFromTempParams, WorkspaceStorageScope,
    },
};

use aster_forge_utils::numbers::usize_to_i64;

pub(crate) struct StreamedTempUpload {
    pub temp_path: String,
    pub size: i64,
    pub resolved_policy: Option<aster_drive_model::entities::storage_policy::Model>,
    pub precomputed_hash: Option<String>,
}

fn upload_temp_dir_create_failed(message: String) -> AsterError {
    file_upload_error_with_code(ApiErrorCode::UploadTempDirCreateFailed, message)
}

fn upload_temp_file_create_failed(message: String) -> AsterError {
    file_upload_error_with_code(ApiErrorCode::UploadTempFileCreateFailed, message)
}

fn upload_temp_file_write_failed(message: String) -> AsterError {
    file_upload_error_with_code(ApiErrorCode::UploadTempFileWriteFailed, message)
}

fn upload_temp_file_flush_failed(message: String) -> AsterError {
    file_upload_error_with_code(ApiErrorCode::UploadTempFileFlushFailed, message)
}

pub(crate) async fn stream_request_body_to_temp_upload(
    state: &PrimaryAppState,
    payload: &mut Payload,
    resolved_policy_hint: Option<aster_drive_model::entities::storage_policy::Model>,
    declared_size: Option<i64>,
    maximum_size: i64,
    source: aster_drive_metrics::TransferSource,
) -> Result<StreamedTempUpload> {
    let maximum_size = resolved_policy_hint
        .as_ref()
        .filter(|policy| policy.max_file_size > 0)
        .map_or(maximum_size, |policy| {
            maximum_size.min(policy.max_file_size)
        });
    if declared_size.is_some_and(|size| size > maximum_size) {
        return Err(AsterError::file_too_large(format!(
            "file size exceeds limit {maximum_size}"
        )));
    }
    let local_projection = resolved_policy_hint
        .as_ref()
        .map(|policy| {
            crate::storage::connectors::resolve_local_filesystem_projection(
                state.driver_registry().connectors(),
                policy,
            )
        })
        .transpose()?
        .flatten();
    let (temp_path, should_hash) = if let Some(local) = local_projection {
        let staging_token = aster_drive_storage::object_path::new_upload_staging_name();
        let staging_path =
            crate::storage::drivers::local::upload_staging_path(&local.base_path, &staging_token)
                .map_aster_err_ctx(
                "resolve local staging path",
                AsterError::storage_driver_error,
            )?;
        if let Some(parent) = staging_path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_aster_err(AsterError::storage_driver_error)?;
        }
        (
            staging_path.to_string_lossy().into_owned(),
            local.content_dedup,
        )
    } else {
        let temp_dir = &state.config().server.temp_dir;
        let runtime_temp_dir = aster_forge_utils::paths::runtime_temp_dir(temp_dir);
        let temp_path = aster_forge_utils::paths::runtime_temp_file_path(
            temp_dir,
            &uuid::Uuid::new_v4().to_string(),
        );
        tokio::fs::create_dir_all(&runtime_temp_dir)
            .await
            .map_aster_err_ctx("create temp dir", upload_temp_dir_create_failed)?;
        (temp_path, false)
    };

    let temp_file = tokio::fs::File::create(&temp_path)
        .await
        .map_aster_err_ctx("create temp", upload_temp_file_create_failed)?;
    let mut temp_file = BufWriter::new(temp_file);
    let mut size: i64 = 0;
    let mut hasher = should_hash.then(aster_forge_crypto::Sha256Hasher::new);

    let mut transfer = aster_drive_metrics::TransferGuard::new(
        state.metrics.clone(),
        aster_drive_metrics::TransferLabels {
            direction: aster_drive_metrics::TransferDirection::Ingress,
            source,
            mode: aster_drive_metrics::TransferMode::Stream,
        },
    );
    let write_result = async {
        while let Some(chunk) = payload.next().await {
            let chunk = chunk.map_aster_err_with(|| {
                validation_error_with_code(
                    ApiErrorCode::UploadRequestBodyReadFailed,
                    "failed to read request body",
                )
            })?;
            transfer.bytes(chunk.len() as u64);
            let projected = size
                .checked_add(usize_to_i64(chunk.len(), "request body chunk length")?)
                .ok_or_else(|| {
                    file_upload_error_with_code(
                        ApiErrorCode::UploadRequestBodySizeOverflow,
                        "accumulated request body size overflows i64",
                    )
                })?;
            if projected > maximum_size {
                return Err(AsterError::file_too_large(format!(
                    "file size exceeds limit {maximum_size}"
                )));
            }
            if let Some(hasher) = hasher.as_mut() {
                hasher.update(&chunk);
            }
            temp_file
                .write_all(&chunk)
                .await
                .map_aster_err_ctx("write temp", upload_temp_file_write_failed)?;
            size = projected;
        }
        temp_file
            .flush()
            .await
            .map_aster_err_ctx("flush temp", upload_temp_file_flush_failed)?;
        Ok::<(), AsterError>(())
    }
    .await;

    drop(temp_file);

    if let Err(error) = write_result {
        transfer.finish(aster_drive_metrics::TransferOutcome::Failure);
        aster_forge_utils::fs::cleanup_temp_file(&temp_path).await;
        return Err(error);
    }

    if let Some(declared_size) = declared_size
        && size != declared_size
    {
        transfer.finish(aster_drive_metrics::TransferOutcome::Failure);
        aster_forge_utils::fs::cleanup_temp_file(&temp_path).await;
        return Err(validation_error_with_code(
            ApiErrorCode::UploadRequestSizeMismatch,
            "request body length does not match declared size",
        ));
    }

    transfer.finish(aster_drive_metrics::TransferOutcome::Success);
    let precomputed_hash = hasher.map(aster_forge_crypto::Sha256Hasher::finalize_hex);

    Ok(StreamedTempUpload {
        temp_path,
        size,
        resolved_policy: resolved_policy_hint,
        precomputed_hash,
    })
}

/// 从临时文件存储 blob 并创建文件记录
///
/// 公共函数，REST upload 和 WebDAV flush 都调用。
/// - local 开启 `content_dedup` 时流式计算 sha256（不加载全文件到内存）
/// - 策略检查 + 配额检查 + 按策略决定是否做 blob 去重
/// - `put_file` 零拷贝（LocalDriver rename）
/// - 创建/覆盖文件记录
///
/// `existing_file_id`: Some 时覆盖现有文件，None 时新建
///
/// 返回创建/更新的文件记录。临时文件可能被 put_file rename 走，调用方不要依赖它存在。
pub struct StoreFromTempRequest<'a> {
    /// Target folder; `None` stores at the personal root.
    pub folder_id: Option<i64>,
    /// File name to create or overwrite; normalized to a unique name on create.
    pub filename: &'a str,
    /// Path of the uploaded temp file handed to the blob store.
    pub temp_path: &'a str,
    /// Size of the temp file in bytes; must match the actual blob length.
    pub size: i64,
    /// Existing file to overwrite; `None` creates a new file record.
    pub existing_file_id: Option<i64>,
    /// Lock holder credentials permitting mutation of a locked file.
    pub lock_credentials: crate::services::files::lock::LockMutationCredentials,
}

impl<'a> StoreFromTempRequest<'a> {
    /// Creates a create-new request without lock credentials.
    pub fn new(folder_id: Option<i64>, filename: &'a str, temp_path: &'a str, size: i64) -> Self {
        Self {
            folder_id,
            filename,
            temp_path,
            size,
            existing_file_id: None,
            lock_credentials: crate::services::files::lock::LockMutationCredentials::None,
        }
    }

    /// Marks the request as an overwrite of the given existing file.
    pub fn overwrite(mut self, existing_file_id: i64) -> Self {
        self.existing_file_id = Some(existing_file_id);
        self
    }

    /// Sets the lock holder allowed to mutate a locked file.
    pub fn with_lock_holder(mut self, user_id: i64) -> Self {
        self.lock_credentials =
            crate::services::files::lock::LockMutationCredentials::HolderUser(user_id);
        self
    }
}

/// Stores a blob from a temp file and creates a new file record in the
/// caller's personal workspace.
///
/// Thin wrapper over the shared `store_from_temp_internal` pipeline with
/// default constraints, unique-name resolution, and no lock holder.
pub async fn store_from_temp(
    state: &PrimaryAppState,
    user_id: i64,
    request: StoreFromTempRequest<'_>,
) -> Result<FileInfo> {
    storage::store_from_temp_internal(
        state,
        StoreFromTempParams {
            access_constraints: Default::default(),
            scope: WorkspaceStorageScope::Personal { user_id },
            folder_id: request.folder_id,
            filename: request.filename,
            temp_path: request.temp_path,
            size: request.size,
            existing_file_id: request.existing_file_id,
            lock_credentials: request.lock_credentials,
            file_precondition: None,
            expected_current_revision_id: None,
            expected_current_revision_etag: None,
        },
        StoreFromTempHints::default(),
        NewFileMode::ResolveUnique,
        true,
    )
    .await
    .map(Into::into)
}

pub(crate) async fn update_content_in_scope(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    file_id: i64,
    body: Bytes,
    if_match: Option<&str>,
    lock_credentials: crate::services::files::lock::LockMutationCredentials,
) -> Result<(aster_drive_model::entities::file::Model, String)> {
    let db = state.writer_db();
    tracing::debug!(
        scope = ?scope,
        file_id,
        content_size = body.len(),
        has_if_match = if_match.is_some(),
        "updating file content"
    );
    let f = storage::verify_file_access(state, scope, file_id).await?;
    let actor_username = storage::load_scope_actor_username_cached(state, scope).await?;

    let submitted = lock_credentials.submitted();
    crate::services::files::lock::enforce_file_mutation(db, &f, &submitted, state.clock()).await?;

    let expected_revision = if let Some(etag) = if_match {
        let expected = etag.trim_matches('"');
        let current =
            crate::db::repository::revision_repo::find_current_by_file_id(db, f.id).await?;
        if !expected.eq_ignore_ascii_case(&current.etag) {
            return Err(precondition_failed_with_code(
                ApiErrorCode::FileEtagMismatch,
                "file has been modified (ETag mismatch)",
            ));
        }
        Some(current.id)
    } else {
        None
    };
    let revision_etag = uuid::Uuid::new_v4().simple().to_string();

    let size = usize_to_i64(body.len(), "body length")?;
    let resolved_policy = storage::resolve_blob_policy_for_write(
        state,
        storage::BlobPolicyRequest {
            scope,
            folder_id: f.folder_id,
            folder_hint: None,
            filename: &f.name,
            file_size: size,
            mime_type: &f.mime_type,
            existing_file_id: Some(f.id),
        },
    )
    .await?
    .policy;
    let local_projection = crate::storage::connectors::resolve_local_filesystem_projection(
        state.driver_registry().connectors(),
        &resolved_policy,
    )?;
    let result = if let Some(local) = local_projection {
        let should_dedup = local.content_dedup;
        let staging_token = aster_drive_storage::object_path::new_upload_staging_name();
        let staging_path =
            crate::storage::drivers::local::upload_staging_path(&local.base_path, &staging_token)
                .map_aster_err_ctx(
                "resolve local staging path",
                AsterError::storage_driver_error,
            )?;
        if let Some(parent) = staging_path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_aster_err(AsterError::storage_driver_error)?;
        }
        tokio::fs::write(&staging_path, &body)
            .await
            .map_aster_err(AsterError::storage_driver_error)?;

        let precomputed_hash = should_dedup.then(|| {
            let mut hasher = aster_forge_crypto::Sha256Hasher::new();
            hasher.update(&body);
            hasher.finalize_hex()
        });
        let staging_path = staging_path.to_string_lossy().into_owned();
        let result = storage::store_from_temp_with_hints(
            state,
            StoreFromTempParams::new(scope, f.folder_id, &f.name, &staging_path, size)
                .overwrite(file_id)
                .with_lock_credentials(lock_credentials.clone())
                .with_expected_revision(expected_revision)
                .with_expected_revision_etag(if_match.map(|etag| etag.trim_matches('"'))),
            StoreFromTempHints {
                operation_context: storage::StorageOperationContext::default()
                    .with_content_edit()
                    .with_activity_source(
                        crate::services::workspace::activity::ActivitySource::Rest,
                    ),
                resolved_policy: Some(resolved_policy),
                precomputed_hash: precomputed_hash.as_deref(),
                actor_username: Some(&actor_username),
                revision_etag: Some(&revision_etag),
                ..Default::default()
            },
        )
        .await;
        aster_forge_utils::fs::cleanup_temp_file(&staging_path).await;
        result
    } else {
        let temp_dir = &state.config().server.temp_dir;
        let runtime_temp_dir = aster_forge_utils::paths::runtime_temp_dir(temp_dir);
        let temp_path = aster_forge_utils::paths::runtime_temp_file_path(
            temp_dir,
            &uuid::Uuid::new_v4().to_string(),
        );
        tokio::fs::create_dir_all(&runtime_temp_dir)
            .await
            .map_aster_err(AsterError::storage_driver_error)?;
        tokio::fs::write(&temp_path, &body)
            .await
            .map_aster_err(AsterError::storage_driver_error)?;

        let result = storage::store_from_temp_internal(
            state,
            StoreFromTempParams::new(scope, f.folder_id, &f.name, &temp_path, size)
                .overwrite(file_id)
                .with_lock_credentials(lock_credentials)
                .with_expected_revision(expected_revision)
                .with_expected_revision_etag(if_match.map(|etag| etag.trim_matches('"'))),
            StoreFromTempHints {
                operation_context: storage::StorageOperationContext::default()
                    .with_content_edit()
                    .with_activity_source(
                        crate::services::workspace::activity::ActivitySource::Rest,
                    ),
                actor_username: Some(&actor_username),
                revision_etag: Some(&revision_etag),
                ..Default::default()
            },
            NewFileMode::ResolveUnique,
            true,
        )
        .await;
        aster_forge_utils::fs::cleanup_temp_file(&temp_path).await;
        result
    };

    let updated = result?;
    tracing::debug!(
        scope = ?scope,
        file_id = updated.id,
        blob_id = updated.blob_id,
        size = updated.size,
        "updated file content"
    );
    Ok((updated, revision_etag))
}

#[expect(
    clippy::too_many_arguments,
    reason = "the file use case receives scope, body boundaries, preconditions and bounded observation source explicitly"
)]
pub(crate) async fn update_content_stream_in_scope(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    access_constraints: crate::services::workspace::scope::WorkspaceAccessConstraints,
    file_id: i64,
    payload: &mut Payload,
    declared_size: Option<i64>,
    if_match: Option<&str>,
    lock_credentials: crate::services::files::lock::LockMutationCredentials,
    transfer_source: aster_drive_metrics::TransferSource,
) -> Result<(aster_drive_model::entities::file::Model, String)> {
    let db = state.writer_db();
    tracing::debug!(
        scope = ?scope,
        file_id,
        declared_size,
        has_if_match = if_match.is_some(),
        "streaming file content update"
    );
    let f = storage::verify_file_access(state, scope, file_id).await?;
    let actor_username = storage::load_scope_actor_username_cached(state, scope).await?;

    let submitted = lock_credentials.submitted();
    crate::services::files::lock::enforce_file_mutation(db, &f, &submitted, state.clock()).await?;

    let expected_revision = if let Some(etag) = if_match {
        let expected = etag.trim_matches('"');
        let current =
            crate::db::repository::revision_repo::find_current_by_file_id(db, f.id).await?;
        if !expected.eq_ignore_ascii_case(&current.etag) {
            return Err(precondition_failed_with_code(
                ApiErrorCode::FileEtagMismatch,
                "file has been modified (ETag mismatch)",
            ));
        }
        Some(current.id)
    } else {
        None
    };
    let revision_etag = uuid::Uuid::new_v4().simple().to_string();

    let resolved_policy_hint = Some(
        storage::resolve_blob_policy_for_write(
            state,
            storage::BlobPolicyRequest {
                scope,
                folder_id: f.folder_id,
                folder_hint: None,
                filename: &f.name,
                file_size: declared_size.unwrap_or(0),
                mime_type: &f.mime_type,
                existing_file_id: Some(f.id),
            },
        )
        .await?
        .policy,
    );
    let streamed = stream_request_body_to_temp_upload(
        state,
        payload,
        resolved_policy_hint,
        declared_size,
        storage::ensure_blob_write_admission(
            &state.policy_snapshot,
            &storage::BlobPolicyRequest {
                scope,
                folder_id: f.folder_id,
                folder_hint: None,
                filename: &f.name,
                file_size: declared_size.unwrap_or(0),
                mime_type: &f.mime_type,
                existing_file_id: Some(f.id),
            },
        )?,
        transfer_source,
    )
    .await?;
    let StreamedTempUpload {
        temp_path,
        size,
        resolved_policy,
        precomputed_hash,
    } = streamed;

    let result = storage::store_from_temp_with_hints(
        state,
        StoreFromTempParams::new(scope, f.folder_id, &f.name, &temp_path, size)
            .with_access_constraints(access_constraints)
            .overwrite(file_id)
            .with_lock_credentials(lock_credentials)
            .with_expected_revision(expected_revision)
            .with_expected_revision_etag(if_match.map(|etag| etag.trim_matches('"'))),
        StoreFromTempHints {
            operation_context: storage::StorageOperationContext::default()
                .with_content_edit()
                .with_activity_source(match transfer_source {
                    aster_drive_metrics::TransferSource::Wopi => {
                        crate::services::workspace::activity::ActivitySource::Wopi
                    }
                    aster_drive_metrics::TransferSource::Webdav => {
                        crate::services::workspace::activity::ActivitySource::Webdav
                    }
                    aster_drive_metrics::TransferSource::File
                    | aster_drive_metrics::TransferSource::Share
                    | aster_drive_metrics::TransferSource::Remote => {
                        crate::services::workspace::activity::ActivitySource::Rest
                    }
                }),
            resolved_policy,
            precomputed_hash: precomputed_hash.as_deref(),
            actor_username: Some(&actor_username),
            revision_etag: Some(&revision_etag),
            ..Default::default()
        },
    )
    .await;
    aster_forge_utils::fs::cleanup_temp_file(&temp_path).await;

    let updated = result?;
    tracing::debug!(
        scope = ?scope,
        file_id = updated.id,
        blob_id = updated.blob_id,
        size = updated.size,
        "completed streamed file content update"
    );
    Ok((updated, revision_etag))
}

/// 覆盖文件内容（REST API 编辑入口）
///
/// 支持 ETag 乐观锁（If-Match）和权威资源锁校验。
/// 自动创建 revision。返回 (更新后的 file, 新 revision ETag)。
pub async fn update_content(
    state: &PrimaryAppState,
    file_id: i64,
    user_id: i64,
    body: Bytes,
    if_match: Option<&str>,
) -> Result<(FileInfo, String)> {
    update_content_in_scope(
        state,
        WorkspaceStorageScope::Personal { user_id },
        file_id,
        body,
        if_match,
        crate::services::files::lock::LockMutationCredentials::HolderUser(user_id),
    )
    .await
    .map(|(file, hash)| (file.into(), hash))
}
