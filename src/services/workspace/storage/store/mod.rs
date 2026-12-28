//! 工作空间存储服务子模块：`store`。

mod empty;
pub(crate) mod from_temp;
mod preuploaded_contract;

use aster_forge_db::clock::WaitBound;
use chrono::{Duration, Utc};
use sea_orm::{ActiveModelTrait, DbBackend, Set};

use crate::api::api_error_code::ApiErrorCode;
use crate::db::repository::{file_create_idempotency_repo, file_repo};
use crate::errors::{AsterError, Result, precondition_failed_with_code};
use crate::runtime::PrimaryAppState;
use crate::services::commit_effects::StorageCommitEffects;
use crate::services::events::storage_change;
use aster_drive_model::entities::{file, file_blob};

use super::{
    BlobPolicyRequest, CreateFileFromBlobParams, NewFileMode, NewFileNameMode, ParsedUploadPath,
    PreparedNonDedupBlobUpload, WorkspaceStorageScope, check_quota,
    cleanup_preuploaded_blob_upload, create_file_from_blob, ensure_upload_parent_path_on,
    lock_folder_access_on, lock_storage_usage, persist_preuploaded_blob,
    resolve_verified_folder_policy_hint_on, update_storage_used, verify_file_access,
};

#[derive(Clone, Copy)]
pub(crate) enum FileWritePrecondition {
    Missing,
    Existing(FileWriteSnapshot),
    /// No condition: replace the file currently at `(folder_id, filename)` if one exists,
    /// otherwise create it. The target is resolved by name inside the committing transaction,
    /// so a write that started while the file was absent still replaces a file that appeared
    /// meanwhile, and one that started on an existing file recreates it after a delete.
    ReplaceOrCreate,
}

#[derive(Clone, Copy)]
pub(crate) struct FileWriteSnapshot {
    id: i64,
    blob_id: i64,
    size: i64,
    updated_at: chrono::DateTime<Utc>,
}

impl FileWritePrecondition {
    pub(crate) fn existing(file: &file::Model) -> Self {
        Self::Existing(FileWriteSnapshot {
            id: file.id,
            blob_id: file.blob_id,
            size: file.size,
            updated_at: file.updated_at,
        })
    }
}

/// Resolves the live file an unconditional write replaces, inside its committing transaction.
///
/// The write has no precondition, so it targets whatever file holds `(folder_id, filename)` when
/// the transaction commits: one that appeared while the body streamed is replaced, one that was
/// deleted is created again. The row is read with a row lock so the overwrite sees a stable
/// version.
///
/// The parent folder must still be live when the write commits too. Forge answers a PUT below a
/// missing parent with 409, and the parent can disappear while the body streams.
pub(super) async fn resolve_unconditional_write_target<
    C: aster_forge_db::transaction::InTransaction,
>(
    txn: &C,
    scope: WorkspaceStorageScope,
    folder_id: Option<i64>,
    filename: &str,
) -> Result<Option<file::Model>> {
    if let Some(folder_id) = folder_id {
        let folder = crate::db::repository::folder_repo::find_by_id(txn, folder_id)
            .await
            .map_err(|_| AsterError::conflict("target parent folder no longer exists"))?;
        crate::services::workspace::scope::ensure_active_folder_scope(&folder, scope)
            .map_err(|_| AsterError::conflict("target parent folder no longer exists"))?;
    }
    let found = match scope {
        WorkspaceStorageScope::Personal { user_id } => {
            file_repo::find_by_name_in_folder(txn, user_id, folder_id, filename).await?
        }
        WorkspaceStorageScope::Team { team_id, .. } => {
            file_repo::find_by_name_in_team_folder(txn, team_id, folder_id, filename).await?
        }
    };
    let Some(file) = found else {
        return Ok(None);
    };
    let locked = file_repo::lock_by_id(txn, file.id).await?;
    Ok((locked.deleted_at.is_none()).then_some(locked))
}

pub(crate) use empty::{EmptyFileNameMode, PreparedEmptyFile, publish_empty_file_created};
use preuploaded_contract::{
    VerifiedPreuploadedNondedupStoreBlob, cleanup_verified_preuploaded_nondedup_store_blob,
};

const FILE_CREATE_IDEMPOTENCY_RETENTION: Duration = Duration::hours(24);

#[derive(Clone)]
pub(crate) struct StoreFromTempParams<'a> {
    pub scope: WorkspaceStorageScope,
    pub access_constraints: crate::services::workspace::scope::WorkspaceAccessConstraints,
    pub folder_id: Option<i64>,
    pub filename: &'a str,
    pub temp_path: &'a str,
    pub size: i64,
    pub existing_file_id: Option<i64>,
    pub lock_credentials: crate::services::files::lock::LockMutationCredentials,
    pub file_precondition: Option<FileWritePrecondition>,
    pub expected_current_revision_id: Option<i64>,
    pub expected_current_revision_etag: Option<String>,
}

impl<'a> StoreFromTempParams<'a> {
    pub(crate) fn new(
        scope: WorkspaceStorageScope,
        folder_id: Option<i64>,
        filename: &'a str,
        temp_path: &'a str,
        size: i64,
    ) -> Self {
        Self {
            scope,
            access_constraints: Default::default(),
            folder_id,
            filename,
            temp_path,
            size,
            existing_file_id: None,
            lock_credentials: crate::services::files::lock::LockMutationCredentials::None,
            file_precondition: None,
            expected_current_revision_id: None,
            expected_current_revision_etag: None,
        }
    }

    /// 长流的认证依据必须传入最终发布，不能重新退化成无约束的 actor ID。
    pub(crate) fn with_access_constraints(
        mut self,
        constraints: crate::services::workspace::scope::WorkspaceAccessConstraints,
    ) -> Self {
        self.access_constraints = constraints;
        self
    }

    pub(crate) fn overwrite(mut self, existing_file_id: i64) -> Self {
        self.existing_file_id = Some(existing_file_id);
        self
    }

    pub(crate) fn with_lock_credentials(
        mut self,
        credentials: crate::services::files::lock::LockMutationCredentials,
    ) -> Self {
        self.lock_credentials = credentials;
        self
    }

    pub(crate) fn with_expected_revision(mut self, revision_id: Option<i64>) -> Self {
        self.expected_current_revision_id = revision_id;
        self
    }

    pub(crate) fn with_expected_revision_etag(mut self, etag: Option<&str>) -> Self {
        self.expected_current_revision_etag = etag.map(ToOwned::to_owned);
        self
    }
}

#[derive(Clone, Default)]
pub(crate) struct StoreFromTempHints<'a> {
    pub task_publication:
        Option<crate::db::repository::task_resource_publication_repo::TaskResourcePublication>,
    pub resolved_policy: Option<aster_drive_model::entities::storage_policy::Model>,
    pub precomputed_hash: Option<&'a str>,
    pub actor_username: Option<&'a str>,
    pub operation_context: crate::services::workspace::storage::StorageOperationContext,
    pub revision_etag: Option<&'a str>,
    pub mime_type: Option<&'a str>,
    pub complete_upload_id: Option<&'a str>,
}

pub(crate) struct StorePreuploadedNondedupParams<'a> {
    pub activity_source: crate::services::workspace::activity::ActivitySource,
    pub scope: WorkspaceStorageScope,
    pub access_constraints: crate::services::workspace::scope::WorkspaceAccessConstraints,
    pub folder_id: Option<i64>,
    pub filename: &'a str,
    pub mime_type: Option<&'a str>,
    pub size: i64,
    pub existing_file_id: Option<i64>,
    /// Replace the file currently at `(folder_id, filename)` if one exists when the transaction
    /// commits; requires `existing_file_id` to be `None`.
    pub replace_existing_by_name: bool,
    pub lock_credentials: crate::services::files::lock::LockMutationCredentials,
    pub policy: &'a aster_drive_model::entities::storage_policy::Model,
    pub preuploaded_blob: PreparedNonDedupBlobUpload,
    pub actor_username: Option<&'a str>,
    pub complete_upload_id: Option<&'a str>,
}

pub(crate) async fn store_from_temp_with_hints(
    state: &PrimaryAppState,
    params: StoreFromTempParams<'_>,
    hints: StoreFromTempHints<'_>,
) -> Result<file::Model> {
    from_temp::store_from_temp_internal(state, params, hints, NewFileMode::ResolveUnique, true)
        .await
}

pub(crate) async fn store_from_temp_exact_name_with_hints(
    state: &PrimaryAppState,
    params: StoreFromTempParams<'_>,
    hints: StoreFromTempHints<'_>,
) -> Result<file::Model> {
    from_temp::store_from_temp_internal(state, params, hints, NewFileMode::Exact, true).await
}

pub(crate) async fn store_from_temp_exact_name_silent_with_hints(
    state: &PrimaryAppState,
    params: StoreFromTempParams<'_>,
    hints: StoreFromTempHints<'_>,
) -> Result<file::Model> {
    from_temp::store_from_temp_internal(state, params, hints, NewFileMode::Exact, false).await
}

#[cfg(test)]
pub(crate) async fn create_empty(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    folder_id: Option<i64>,
    filename: &str,
    name_mode: EmptyFileNameMode,
) -> Result<file::Model> {
    Ok(
        create_empty_with_idempotency(state, scope, folder_id, filename, name_mode, None)
            .await?
            .file,
    )
}

#[derive(Debug)]
pub(crate) struct EmptyFileCreateResult {
    pub file: file::Model,
    pub replayed: bool,
}

pub(crate) async fn create_empty_with_idempotency(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    folder_id: Option<i64>,
    filename: &str,
    name_mode: EmptyFileNameMode,
    idempotency: Option<(&str, &str)>,
) -> Result<EmptyFileCreateResult> {
    create_empty_transactional(
        state,
        scope,
        folder_id,
        filename,
        name_mode,
        idempotency,
        None,
    )
    .await
}

pub(crate) async fn create_empty_from_relative_path_with_idempotency(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    parsed: ParsedUploadPath,
    actor_username: Option<String>,
    idempotency: Option<(&str, &str)>,
) -> Result<EmptyFileCreateResult> {
    let base_folder_id = parsed.base_folder_id;
    let filename = parsed.filename.clone();
    create_empty_transactional(
        state,
        scope,
        base_folder_id,
        &filename,
        EmptyFileNameMode::Exact,
        idempotency,
        Some((parsed, actor_username)),
    )
    .await
}

/// Commit the empty file, virtual blob, quota and activity under workspace mutation coordination.
async fn create_empty_transactional(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    folder_id: Option<i64>,
    filename: &str,
    name_mode: EmptyFileNameMode,
    idempotency: Option<(&str, &str)>,
    relative_parent: Option<(ParsedUploadPath, Option<String>)>,
) -> Result<EmptyFileCreateResult> {
    tracing::debug!(
        scope = ?scope,
        folder_id,
        filename = %filename,
        "creating empty file"
    );

    let filename = aster_forge_validation::filename::normalize_validate_name(filename)?;
    let workspace = match scope {
        WorkspaceStorageScope::Personal { user_id } => {
            crate::services::files::lock::LockWorkspace::Personal { user_id }
        }
        WorkspaceStorageScope::Team { team_id, .. } => {
            crate::services::files::lock::LockWorkspace::Team { team_id }
        }
    };
    let transaction_filename = filename.clone();
    let transaction_idempotency =
        idempotency.map(|(key_hash, fingerprint)| (key_hash.to_owned(), fingerprint.to_owned()));
    let transaction_relative_parent = relative_parent;
    let transaction_state = state.clone();
    let retry_on_mysql_deadlock = state.writer_db().get_database_backend() == DbBackend::MySql;
    let result = aster_forge_db::transaction::with_transaction_retrying(
        state.writer_db(),
        &aster_forge_db::retry::RetryConfig::deadlock(),
        move |attempt| {
            let txn = attempt.txn;
            let transaction_filename = transaction_filename.clone();
            let transaction_idempotency = transaction_idempotency.clone();
            let relative_parent = transaction_relative_parent.clone();
            let state = transaction_state.clone();
            Box::pin(async move {
            // 重放同样会返回当前文件元数据，必须先验证 actor 的当前资格。
            // 不能让 idempotency 命中绕过授权或在旧成员退出团队后继续泄露结果。
            let access = crate::services::workspace::scope::authorize_workspace_mutation_on(
                txn, scope, crate::services::workspace::scope::WorkspaceOperation::CreateFile,
                &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
            ).await?;
            crate::services::files::lock::lock_workspace_for_mutation_on(txn, workspace, state.clock()).await?;
            lock_storage_usage(txn, scope).await?;
            let now = state
                .clock()
                .now_unlocked(WaitBound::RowLocksOf("an empty file transaction"))?;
            let idempotency_scope = match scope {
                WorkspaceStorageScope::Personal { user_id } => {
                    file_create_idempotency_repo::FileCreateIdempotencyScope {
                        actor_user_id: user_id,
                        workspace_kind: "personal",
                        workspace_id: user_id,
                    }
                }
                WorkspaceStorageScope::Team {
                    team_id,
                    actor_user_id,
                } => file_create_idempotency_repo::FileCreateIdempotencyScope {
                    actor_user_id,
                    workspace_kind: "team",
                    workspace_id: team_id,
                },
            };
            let mut idempotency_claim = None;
            if let Some((key_hash, fingerprint)) = &transaction_idempotency {
                if let Some(existing) = file_create_idempotency_repo::find(
                    txn,
                    idempotency_scope,
                    key_hash,
                )
                .await?
                {
                    if existing.expires_at <= now {
                        file_create_idempotency_repo::delete(txn, existing.id).await?;
                    } else {
                        if existing.request_fingerprint != *fingerprint {
                            return Err(AsterError::conflict(
                                "idempotency key was already used with a different create-empty request",
                            ));
                        }
                        let result_file_id = existing.result_file_id.ok_or_else(|| {
                            AsterError::conflict(
                                "idempotency result file was purged during its retention window",
                            )
                        })?;
                        let file = match file_repo::find_by_id(txn, result_file_id).await {
                            Ok(file) => file,
                            Err(AsterError::FileNotFound(_)) => {
                                return Err(AsterError::conflict(
                                    "idempotency result file was purged during its retention window",
                                ));
                            }
                            Err(error) => return Err(error),
                        };
                        access.file(&file).await?;
                        return Ok(EmptyFileCreateResult {
                            file,
                            replayed: true,
                        });
                    }
                }
                idempotency_claim = Some(
                    file_create_idempotency_repo::create_claim(
                        txn,
                        idempotency_scope,
                        key_hash,
                        fingerprint,
                        now,
                        now.checked_add_signed(FILE_CREATE_IDEMPOTENCY_RETENTION)
                            .unwrap_or(chrono::DateTime::<chrono::Utc>::MAX_UTC),
                    )
                    .await?,
                );
            }
            let base_folder = match folder_id {
                Some(folder_id) => {
                    let folder = lock_folder_access_on(txn, scope, folder_id).await?;
                    Some(resolve_verified_folder_policy_hint_on(txn, scope, folder).await?)
                }
                None => None,
            };
            crate::services::files::lock::enforce_collection_membership_mutation_on(
                txn,
                workspace,
                folder_id,
                &crate::services::files::lock::SubmittedLockCredentials::none(),
                state.clock(),
            )
            .await?;
            let (resolved_folder_id, resolved_folder) =
                if let Some((parsed, actor_username)) = &relative_parent {
                    let transaction_parsed = ParsedUploadPath {
                        base_folder_id: parsed.base_folder_id,
                        base_folder,
                        parent_segments: parsed.parent_segments.clone(),
                        filename: parsed.filename.clone(),
                    };
                    let parent = ensure_upload_parent_path_on(
                        &state,
                        txn,
                        scope,
                        &transaction_parsed,
                        actor_username.as_deref(),
                    )
                    .await?;
                    if parent.folder_id != folder_id {
                        crate::services::files::lock::enforce_collection_membership_mutation_on(
                            txn,
                            workspace,
                            parent.folder_id,
                            &crate::services::files::lock::SubmittedLockCredentials::none(),
                            state.clock(),
                        )
                        .await?;
                    }
                    (parent.folder_id, parent.folder)
                } else {
                    (folder_id, base_folder)
                };
            let policy = crate::services::workspace::storage::resolve_blob_policy_for_write(
                &state,
                BlobPolicyRequest {
                    scope,
                    folder_id: resolved_folder_id,
                    folder_hint: resolved_folder,
                    filename: &transaction_filename,
                    file_size: 0,
                    mime_type: "application/octet-stream",
                    existing_file_id: None,
                },
            )
            .await?
            .policy;
            let transaction_prepared = PreparedEmptyFile::with_resolved_policy(
                scope,
                resolved_folder_id,
                &transaction_filename,
                name_mode,
                policy.id,
            )?;
            let blob = transaction_prepared.persist_blob_on(txn, now).await?;
            let file = transaction_prepared
                .create_file_on(
                    txn,
                    state.account_store(),
                    &blob,
                    &crate::services::files::lock::SubmittedLockCredentials::none(),
                    now,
                )
                .await?;
            if let Some(claim) = idempotency_claim {
                file_create_idempotency_repo::complete(txn, claim, file.id).await?;
            }
            Ok(EmptyFileCreateResult { file, replayed: false })
            })
        },
        move |error: &AsterError| {
            retry_on_mysql_deadlock
                && error.database_error_kind() == Some(aster_forge_db::DatabaseErrorKind::Deadlock)
        },
    )
    .await;
    let created = match result {
        Ok(created) => created,
        Err(error) => return Err(error),
    };
    if !created.replayed {
        publish_empty_file_created(state, scope, &created.file);
    }
    tracing::debug!(
        scope = ?scope,
        file_id = created.file.id,
        blob_id = created.file.blob_id,
        folder_id = created.file.folder_id,
        "created empty file"
    );
    Ok(created)
}

pub(crate) async fn store_preuploaded_nondedup(
    state: &PrimaryAppState,
    params: StorePreuploadedNondedupParams<'_>,
) -> Result<file::Model> {
    let StorePreuploadedNondedupParams {
        activity_source,
        scope,
        access_constraints,
        folder_id,
        filename,
        mime_type,
        size,
        existing_file_id,
        replace_existing_by_name,
        lock_credentials,
        policy,
        preuploaded_blob,
        actor_username,
        complete_upload_id,
    } = params;
    let db = state.writer_db();

    tracing::debug!(
        scope = ?scope,
        folder_id,
        filename = %filename,
        size,
        existing_file_id,
        lock_credentials = ?lock_credentials,
        policy_id = policy.id,
        "storing file from preuploaded blob"
    );

    let filename = aster_forge_validation::filename::normalize_validate_name(filename)?;

    let driver = state.driver_registry().get_driver(policy)?;
    let verified_blob = match VerifiedPreuploadedNondedupStoreBlob::new(
        size,
        policy.id,
        preuploaded_blob.clone(),
    ) {
        Ok(verified_blob) => verified_blob,
        Err(error) => {
            cleanup_preuploaded_blob_upload(
                driver.as_ref(),
                &preuploaded_blob,
                "preuploaded contract validation failure",
            )
            .await;
            return Err(error);
        }
    };

    if policy.max_file_size > 0 && verified_blob.size() > policy.max_file_size {
        cleanup_verified_preuploaded_nondedup_store_blob(
            driver.as_ref(),
            &verified_blob,
            "size validation failure",
        )
        .await;
        return Err(AsterError::file_too_large(format!(
            "file size {} exceeds limit {}",
            verified_blob.size(),
            policy.max_file_size
        )));
    }

    let now = state
        .clock()
        .now_unlocked(WaitBound::RowLocksOf("a file store transaction"))?;

    // With `replace_existing_by_name` the old file is resolved from the current name inside
    // the committing transaction, so there is no pre-transaction target to load here.
    let overwrite_ctx = if let Some(existing_id) = existing_file_id {
        let old_file = verify_file_access(state, scope, existing_id).await?;
        let submitted = lock_credentials.submitted();
        if let Err(error) = crate::services::files::lock::enforce_file_mutation(
            db,
            &old_file,
            &submitted,
            state.clock(),
        )
        .await
        {
            cleanup_verified_preuploaded_nondedup_store_blob(
                driver.as_ref(),
                &verified_blob,
                "lock check failure",
            )
            .await;
            return Err(error);
        }
        let old_blob = file_repo::find_blob_by_id(db, old_file.blob_id).await?;
        Some((old_file, old_blob))
    } else {
        None
    };
    let storage_delta = overwrite_ctx
        .as_ref()
        .map_or(verified_blob.size(), |_| verified_blob.size());

    let mime = mime_type.map(str::to_string).unwrap_or_else(|| {
        mime_guess::from_path(&filename)
            .first_or_octet_stream()
            .to_string()
    });

    let retry_on_mysql_deadlock = state.writer_db().get_database_backend() == DbBackend::MySql;
    let transaction_access_constraints = access_constraints.clone();
    let transaction_verified_blob = verified_blob.clone();
    let transaction_overwrite_ctx = overwrite_ctx.clone();
    let transaction_mime = mime.clone();
    let transaction_filename = filename.clone();
    let transaction_actor_username = actor_username.map(str::to_owned);
    let transaction_lock_credentials = lock_credentials.clone();
    let transaction_complete_upload_id = complete_upload_id.map(str::to_owned);
    let transaction_now = now;
    let fresh_effects = StorageCommitEffects::new(state);
    let create_result = aster_forge_db::transaction::with_transaction_effects_retrying(
        state.writer_db(),
        &aster_forge_db::retry::RetryConfig::deadlock(),
        move || fresh_effects.clone(),
        |attempt| {
            let txn = attempt.txn;
            let effects = attempt.effects;
            let access_constraints = transaction_access_constraints.clone();
            let verified_blob = transaction_verified_blob.clone();
            let overwrite_ctx = transaction_overwrite_ctx.clone();
            let mime = transaction_mime.clone();
            let filename = transaction_filename.clone();
            let actor_username = transaction_actor_username.clone();
            let lock_credentials = transaction_lock_credentials.clone();
            let complete_upload_id = transaction_complete_upload_id.clone();
            let now = transaction_now;
            let transaction_clock = effects.clock().clone();
            Box::pin(async move {
            // Boxed: the publication body is a large future, and inlining it into
            // every caller's future overflows test-thread stacks in debug builds.
            let published: Result<(file::Model, Option<i64>, Option<file_blob::Model>)> = Box::pin(async move {
                let workspace = match scope {
                    WorkspaceStorageScope::Personal { user_id } => {
                        crate::services::files::lock::LockWorkspace::Personal { user_id }
                    }
                    WorkspaceStorageScope::Team { team_id, .. } => {
                        crate::services::files::lock::LockWorkspace::Team { team_id }
                    }
                };
                crate::services::files::lock::lock_workspace_for_mutation_on(txn, workspace, &transaction_clock)
                    .await?;
                // 凭据和挂载限制跨越上传 body 后仍必须有效；不能只信任打开时的判断。
                let access = crate::services::workspace::scope::authorize_workspace_mutation_on(
                    txn,
                    scope,
                    crate::services::workspace::scope::WorkspaceOperation::UpdateContent,
                    &access_constraints,
                )
                .await?;
                lock_storage_usage(txn, scope).await?;
                if storage_delta > 0 {
                    check_quota(txn, scope, storage_delta).await?;
                }

                // An unconditional write targets whatever file holds the name when the
                // transaction commits: resolve it here, not from the request start.
                let overwrite_ctx = match overwrite_ctx {
                    Some(ctx) => Some(ctx),
                    None if replace_existing_by_name => {
                        match resolve_unconditional_write_target(
                            txn, scope, folder_id, &filename,
                        )
                        .await?
                        {
                            Some(old_file) => {
                                let old_blob = file_repo::find_blob_by_id(txn, old_file.blob_id)
                                    .await?;
                                Some((old_file, old_blob))
                            }
                            None => None,
                        }
                    }
                    None => None,
                };
                let replaced_file_id = overwrite_ctx.as_ref().map(|(old_file, _)| old_file.id);
                let replaced_blob = overwrite_ctx.as_ref().map(|(_, old_blob)| old_blob.clone());

                let blob = persist_preuploaded_blob(txn, verified_blob.prepared(), now).await?;
                debug_assert_eq!(blob.size, verified_blob.size());
                debug_assert_eq!(blob.policy_id, verified_blob.policy_id());
                debug_assert_eq!(
                    blob.storage_path.as_deref(),
                    Some(verified_blob.storage_path())
                );

                let result = if let Some((old_file, _old_blob)) = overwrite_ctx {
                    let current_file = revalidate_preuploaded_overwrite_target(
                        txn,
                        scope,
                        &old_file,
                        &lock_credentials,
                        &transaction_clock,
                    )
                    .await?;
                    access.file(&current_file).await?;
                    let existing_id = current_file.id;
                    let expected_revision_id =
                        crate::db::repository::revision_repo::lock_history_by_file_id(
                            txn,
                            existing_id,
                        )
                        .await?
                        .current_revision_id;
                    let current_name = current_file.name.clone();
                    let before_activity = current_file.clone();
                    let mut active: file::ActiveModel = current_file.into();
                    active.blob_id = Set(blob.id);
                    active.size = Set(blob.size);
                    let classification =
                        aster_forge_file_classification::classify_file(&current_name, &mime);
                    active.mime_type = Set(mime.clone());
                    active.extension = Set(classification.extension);
                    active.compound_extension = Set(classification.compound_extension);
                    active.file_category = Set(classification.category);
                    active.updated_at = Set(now);
                    let mut updated = active.update(txn).await.map_err(AsterError::from)?;
                    let activity = crate::services::workspace::activity::ActivityContext::actor(
                        txn,
                        state.account_store(),
                        scope.actor_user_id(),
                        activity_source,
                    )
                    .await?;
                    crate::services::workspace::activity::file_changed(
                        txn,
                        &activity,
                        &before_activity,
                        &mut updated,
                        aster_drive_model::types::AuditAction::FileEdit,
                    )
                    .await?;

                    let actor_username = match actor_username {
                        Some(username) => username,
                        None => {
                            crate::services::workspace::storage::load_scope_actor_username(
                                txn,
                                state.account_store(),
                                scope,
                            )
                            .await?
                        }
                    };
                    crate::db::repository::revision_repo::append(
                        txn,
                        existing_id,
                        expected_revision_id,
                        crate::db::repository::revision_repo::NewRevision {
                            blob_id: blob.id,
                            logical_size: blob.size,
                            mime_type: &mime,
                            content_sha256: None,
                            creator_user_id: Some(scope.actor_user_id()),
                            creator_display_name: &actor_username,
                            comment: None,
                            reason: crate::db::repository::revision_repo::RevisionReason::Overwrite,
                            created_at: now,
                            etag: None,
                        },
                    )
                    .await
                    .map_err(crate::services::content::revision::map_append_error)?;

                    if storage_delta != 0 {
                        update_storage_used(txn, scope, storage_delta).await?;
                    }
                    updated
                } else {
                    let creation = access
                        .for_file_creation(folder_id, &lock_credentials.submitted())
                        .await?;
                    let created = create_file_from_blob(CreateFileFromBlobParams {
                        creation: &creation,
                        accounts: state.account_store(),
                        activity_source,
                        creation_action: aster_drive_model::types::AuditAction::FileUpload,
                        filename: &filename,
                        mime_type: Some(&mime),
                        blob: &blob,
                        now,
                        actor_username: actor_username.as_deref(),
                        name_mode: NewFileNameMode::ResolveUnique,
                    })
                    .await?;
                    if storage_delta != 0 {
                        update_storage_used(txn, scope, storage_delta).await?;
                    }
                    created
                };

                if let Some(upload_id) = complete_upload_id.as_deref()
                    && !crate::db::repository::upload_session_repo::complete_if_assembling(
                        txn, upload_id, result.id, now,
                    )
                    .await?
                {
                    return Err(AsterError::conflict(
                        "upload session changed while publishing the file",
                    )
                    .with_api_error_code(ApiErrorCode::UploadStatusConflict));
                }

                Ok::<(file::Model, Option<i64>, Option<file_blob::Model>), AsterError>((
                    result,
                    replaced_file_id,
                    replaced_blob,
                ))
            })
            .await;
            let (result, replaced_file_id, replaced_blob) = published?;
            let event_kind = if replaced_file_id.is_some() {
                storage_change::StorageChangeKind::FileUpdated
            } else {
                storage_change::StorageChangeKind::FileCreated
            };
            effects.publish_storage_change(
                storage_change::StorageChangeEvent::new(
                    event_kind,
                    scope,
                    vec![result.id],
                    vec![],
                    vec![result.folder_id],
                )
                .with_storage_delta(storage_delta),
            );
            Ok((result, replaced_file_id, replaced_blob))
            })
        },
        move |error: &AsterError| {
            retry_on_mysql_deadlock
                && error.database_error_kind() == Some(aster_forge_db::DatabaseErrorKind::Deadlock)
        },
    )
    .await;

    let (result, replaced_file_id, replaced_blob) = match create_result {
        Ok(result) => result,
        Err(error) => {
            if !error.database_commit_outcome_uncertain() {
                cleanup_verified_preuploaded_nondedup_store_blob(
                    driver.as_ref(),
                    &verified_blob,
                    "DB error after direct upload",
                )
                .await;
            }
            return Err(error);
        }
    };

    if let Some(old_blob) = replaced_blob
        && let Err(err) =
            crate::services::media::processing::delete_thumbnail(state, &old_blob).await
    {
        tracing::warn!("failed to delete thumbnail for blob {}: {err}", old_blob.id);
    }

    if let Some(existing_id) = replaced_file_id {
        crate::services::content::version::cleanup_excess(state, existing_id).await?;
    }

    tracing::debug!(
        scope = ?scope,
        file_id = result.id,
        blob_id = result.blob_id,
        folder_id = result.folder_id,
        overwritten = replaced_file_id.is_some(),
        size = result.size,
        "stored file from preuploaded blob"
    );

    Ok(result)
}

async fn revalidate_preuploaded_overwrite_target<C: aster_forge_db::transaction::InTransaction>(
    txn: &C,
    scope: WorkspaceStorageScope,
    old_file: &file::Model,
    lock_credentials: &crate::services::files::lock::LockMutationCredentials,
    clock: &aster_forge_db::clock::Clock,
) -> Result<file::Model> {
    let credentials = lock_credentials.submitted();
    let current_file =
        crate::services::files::lock::enforce_file_mutation_on(txn, old_file, &credentials, clock)
            .await?;
    super::ensure_active_file_scope(&current_file, scope)?;

    if current_file.blob_id != old_file.blob_id {
        return Err(precondition_failed_with_code(
            ApiErrorCode::FileModifiedDuringWrite,
            "file changed while upload body was being received",
        ));
    }

    Ok(current_file)
}
