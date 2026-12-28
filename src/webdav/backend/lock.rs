//! WebDAV 子模块：`db_lock_system`。

use aster_forge_db::transaction;
use std::collections::HashMap;
use std::time::SystemTime;

use aster_forge_utils::http_validators::Existence;
use aster_forge_webdav::path::{DavPath, encode_href};
use aster_forge_webdav::ports::backend::{
    DavBackendError, DavBackendErrorKind, DavLock, DavLockAcquireRequest, DavLockAcquireResult,
    DavLockError, DavLockRefusal, DavLockRemoval, DavLockRenewal, DavLockScope, DavLockSystem,
    DavTarget,
};
use aster_forge_webdav::ports::credential::{DavLockFacts, DavMutationCredentials, DavPrincipalId};
use aster_forge_webdav::wire::headers::DavTreeDepth;
use aster_forge_webdav::wire::xml::DavXmlFragment;

use super::metadata;
use chrono::Utc;
use sea_orm::{ActiveModelTrait, ConnectionTrait, IntoActiveModel, Set};

use crate::config::webdav;
use crate::db::repository::{
    file_repo, folder_repo, lock_namespace_repo, lock_repo, team_repo, user_repo,
};
use crate::runtime::PrimaryAppState;
use crate::services::files::lock::{
    LockAcquireCommand, LockMutationCredentials, LockRoot, LockTarget, LockWorkspace,
    acquire_after_namespace_lock_on,
};
use crate::services::ops::audit::{self, AuditContext};
use crate::services::workspace::storage::{
    EmptyFileNameMode, PreparedEmptyFile, WorkspaceStorageScope,
};
use crate::webdav::backend::path_resolver::{self, ResolvedNode};
use aster_drive_model::entities::{resource_lock, resource_lock_namespace};
use aster_drive_model::types::{
    EntityType, LockDepth, LockMode, LockOrigin, ResourceLockTargetType,
};

mod canonical;
pub(crate) use canonical::submitted_credentials_on;

#[derive(Debug)]
enum LockAcquireTransactionError {
    TargetBecameMissing,
    LimitExceeded,
    Product(crate::errors::AsterError),
}

impl From<crate::errors::AsterError> for LockAcquireTransactionError {
    fn from(error: crate::errors::AsterError) -> Self {
        Self::Product(error)
    }
}

impl From<aster_forge_db::DbError> for LockAcquireTransactionError {
    fn from(error: aster_forge_db::DbError) -> Self {
        Self::Product(error.into())
    }
}

impl std::fmt::Display for LockAcquireTransactionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TargetBecameMissing => formatter.write_str("WebDAV LOCK target became missing"),
            Self::LimitExceeded => formatter.write_str("WebDAV active lock limit exceeded"),
            Self::Product(error) => std::fmt::Display::fmt(error, formatter),
        }
    }
}

/// 数据库支持的 WebDAV 锁系统
///
/// Per-request 创建（需要 user_id 做 path → entity_id 解析）
#[derive(Clone)]
pub struct DbLockSystem {
    state: PrimaryAppState,
    scope: WorkspaceStorageScope,
    access_constraints: crate::services::workspace::scope::WorkspaceAccessConstraints,
    root_folder_id: Option<i64>,
    audit_ctx: AuditContext,
    submitted_lock_tokens: Vec<String>,
    #[cfg(test)]
    lock_transaction_test_barrier:
        std::sync::Arc<std::sync::Mutex<Option<std::sync::Arc<tokio::sync::Barrier>>>>,
}

impl DbLockSystem {
    /// Creates a lock system for the user's personal workspace, optionally
    /// confined to `root_folder_id` and its subtree.
    pub fn new(state: PrimaryAppState, user_id: i64, root_folder_id: Option<i64>) -> Box<Self> {
        Box::new(Self {
            state,
            scope: WorkspaceStorageScope::Personal { user_id },
            access_constraints:
                crate::services::workspace::scope::WorkspaceAccessConstraints::for_root(
                    root_folder_id,
                ),
            root_folder_id,
            audit_ctx: AuditContext {
                user_id,
                ip_address: None,
                user_agent: None,
            },
            submitted_lock_tokens: Vec::new(),
            #[cfg(test)]
            lock_transaction_test_barrier: std::sync::Arc::new(std::sync::Mutex::new(None)),
        })
    }

    pub(crate) fn new_with_audit(
        state: PrimaryAppState,
        scope: WorkspaceStorageScope,
        root_folder_id: Option<i64>,
        audit_ctx: AuditContext,
    ) -> Box<Self> {
        Box::new(Self {
            state,
            scope,
            access_constraints:
                crate::services::workspace::scope::WorkspaceAccessConstraints::for_root(
                    root_folder_id,
                ),
            root_folder_id,
            audit_ctx,
            submitted_lock_tokens: Vec::new(),
            #[cfg(test)]
            lock_transaction_test_barrier: std::sync::Arc::new(std::sync::Mutex::new(None)),
        })
    }

    pub(crate) fn with_access_constraints(
        mut self: Box<Self>,
        constraints: crate::services::workspace::scope::WorkspaceAccessConstraints,
    ) -> Box<Self> {
        self.access_constraints = constraints;
        self
    }

    pub(crate) fn with_submitted_lock_tokens(
        mut self: Box<Self>,
        tokens: Vec<String>,
    ) -> Box<Self> {
        self.submitted_lock_tokens = tokens;
        self
    }

    /// 先限定请求 workspace，再以 canonical target 求交集，最后才投影响应路径。
    /// 挂载外祖先的深度锁仍约束写入，但不能借 discovery 泄露其 token。
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
    )]
    async fn matching_locks(
        &self,
        path: &DavPath,
        deep: bool,
        visible_only: bool,
    ) -> Result<Vec<resource_lock::Model>, DavBackendError> {
        let db = self.state.writer_db();
        crate::services::workspace::scope::authorize_workspace_on(
            db,
            self.scope,
            crate::services::workspace::scope::WorkspaceOperation::ReadMetadata,
            &self.access_constraints,
        )
        .await
        .map_err(|error| match error {
            crate::errors::AsterError::AuthForbidden(_) => {
                DavBackendError::new(DavBackendErrorKind::Forbidden)
            }
            crate::errors::AsterError::DatabaseConnection(_)
            | crate::errors::AsterError::DatabaseOperation(_)
            | crate::errors::AsterError::ConfigError(_)
            | crate::errors::AsterError::InternalError(_)
            | crate::errors::AsterError::ValidationError(_)
            | crate::errors::AsterError::RecordNotFound(_)
            | crate::errors::AsterError::RateLimited(_)
            | crate::errors::AsterError::MailNotConfigured(_)
            | crate::errors::AsterError::MailDeliveryFailed(_)
            | crate::errors::AsterError::AuthInvalidCredentials(_)
            | crate::errors::AsterError::AuthTokenExpired(_)
            | crate::errors::AsterError::AuthTokenInvalid(_)
            | crate::errors::AsterError::AuthPendingActivation(_)
            | crate::errors::AsterError::ContactVerificationInvalid(_)
            | crate::errors::AsterError::ContactVerificationExpired(_)
            | crate::errors::AsterError::AuthTokenMissing(_)
            | crate::errors::AsterError::AuthMfaFailed(_)
            | crate::errors::AsterError::AuthRefreshTokenStale(_)
            | crate::errors::AsterError::FileNotFound(_)
            | crate::errors::AsterError::FileTooLarge(_)
            | crate::errors::AsterError::FileTypeNotAllowed(_)
            | crate::errors::AsterError::FileUploadFailed(_)
            | crate::errors::AsterError::PayloadTooLarge(_)
            | crate::errors::AsterError::StoragePolicyNotFound(_)
            | crate::errors::AsterError::StorageDriverError(_)
            | crate::errors::AsterError::StorageQuotaExceeded(_)
            | crate::errors::AsterError::UnsupportedDriver(_)
            | crate::errors::AsterError::FolderNotFound(_)
            | crate::errors::AsterError::ShareNotFound(_)
            | crate::errors::AsterError::ShareExpired(_)
            | crate::errors::AsterError::SharePasswordRequired(_)
            | crate::errors::AsterError::ShareDownloadLimit(_)
            | crate::errors::AsterError::UploadSessionNotFound(_)
            | crate::errors::AsterError::UploadSessionExpired(_)
            | crate::errors::AsterError::ChunkUploadFailed(_)
            | crate::errors::AsterError::UploadAssemblyFailed(_)
            | crate::errors::AsterError::ThumbnailGenerationFailed(_)
            | crate::errors::AsterError::ResourceLocked(_)
            | crate::errors::AsterError::PreconditionFailed(_)
            | crate::errors::AsterError::UploadAssembling(_)
            | crate::errors::AsterError::AuthRefreshTokenReuseDetected(_)
            | crate::errors::AsterError::OperationResourceLimitExceeded(_)
            | crate::errors::AsterError::Conflict(_)
            | crate::errors::AsterError::UploadTargetCapacityInsufficient(_)
            | crate::errors::AsterError::UploadStagingCapacityInsufficient(_)
            | crate::errors::AsterError::ExternalAuthProviderUnavailable(_)
            | crate::errors::AsterError::ExternalAuthProviderInvalid(_)
            | crate::errors::AsterError::TaskInterrupted(_)
            | crate::errors::AsterError::ServiceUnavailable(_) => {
                DavBackendError::new(DavBackendErrorKind::Internal)
            }
        })?;
        let namespace = match find_lock_namespace(db, self.scope)
            .await
            .map_err(|_| DavBackendError::new(DavBackendErrorKind::Internal))?
        {
            Some(namespace) => namespace,
            None => return Ok(Vec::new()),
        };
        let initial = resolve_path_to_entity(db, self.scope, self.root_folder_id, path)
            .await
            .map_err(|_| DavBackendError::new(DavBackendErrorKind::Internal))?;
        let missing_target = matches!(initial, LockPathTarget::Missing);
        let resolved = match initial {
            LockPathTarget::Missing => match path.parent() {
                Some(parent) => {
                    resolve_path_to_entity(db, self.scope, self.root_folder_id, &parent)
                        .await
                        .map_err(|_| DavBackendError::new(DavBackendErrorKind::Internal))?
                }
                None => LockPathTarget::Root,
            },
            target @ LockPathTarget::Entity(..) | target @ LockPathTarget::Root => target,
        };
        let target = webdav_lock_target(self.scope, self.root_folder_id, resolved, deep);
        let mut result = Vec::new();
        for lock in lock_repo::find_all_by_namespace(db, namespace.id)
            .await
            .map_err(|_| DavBackendError::new(DavBackendErrorKind::Internal))?
        {
            if lock.timeout_at.is_some_and(|expires| expires <= Utc::now()) {
                continue;
            }
            // 不存在子资源上的 If 状态不能直接借父集合 Resource 锁变成 true。
            // 父集合的 membership 另作目标检查；只有 Infinity 锁继承到此 Request-URI。
            if missing_target && lock.depth == LockDepth::Resource {
                continue;
            }
            if !crate::services::files::lock::lock_overlaps_target_on(db, &lock, target)
                .await
                .map_err(|_| DavBackendError::new(DavBackendErrorKind::Internal))?
            {
                continue;
            }
            match canonical::project_lock_on(db, self.scope, self.root_folder_id, &lock)
                .await
                .map_err(|_| DavBackendError::new(DavBackendErrorKind::Internal))?
            {
                Some(lock) => result.push(lock),
                None => match visible_only {
                    true => {}
                    // 不可见祖先依然拒绝 mutation；冲突响应不披露挂载外的真实路径/token。
                    false => result.push(resource_lock::Model {
                        token: String::new(),
                        lockroot_path: Some("/".to_owned()),
                        ..lock
                    }),
                },
            }
        }
        result.sort_by_key(|lock| lock.id);
        Ok(result)
    }

    /// 授权与 token 更新共享 writer transaction。token 字符串本身不授予访问别的
    /// workspace/挂载根的权力，也不允许用一次事务外预检替代最终绑定。
    async fn mutate_token(
        &self,
        path: &DavPath,
        token: &str,
        mutation: crate::services::files::lock::AuthorizedLockMutation,
    ) -> Result<resource_lock::Model, DavLockError> {
        let txn = transaction::begin_write(self.state.writer_db())
            .await
            .map_err(|_| {
                DavLockError::Backend(DavBackendError::new(DavBackendErrorKind::Internal))
            })?;
        let access = crate::services::workspace::scope::authorize_workspace_mutation_on(
            &txn,
            self.scope,
            crate::services::workspace::scope::WorkspaceOperation::ManageLock,
            &self.access_constraints,
        )
        .await
        .map_err(|error| {
            // The read-only ceiling refuses every lock mutation: 403, not the 412/409 a token
            // mismatch carries (RFC 4918 §9.11.1).
            if error.api_error_code()
                == crate::api::api_error_code::ApiErrorCode::WebdavAccessReadOnly
            {
                return DavLockError::Forbidden;
            }
            match error {
                crate::errors::AsterError::AuthForbidden(_)
                | crate::errors::AsterError::RecordNotFound(_)
                | crate::errors::AsterError::FileNotFound(_)
                | crate::errors::AsterError::FolderNotFound(_) => DavLockError::TokenMismatch,
                error @ crate::errors::AsterError::DatabaseConnection(_)
                | error @ crate::errors::AsterError::DatabaseOperation(_)
                | error @ crate::errors::AsterError::ConfigError(_)
                | error @ crate::errors::AsterError::InternalError(_)
                | error @ crate::errors::AsterError::ValidationError(_)
                | error @ crate::errors::AsterError::RateLimited(_)
                | error @ crate::errors::AsterError::MailNotConfigured(_)
                | error @ crate::errors::AsterError::MailDeliveryFailed(_)
                | error @ crate::errors::AsterError::AuthInvalidCredentials(_)
                | error @ crate::errors::AsterError::AuthTokenExpired(_)
                | error @ crate::errors::AsterError::AuthTokenInvalid(_)
                | error @ crate::errors::AsterError::AuthPendingActivation(_)
                | error @ crate::errors::AsterError::ContactVerificationInvalid(_)
                | error @ crate::errors::AsterError::ContactVerificationExpired(_)
                | error @ crate::errors::AsterError::AuthTokenMissing(_)
                | error @ crate::errors::AsterError::AuthMfaFailed(_)
                | error @ crate::errors::AsterError::AuthRefreshTokenStale(_)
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
                | error @ crate::errors::AsterError::ResourceLocked(_)
                | error @ crate::errors::AsterError::PreconditionFailed(_)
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
                    tracing::warn!(error = %error, "lock authorization backend failed");
                    DavLockError::Backend(DavBackendError::new(DavBackendErrorKind::Internal))
                }
            }
        })?;
        let current = lock_repo::find_by_token(&txn, token)
            .await
            .map_err(|_| {
                DavLockError::Backend(DavBackendError::new(DavBackendErrorKind::Internal))
            })?
            .ok_or(DavLockError::TokenMismatch)?;
        let grant =
            access
                .for_resource_lock(current.clone())
                .await
                .map_err(|error| match error {
                    crate::errors::AsterError::AuthForbidden(_)
                    | crate::errors::AsterError::RecordNotFound(_)
                    | crate::errors::AsterError::FileNotFound(_)
                    | crate::errors::AsterError::FolderNotFound(_) => DavLockError::TokenMismatch,
                    error @ crate::errors::AsterError::DatabaseConnection(_)
                    | error @ crate::errors::AsterError::DatabaseOperation(_)
                    | error @ crate::errors::AsterError::ConfigError(_)
                    | error @ crate::errors::AsterError::InternalError(_)
                    | error @ crate::errors::AsterError::ValidationError(_)
                    | error @ crate::errors::AsterError::RateLimited(_)
                    | error @ crate::errors::AsterError::MailNotConfigured(_)
                    | error @ crate::errors::AsterError::MailDeliveryFailed(_)
                    | error @ crate::errors::AsterError::AuthInvalidCredentials(_)
                    | error @ crate::errors::AsterError::AuthTokenExpired(_)
                    | error @ crate::errors::AsterError::AuthTokenInvalid(_)
                    | error @ crate::errors::AsterError::AuthPendingActivation(_)
                    | error @ crate::errors::AsterError::ContactVerificationInvalid(_)
                    | error @ crate::errors::AsterError::ContactVerificationExpired(_)
                    | error @ crate::errors::AsterError::AuthTokenMissing(_)
                    | error @ crate::errors::AsterError::AuthMfaFailed(_)
                    | error @ crate::errors::AsterError::AuthRefreshTokenStale(_)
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
                    | error @ crate::errors::AsterError::ResourceLocked(_)
                    | error @ crate::errors::AsterError::PreconditionFailed(_)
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
                        tracing::warn!(error = %error, "lock authorization backend failed");
                        DavLockError::Backend(DavBackendError::new(DavBackendErrorKind::Internal))
                    }
                })?;
        let projected = canonical::project_lock_on(&txn, self.scope, self.root_folder_id, &current)
            .await
            .map_err(|_| {
                DavLockError::Backend(DavBackendError::new(DavBackendErrorKind::Internal))
            })?
            .ok_or(DavLockError::TokenMismatch)?;
        if !unlock_request_targets_lock_scope(
            projected.path(),
            projected.deep(),
            &normalize_path(path),
        ) {
            return Err(DavLockError::TokenMismatch);
        }
        let lock = crate::services::files::lock::mutate_authorized_lock_on(grant, mutation)
            .await
            .map_err(|_| {
                DavLockError::Backend(DavBackendError::new(DavBackendErrorKind::Internal))
            })?;
        transaction::commit(txn).await.map_err(|_| {
            DavLockError::Backend(DavBackendError::new(DavBackendErrorKind::Internal))
        })?;
        Ok(lock)
    }

    #[cfg(test)]
    pub(crate) fn set_lock_transaction_test_barrier(
        &mut self,
        barrier: std::sync::Arc<tokio::sync::Barrier>,
    ) {
        *self
            .lock_transaction_test_barrier
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(barrier);
    }

    async fn log_lock_action(&self, entity_type: EntityType, entity_id: i64, locked: bool) {
        let state = &self.state;
        let action = match (entity_type, locked) {
            (EntityType::File, true) => audit::AuditAction::FileLock,
            (EntityType::File, false) => audit::AuditAction::FileUnlock,
            (EntityType::Folder, true) => audit::AuditAction::FolderLock,
            (EntityType::Folder, false) => audit::AuditAction::FolderUnlock,
        };
        match entity_type {
            EntityType::File => {
                match file_repo::find_by_id(self.state.writer_db(), entity_id).await {
                    Ok(file) => {
                        let details =
                            crate::services::files::file::audit_location_details_for_model(
                                state, self.scope, &file,
                            )
                            .await;
                        audit::log_with_details(
                            state,
                            &self.audit_ctx,
                            action,
                            audit::AuditEntityType::File,
                            Some(entity_id),
                            Some(&file.name),
                            || details.clone(),
                        )
                        .await;
                    }
                    Err(error) => {
                        tracing::warn!(
                            entity_id,
                            "failed to load WebDAV file lock audit target: {error}"
                        );
                        audit::log_with_details(
                            state,
                            &self.audit_ctx,
                            action,
                            audit::AuditEntityType::File,
                            Some(entity_id),
                            None,
                            || None,
                        )
                        .await;
                    }
                }
            }
            EntityType::Folder => {
                match folder_repo::find_by_id(self.state.writer_db(), entity_id).await {
                    Ok(folder) => {
                        let details =
                            crate::services::files::folder::audit_location_details_for_model(
                                state, self.scope, &folder,
                            )
                            .await;
                        audit::log_with_details(
                            state,
                            &self.audit_ctx,
                            action,
                            audit::AuditEntityType::Folder,
                            Some(entity_id),
                            Some(&folder.name),
                            || details.clone(),
                        )
                        .await;
                    }
                    Err(error) => {
                        tracing::warn!(
                            entity_id,
                            "failed to load WebDAV folder lock audit target: {error}"
                        );
                        audit::log_with_details(
                            state,
                            &self.audit_ctx,
                            action,
                            audit::AuditEntityType::Folder,
                            Some(entity_id),
                            None,
                            || None,
                        )
                        .await;
                    }
                }
            }
        }
    }

    fn max_active_locks_per_owner(&self) -> u64 {
        webdav::max_active_locks_per_user(self.state.runtime_config())
    }

    async fn ensure_lock_quota<C: aster_forge_db::transaction::InTransaction>(
        &self,
        db: &C,
        now: chrono::DateTime<Utc>,
    ) -> Result<(), LockAcquireTransactionError> {
        let owner_id = self.scope.actor_user_id();
        let max_active_locks = self.max_active_locks_per_owner();
        user_repo::lock_profile_by_id(db, owner_id)
            .await
            .map_err(|error| {
                tracing::warn!(
                    owner_id,
                    error = %error,
                    "failed to lock WebDAV lock owner row"
                );
                LockAcquireTransactionError::Product(crate::errors::AsterError::internal_error(
                    "failed to enforce WebDAV lock quota",
                ))
            })?;
        let active_locks = lock_repo::count_active_by_owner(db, owner_id, now)
            .await
            .map_err(|error| {
                tracing::warn!(
                    owner_id,
                    error = %error,
                    "failed to count active WebDAV locks for owner"
                );
                LockAcquireTransactionError::Product(crate::errors::AsterError::internal_error(
                    "failed to enforce WebDAV lock quota",
                ))
            })?;
        if active_locks >= max_active_locks {
            tracing::warn!(
                owner_id,
                active_locks,
                max_active_locks,
                "WebDAV active lock limit exceeded"
            );
            return Err(LockAcquireTransactionError::LimitExceeded);
        }
        Ok(())
    }
}

impl DavLockSystem for DbLockSystem {
    type Target = super::DriveDavTarget;

    #[expect(
        clippy::disallowed_methods,
        reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
    )]
    fn now(&self) -> Result<SystemTime, DavBackendError> {
        Ok(metadata::to_system_time(Utc::now()))
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
    )]
    async fn lock(
        &self,
        request: DavLockAcquireRequest<'_, Self::Target>,
    ) -> Result<DavLockAcquireResult, DavLockError> {
        let backend = || DavLockError::Backend(DavBackendError::new(DavBackendErrorKind::Internal));
        let path_owned = request.target().path().clone();
        let path_str = normalize_path(&path_owned);
        let owner_clone = request.owner().cloned();
        let owner_xml = owner_clone.as_ref().map(|owner| owner.as_str().to_owned());
        let owner_info = owner_xml.map(|xml| {
            crate::services::files::lock::ResourceLockOwnerInfo::Webdav(
                crate::services::files::lock::WebdavLockOwnerInfo { xml },
            )
        });
        let timeout_dur = request.timeout();
        let timeout = chrono::Duration::from_std(timeout_dur).map_err(|error| {
            tracing::warn!(error = %error, path = %path_str, "invalid WebDAV lock timeout");
            backend()
        })?;
        let shared = request.scope() == DavLockScope::Shared;
        let deep = request.depth() == DavTreeDepth::Infinity;
        let creator = request.creator().clone();
        let initially_resolved = resolve_path_to_entity(
            self.state.writer_db(),
            self.scope,
            self.root_folder_id,
            &path_owned,
        )
        .await
        .map_err(|error| {
            tracing::warn!(error = ?error, path = %path_str, "failed to resolve WebDAV lock target");
            backend()
        })?;
        let mut prepared_empty = if path_owned.is_collection() {
            if initially_resolved == LockPathTarget::Missing {
                return Err(backend());
            }
            None
        } else if initially_resolved == LockPathTarget::Missing {
            let (parent_id, filename) = path_resolver::resolve_parent_in_scope(
                self.state.writer_db(),
                self.scope,
                &path_owned,
                self.root_folder_id,
            )
            .await
            .map_err(|error| {
                if error.kind == DavBackendErrorKind::NotFound {
                    DavLockError::ParentMissing
                } else {
                    tracing::warn!(error = ?error, path = %path_str, "failed to resolve WebDAV lock-null parent");
                    backend()
                }
            })?;
            Some(
                PreparedEmptyFile::prepare(
                    self.scope,
                    parent_id,
                    &filename,
                    EmptyFileNameMode::Exact,
                    crate::services::workspace::activity::ActivitySource::Webdav,
                )
                .map_err(|error| {
                    tracing::warn!(error = %error, path = %path_str, "failed to stage WebDAV lock-null resource");
                    backend()
                })?,
            )
        } else {
            None
        };

        let submitted_lock_tokens = self.submitted_lock_tokens.clone();
        let workspace = lock_workspace(self.scope);
        #[cfg(test)]
        let lock_transaction_test_barrier = self
            .lock_transaction_test_barrier
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        #[cfg(test)]
        if let Some(barrier) = lock_transaction_test_barrier {
            barrier.wait().await;
        }
        let (model, target, created) = loop {
            let transaction_result =
                transaction::with_transaction(self.state.writer_db(), async |txn| {
                    let namespace = crate::services::files::lock::lock_workspace_for_mutation_on(
                        txn, workspace,
                    )
                    .await?;
                    crate::services::workspace::scope::authorize_workspace_mutation_on(
                        txn,
                        self.scope,
                        crate::services::workspace::scope::WorkspaceOperation::ManageLock,
                        &self.access_constraints,
                    )
                    .await?;
                    self.ensure_lock_quota(txn, Utc::now()).await?;
                    let resolved =
                        resolve_path_to_entity(txn, self.scope, self.root_folder_id, &path_owned)
                            .await
                            .map_err(|error| {
                                crate::errors::AsterError::internal_error(format!(
                                    "failed to re-resolve WebDAV lock target: {error:?}"
                                ))
                            })?;
                    let (target, created) = match resolved {
                        LockPathTarget::Missing => {
                            let Some(prepared) = prepared_empty.as_ref() else {
                                return Err(LockAcquireTransactionError::TargetBecameMissing);
                            };
                            let submitted = LockMutationCredentials::SubmittedTokens(
                                submitted_lock_tokens.clone(),
                            );
                            crate::services::workspace::storage::lock_storage_usage(
                                txn, self.scope,
                            )
                            .await
                            .map_err(LockAcquireTransactionError::from)?;
                            crate::services::files::lock::enforce_collection_membership_mutation_on(
                                txn,
                                workspace,
                                prepared.folder_id(),
                                &submitted.submitted(),
                            )
                            .await
                            .map_err(LockAcquireTransactionError::from)?;
                            let prepared = prepared
                                .resolve_policy_on(&self.state, txn)
                                .await
                                .map_err(LockAcquireTransactionError::from)?;
                            let blob = prepared
                                .persist_blob_on(txn)
                                .await
                                .map_err(LockAcquireTransactionError::from)?;
                            let created = prepared
                                .create_file_on(
                                    txn,
                                    self.state.account_store(),
                                    &blob,
                                    &submitted.submitted(),
                                )
                                .await
                                .map_err(LockAcquireTransactionError::from)?;
                            (
                                LockTarget {
                                    workspace,
                                    root: LockRoot::File {
                                        file_id: created.id,
                                    },
                                    depth: if deep {
                                        LockDepth::Infinity
                                    } else {
                                        LockDepth::Resource
                                    },
                                },
                                Some(created),
                            )
                        }
                        resolved @ LockPathTarget::Entity(..) | resolved @ LockPathTarget::Root => {
                            (
                                webdav_lock_target(self.scope, self.root_folder_id, resolved, deep),
                                None,
                            )
                        }
                    };
                    let model = acquire_after_namespace_lock_on(
                        txn,
                        namespace,
                        LockAcquireCommand {
                            target,
                            mode: if shared {
                                LockMode::Shared
                            } else {
                                LockMode::Exclusive
                            },
                            origin: LockOrigin::WebDav,
                            holder_user_id: Some(self.scope.actor_user_id()),
                            owner_info: owner_info.clone(),
                            timeout: Some(timeout),
                            presentation_path: Some(path_str.clone()),
                        },
                    )
                    .await
                    .map_err(LockAcquireTransactionError::from)?;
                    Ok::<_, LockAcquireTransactionError>((model, target, created))
                })
                .await;
            match transaction_result {
                Ok(result) => break result,
                Err(LockAcquireTransactionError::TargetBecameMissing) => {
                    if path_owned.is_collection() {
                        return Err(backend());
                    }
                    let (parent_id, filename) = path_resolver::resolve_parent_in_scope(
                        self.state.writer_db(),
                        self.scope,
                        &path_owned,
                        self.root_folder_id,
                    )
                    .await
                    .map_err(|error| {
                        if error.kind == DavBackendErrorKind::NotFound {
                            DavLockError::ParentMissing
                        } else {
                            tracing::warn!(error = ?error, path = %path_str, "failed to resolve raced WebDAV lock-null parent");
                            backend()
                        }
                    })?;
                    prepared_empty = Some(
                        PreparedEmptyFile::prepare(
                            self.scope,
                            parent_id,
                            &filename,
                            EmptyFileNameMode::Exact,
                            crate::services::workspace::activity::ActivitySource::Webdav,
                        )
                        .map_err(|error| {
                            tracing::warn!(error = %error, path = %path_str, "failed to stage raced WebDAV lock-null resource");
                            backend()
                        })?,
                    );
                }
                Err(LockAcquireTransactionError::LimitExceeded) => {
                    return Err(DavLockError::LimitExceeded);
                }
                Err(LockAcquireTransactionError::Product(error)) => {
                    if matches!(error, crate::errors::AsterError::ResourceLocked(_)) {
                        // 冲突响应也必须遵守 canonical namespace/root 可见性，
                        // 不能在错误分支退回历史 path 查询而泄露另一个挂载的 token。
                        let lock_root = match self.matching_locks(&path_owned, deep, false).await {
                            Ok(locks) => locks
                                .first()
                                .map(|lock| {
                                    DavPath::new(&encode_href(lock.path()))
                                        .unwrap_or_else(|_| DavPath::root())
                                })
                                .unwrap_or_else(|| path_owned.clone()),
                            Err(_) => path_owned.clone(),
                        };
                        return Err(DavLockError::Conflict { lock_root });
                    }
                    if error.api_error_code()
                        == crate::api::api_error_code::ApiErrorCode::WebdavAccessReadOnly
                    {
                        return Err(DavLockError::Forbidden);
                    }
                    tracing::warn!(error = %error, path = %path_str, "failed to acquire WebDAV lock");
                    return Err(backend());
                }
            }
        };
        if let Some(created) = &created {
            if let Some(prepared) = &prepared_empty {
                prepared.publish_created(&self.state, created);
            } else {
                tracing::warn!(
                    file_id = created.id,
                    path = %path_str,
                    "committed WebDAV lock-null resource has no prepared storage event context"
                );
            }
        }
        if let Some((entity_type, entity_id)) = target.root.entity() {
            self.log_lock_action(entity_type, entity_id, true).await;
        }
        let timeout_at = model.timeout_at.map(metadata::to_system_time);
        Ok(DavLockAcquireResult {
            lock: DavLock {
                token: model.token,
                path: path_owned,
                creator: Some(creator),
                owner: owner_clone,
                timeout_at,
                scope: if shared {
                    DavLockScope::Shared
                } else {
                    DavLockScope::Exclusive
                },
                depth: if deep {
                    DavTreeDepth::Infinity
                } else {
                    DavTreeDepth::Zero
                },
            },
            resource_before: if created.is_none() {
                Existence::Exists
            } else {
                Existence::Missing
            },
        })
    }

    async fn unlock(&self, removal: DavLockRemoval<'_, Self::Target>) -> Result<(), DavLockError> {
        let path = removal.target().path().clone();
        let token = removal.token().to_owned();
        let lock = self
            .mutate_token(
                &path,
                &token,
                crate::services::files::lock::AuthorizedLockMutation::Release,
            )
            .await?;
        if let (Some(kind), Some(id)) = (lock.entity_type(), lock.entity_id()) {
            self.log_lock_action(kind, id, false).await
        }
        Ok(())
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
    )]
    async fn refresh(
        &self,
        renewal: DavLockRenewal<'_, Self::Target>,
    ) -> Result<DavLock, DavLockError> {
        let backend = || DavLockError::Backend(DavBackendError::new(DavBackendErrorKind::Internal));
        let path = renewal.target().path().clone();
        let token = renewal.token().to_owned();
        let timeout = renewal.timeout();
        let txn = transaction::begin_write(self.state.writer_db())
            .await
            .map_err(|error| {
                tracing::warn!(error = %error, "failed to begin WebDAV lock refresh transaction");
                backend()
            })?;
        let access = crate::services::workspace::scope::authorize_workspace_mutation_on(
            &txn,
            self.scope,
            crate::services::workspace::scope::WorkspaceOperation::ManageLock,
            &self.access_constraints,
        )
        .await
        .map_err(|error| {
            if error.api_error_code()
                == crate::api::api_error_code::ApiErrorCode::WebdavAccessReadOnly
            {
                return DavLockError::Forbidden;
            }
            match error {
                crate::errors::AsterError::AuthForbidden(_)
                | crate::errors::AsterError::RecordNotFound(_)
                | crate::errors::AsterError::FileNotFound(_)
                | crate::errors::AsterError::FolderNotFound(_) => DavLockError::TokenMismatch,
                error @ crate::errors::AsterError::DatabaseConnection(_)
                | error @ crate::errors::AsterError::DatabaseOperation(_)
                | error @ crate::errors::AsterError::ConfigError(_)
                | error @ crate::errors::AsterError::InternalError(_)
                | error @ crate::errors::AsterError::ValidationError(_)
                | error @ crate::errors::AsterError::RateLimited(_)
                | error @ crate::errors::AsterError::MailNotConfigured(_)
                | error @ crate::errors::AsterError::MailDeliveryFailed(_)
                | error @ crate::errors::AsterError::AuthInvalidCredentials(_)
                | error @ crate::errors::AsterError::AuthTokenExpired(_)
                | error @ crate::errors::AsterError::AuthTokenInvalid(_)
                | error @ crate::errors::AsterError::AuthPendingActivation(_)
                | error @ crate::errors::AsterError::ContactVerificationInvalid(_)
                | error @ crate::errors::AsterError::ContactVerificationExpired(_)
                | error @ crate::errors::AsterError::AuthTokenMissing(_)
                | error @ crate::errors::AsterError::AuthMfaFailed(_)
                | error @ crate::errors::AsterError::AuthRefreshTokenStale(_)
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
                | error @ crate::errors::AsterError::ResourceLocked(_)
                | error @ crate::errors::AsterError::PreconditionFailed(_)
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
                    tracing::warn!(error = %error, "lock authorization backend failed");
                    backend()
                }
            }
        })?;
        let current = lock_repo::find_by_token(&txn, &token)
            .await
            .map_err(|_| backend())?
            .ok_or(DavLockError::TokenMismatch)?;
        let _grant =
            access
                .for_resource_lock(current.clone())
                .await
                .map_err(|error| match error {
                    crate::errors::AsterError::AuthForbidden(_)
                    | crate::errors::AsterError::RecordNotFound(_)
                    | crate::errors::AsterError::FileNotFound(_)
                    | crate::errors::AsterError::FolderNotFound(_) => DavLockError::TokenMismatch,
                    error @ crate::errors::AsterError::DatabaseConnection(_)
                    | error @ crate::errors::AsterError::DatabaseOperation(_)
                    | error @ crate::errors::AsterError::ConfigError(_)
                    | error @ crate::errors::AsterError::InternalError(_)
                    | error @ crate::errors::AsterError::ValidationError(_)
                    | error @ crate::errors::AsterError::RateLimited(_)
                    | error @ crate::errors::AsterError::MailNotConfigured(_)
                    | error @ crate::errors::AsterError::MailDeliveryFailed(_)
                    | error @ crate::errors::AsterError::AuthInvalidCredentials(_)
                    | error @ crate::errors::AsterError::AuthTokenExpired(_)
                    | error @ crate::errors::AsterError::AuthTokenInvalid(_)
                    | error @ crate::errors::AsterError::AuthPendingActivation(_)
                    | error @ crate::errors::AsterError::ContactVerificationInvalid(_)
                    | error @ crate::errors::AsterError::ContactVerificationExpired(_)
                    | error @ crate::errors::AsterError::AuthTokenMissing(_)
                    | error @ crate::errors::AsterError::AuthMfaFailed(_)
                    | error @ crate::errors::AsterError::AuthRefreshTokenStale(_)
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
                    | error @ crate::errors::AsterError::ResourceLocked(_)
                    | error @ crate::errors::AsterError::PreconditionFailed(_)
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
                        tracing::warn!(error = %error, "lock authorization backend failed");
                        backend()
                    }
                })?;
        let _projected =
            canonical::project_lock_on(&txn, self.scope, self.root_folder_id, &current)
                .await
                .map_err(|_| backend())?
                .ok_or(DavLockError::TokenMismatch)?;
        if !unlock_request_targets_lock_scope(
            _projected.path(),
            _projected.deep(),
            &normalize_path(&path),
        ) {
            return Err(DavLockError::TokenMismatch);
        }
        let namespace = lock_namespace_repo::lock_by_id(&txn, current.namespace_id)
            .await
            .map_err(|_| backend())?;
        let locked = lock_repo::find_by_token_for_update(&txn, &token)
            .await
            .map_err(|_| backend())?
            .ok_or(DavLockError::TokenMismatch)?;
        if locked.namespace_id != current.namespace_id
            || locked.root_kind != current.root_kind
            || locked.root_folder_id != current.root_folder_id
            || locked.root_file_id != current.root_file_id
        {
            return Err(DavLockError::TokenMismatch);
        }
        let now = Utc::now();
        if locked.timeout_at.is_some_and(|expires| expires <= now) {
            return Err(DavLockError::TokenMismatch);
        }
        let projected = canonical::project_lock_on(&txn, self.scope, self.root_folder_id, &locked)
            .await
            .map_err(|_| backend())?
            .ok_or(DavLockError::TokenMismatch)?;
        if !unlock_request_targets_lock_scope(
            projected.path(),
            projected.deep(),
            &normalize_path(&path),
        ) {
            return Err(DavLockError::TokenMismatch);
        }
        let timeout = chrono::Duration::from_std(timeout).map_err(|error| {
            tracing::warn!(error = %error, "invalid WebDAV lock refresh timeout");
            backend()
        })?;
        let mut active = locked.into_active_model();
        active.timeout_at = Set(Some(
            now.checked_add_signed(timeout)
                .unwrap_or(chrono::DateTime::<chrono::Utc>::MAX_UTC),
        ));
        let updated = active.update(&txn).await.map_err(|_| backend())?;
        lock_namespace_repo::increment_generation(&txn, namespace)
            .await
            .map_err(|_| backend())?;
        transaction::commit(txn).await.map_err(|_| backend())?;
        Ok(model_to_dav_lock(&updated))
    }

    async fn discover(&self, target: &Self::Target) -> Result<Vec<DavLock>, DavBackendError> {
        if matches!(
            target.state(),
            super::DriveDavTargetState::DeltavRevision(_)
        ) {
            return Ok(Vec::new());
        }
        Ok(self
            .matching_locks(target.path(), false, true)
            .await?
            .iter()
            .map(model_to_dav_lock)
            .collect())
    }

    async fn discover_members(
        &self,
        collection: &Self::Target,
    ) -> Result<Vec<DavLock>, DavBackendError> {
        if matches!(
            collection.state(),
            super::DriveDavTargetState::DeltavRevision(_)
        ) {
            return Ok(Vec::new());
        }
        let db = self.state.writer_db();
        crate::services::workspace::scope::authorize_workspace_on(
            db,
            self.scope,
            crate::services::workspace::scope::WorkspaceOperation::ReadMetadata,
            &self.access_constraints,
        )
        .await
        .map_err(|error| match error {
            crate::errors::AsterError::AuthForbidden(_) => {
                DavBackendError::new(DavBackendErrorKind::Forbidden)
            }
            crate::errors::AsterError::DatabaseConnection(_)
            | crate::errors::AsterError::DatabaseOperation(_)
            | crate::errors::AsterError::ConfigError(_)
            | crate::errors::AsterError::InternalError(_)
            | crate::errors::AsterError::ValidationError(_)
            | crate::errors::AsterError::RecordNotFound(_)
            | crate::errors::AsterError::RateLimited(_)
            | crate::errors::AsterError::MailNotConfigured(_)
            | crate::errors::AsterError::MailDeliveryFailed(_)
            | crate::errors::AsterError::AuthInvalidCredentials(_)
            | crate::errors::AsterError::AuthTokenExpired(_)
            | crate::errors::AsterError::AuthTokenInvalid(_)
            | crate::errors::AsterError::AuthPendingActivation(_)
            | crate::errors::AsterError::ContactVerificationInvalid(_)
            | crate::errors::AsterError::ContactVerificationExpired(_)
            | crate::errors::AsterError::AuthTokenMissing(_)
            | crate::errors::AsterError::AuthMfaFailed(_)
            | crate::errors::AsterError::AuthRefreshTokenStale(_)
            | crate::errors::AsterError::FileNotFound(_)
            | crate::errors::AsterError::FileTooLarge(_)
            | crate::errors::AsterError::FileTypeNotAllowed(_)
            | crate::errors::AsterError::FileUploadFailed(_)
            | crate::errors::AsterError::PayloadTooLarge(_)
            | crate::errors::AsterError::StoragePolicyNotFound(_)
            | crate::errors::AsterError::StorageDriverError(_)
            | crate::errors::AsterError::StorageQuotaExceeded(_)
            | crate::errors::AsterError::UnsupportedDriver(_)
            | crate::errors::AsterError::FolderNotFound(_)
            | crate::errors::AsterError::ShareNotFound(_)
            | crate::errors::AsterError::ShareExpired(_)
            | crate::errors::AsterError::SharePasswordRequired(_)
            | crate::errors::AsterError::ShareDownloadLimit(_)
            | crate::errors::AsterError::UploadSessionNotFound(_)
            | crate::errors::AsterError::UploadSessionExpired(_)
            | crate::errors::AsterError::ChunkUploadFailed(_)
            | crate::errors::AsterError::UploadAssemblyFailed(_)
            | crate::errors::AsterError::ThumbnailGenerationFailed(_)
            | crate::errors::AsterError::ResourceLocked(_)
            | crate::errors::AsterError::PreconditionFailed(_)
            | crate::errors::AsterError::UploadAssembling(_)
            | crate::errors::AsterError::AuthRefreshTokenReuseDetected(_)
            | crate::errors::AsterError::OperationResourceLimitExceeded(_)
            | crate::errors::AsterError::Conflict(_)
            | crate::errors::AsterError::UploadTargetCapacityInsufficient(_)
            | crate::errors::AsterError::UploadStagingCapacityInsufficient(_)
            | crate::errors::AsterError::ExternalAuthProviderUnavailable(_)
            | crate::errors::AsterError::ExternalAuthProviderInvalid(_)
            | crate::errors::AsterError::TaskInterrupted(_)
            | crate::errors::AsterError::ServiceUnavailable(_) => {
                DavBackendError::new(DavBackendErrorKind::Internal)
            }
        })?;
        let locks = match find_lock_namespace(db, self.scope)
            .await
            .map_err(|_| DavBackendError::new(DavBackendErrorKind::Internal))?
        {
            Some(namespace) => {
                canonical::projected_locks_on(db, namespace.id, self.scope, self.root_folder_id)
                    .await
                    .map_err(|_| DavBackendError::new(DavBackendErrorKind::Internal))?
            }
            None => Vec::new(),
        };
        let mut remaining_metadata = LOCK_DISCOVERY_METADATA_BUDGET;
        reserve_lock_metadata(
            &mut remaining_metadata,
            collection.path().as_bytes().len().saturating_add(128),
        )?;
        let mut selected = Vec::new();
        for lock in locks {
            let projected = model_to_dav_lock(&lock);
            if !lock_matches_collection_or_member(collection.path(), &projected) {
                continue;
            }
            let cost = dav_lock_allocation_cost(&projected);
            reserve_lock_metadata(&mut remaining_metadata, cost)?;
            selected.push(projected);
        }
        Ok(selected)
    }

    async fn conflicting_locks(
        &self,
        target: &Self::Target,
        depth: DavTreeDepth,
    ) -> Result<Vec<DavLock>, DavBackendError> {
        if matches!(
            target.state(),
            super::DriveDavTargetState::DeltavRevision(_)
        ) {
            return Ok(Vec::new());
        }
        Ok(self
            .matching_locks(target.path(), depth == DavTreeDepth::Infinity, false)
            .await?
            .iter()
            .map(model_to_dav_lock)
            .collect())
    }
}

fn lock_matches_collection_or_member(collection: &DavPath, lock: &DavLock) -> bool {
    if lock.covers(collection) {
        return true;
    }
    let collection = normalize_path(collection);
    let collection = collection.trim_end_matches('/');
    match lock.path.parent() {
        Some(parent) => normalize_path(&parent).trim_end_matches('/') == collection,
        None => false,
    }
}

// ── Helpers ─────────────────────────────────────────────────────────

fn normalize_path(path: &DavPath) -> String {
    let raw = path.as_str().to_owned();
    if raw.is_empty() || raw == "/" {
        "/".to_string()
    } else {
        raw
    }
}

fn dav_path_ancestors(path: &DavPath) -> Vec<DavPath> {
    let mut ancestors = Vec::new();
    let mut current = Some(path.clone());
    while let Some(path) = current {
        current = path.parent();
        ancestors.push(path);
    }
    ancestors.reverse();
    ancestors
}

fn lock_workspace(scope: WorkspaceStorageScope) -> LockWorkspace {
    match scope {
        WorkspaceStorageScope::Personal { user_id } => LockWorkspace::Personal { user_id },
        WorkspaceStorageScope::Team { team_id, .. } => LockWorkspace::Team { team_id },
    }
}

async fn find_lock_namespace<C: ConnectionTrait>(
    db: &C,
    scope: WorkspaceStorageScope,
) -> crate::errors::Result<Option<resource_lock_namespace::Model>> {
    let (workspace_type, workspace_id) = lock_workspace(scope).persistence_key();
    lock_namespace_repo::find_by_workspace(db, workspace_type, workspace_id).await
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LockPathTarget {
    Entity(EntityType, i64),
    Root,
    Missing,
}

fn webdav_lock_target(
    scope: WorkspaceStorageScope,
    root_folder_id: Option<i64>,
    resolved: LockPathTarget,
    deep: bool,
) -> LockTarget {
    let workspace = lock_workspace(scope);
    let root = match resolved {
        LockPathTarget::Entity(EntityType::File, file_id) => LockRoot::File { file_id },
        LockPathTarget::Entity(EntityType::Folder, folder_id) => LockRoot::Folder { folder_id },
        LockPathTarget::Root => root_folder_id.map_or(LockRoot::WorkspaceRoot, |folder_id| {
            LockRoot::Folder { folder_id }
        }),
        LockPathTarget::Missing => LockRoot::WorkspaceRoot,
    };
    LockTarget {
        workspace,
        root,
        depth: if deep {
            LockDepth::Infinity
        } else {
            LockDepth::Resource
        },
    }
}

/// Resolve a WebDAV path without collapsing virtual roots and missing resources.
async fn resolve_path_to_entity<C: ConnectionTrait>(
    db: &C,
    scope: WorkspaceStorageScope,
    root_folder_id: Option<i64>,
    path: &DavPath,
) -> Result<LockPathTarget, DavBackendError> {
    match path_resolver::resolve_path_in_scope(db, scope, path, root_folder_id).await {
        Ok(ResolvedNode::File(f)) => Ok(LockPathTarget::Entity(EntityType::File, f.id)),
        Ok(ResolvedNode::Folder(f)) => Ok(LockPathTarget::Entity(EntityType::Folder, f.id)),
        Ok(ResolvedNode::Root) => Ok(LockPathTarget::Root),
        Err(error) if error.kind == DavBackendErrorKind::NotFound => Ok(LockPathTarget::Missing),
        Err(error) => Err(error),
    }
}

fn root_lock_target(
    scope: WorkspaceStorageScope,
    root_folder_id: Option<i64>,
) -> (ResourceLockTargetType, i64) {
    if let Some(folder_id) = root_folder_id {
        return (ResourceLockTargetType::Folder, folder_id);
    }
    match scope {
        WorkspaceStorageScope::Personal { user_id } => {
            (ResourceLockTargetType::PersonalRoot, user_id)
        }
        WorkspaceStorageScope::Team { team_id, .. } => (ResourceLockTargetType::TeamRoot, team_id),
    }
}

async fn lock_target_entity<C: aster_forge_db::transaction::InTransaction>(
    db: &C,
    entity_type: ResourceLockTargetType,
    entity_id: i64,
) -> crate::errors::Result<()> {
    match entity_type {
        ResourceLockTargetType::File => {
            file_repo::lock_by_id(db, entity_id).await?;
        }
        ResourceLockTargetType::Folder => {
            folder_repo::lock_by_id(db, entity_id).await?;
        }
        ResourceLockTargetType::PersonalRoot => {
            user_repo::lock_profile_by_id(db, entity_id).await?;
        }
        ResourceLockTargetType::TeamRoot => {
            team_repo::lock_by_id(db, entity_id).await?;
        }
    }
    Ok(())
}

/// Why a mutation's in-transaction lock recheck refused or failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MutationLockFailure {
    Locked(DavLockRefusal),
    Backend(DavBackendError),
}

/// Revalidates every lock that overlaps one mutation target on the caller's transaction.
///
/// Locks are held with `FOR UPDATE` under the workspace namespace lock and judged by Forge's
/// [`DavMutationCredentials::blocking_lock`], so the creator principal and the submitted tokens
/// follow the same rules as the protocol layer. Backend lookup errors fail closed.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
pub(crate) async fn revalidate_mutation_locks<C: aster_forge_db::transaction::InTransaction>(
    db: &C,
    namespace_id: i64,
    scope: WorkspaceStorageScope,
    root_folder_id: Option<i64>,
    path: &DavPath,
    deep: bool,
    credentials: &DavMutationCredentials,
) -> Result<(), MutationLockFailure> {
    let resolved = resolve_path_to_entity(db, scope, root_folder_id, path)
        .await
        .map_err(MutationLockFailure::Backend)?;
    if resolved == LockPathTarget::Missing {
        return Ok(());
    }
    let target = webdav_lock_target(scope, root_folder_id, resolved, deep);
    let now = Utc::now();
    let now_system = metadata::to_system_time(now);
    let rows = lock_repo::find_all_by_namespace_for_update(db, namespace_id)
        .await
        .map_err(|error| MutationLockFailure::Backend(super::to_backend_error(error)))?;
    let mut locks = Vec::new();
    for row in &rows {
        if row.timeout_at.is_some_and(|expires| expires <= now) {
            continue;
        }
        if !crate::services::files::lock::lock_overlaps_target_on(db, row, target)
            .await
            .map_err(|error| MutationLockFailure::Backend(super::to_backend_error(error)))?
        {
            continue;
        }
        match canonical::project_lock_on(db, scope, root_folder_id, row)
            .await
            .map_err(|error| MutationLockFailure::Backend(super::to_backend_error(error)))?
        {
            Some(projected) => locks.push(model_to_dav_lock(&projected)),
            // 看不到祖先 token 不表示该锁不存在。仍拒绝修改，但不泄露挂载外信息。
            None => locks.push(DavLock {
                token: String::new(),
                path: DavPath::root(),
                creator: None,
                owner: None,
                timeout_at: row.timeout_at.map(metadata::to_system_time),
                scope: if row.shared() {
                    DavLockScope::Shared
                } else {
                    DavLockScope::Exclusive
                },
                depth: if row.deep() {
                    DavTreeDepth::Infinity
                } else {
                    DavTreeDepth::Zero
                },
            }),
        }
    }
    let roots = locks
        .iter()
        .map(|lock| lock.path.segments().collect::<Vec<_>>())
        .collect::<Vec<_>>();
    let facts = locks
        .iter()
        .zip(&roots)
        .map(|(lock, root)| DavLockFacts::new(lock, root))
        .collect::<Vec<_>>();
    let segments = path.segments().collect::<Vec<_>>();
    let depth = if deep {
        DavTreeDepth::Infinity
    } else {
        DavTreeDepth::Zero
    };
    match credentials.blocking_lock(&segments, depth, &facts, now_system) {
        Some(blocking) => {
            let lock_root = locks
                .get(blocking.index())
                .map_or_else(DavPath::root, |lock| lock.path.clone());
            Err(MutationLockFailure::Locked(
                blocking.refusal(&lock_root, path),
            ))
        }
        None => Ok(()),
    }
}

/// Serializes mutation preconditions with LOCK acquisition on the target and every materialized
/// ancestor lock root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LockMutationAncestorError {
    Conflict,
    Backend,
}

pub(crate) struct WebDavLockMutation<'a, C: aster_forge_db::transaction::InTransaction> {
    db: &'a C,
    namespace: resource_lock_namespace::Model,
    projection_changed: bool,
    // 事务内、变更前的 canonical 投影。删除/覆盖后路径可能已不可解析，
    // 仍按这些已验证的锁 ID 清理/重绑定，绝不重新用历史 path 全局选锁。
    projected_before: Vec<resource_lock::Model>,
}

impl<'a, C: aster_forge_db::transaction::InTransaction> WebDavLockMutation<'a, C> {
    pub(crate) async fn begin(
        db: &'a C,
        scope: WorkspaceStorageScope,
    ) -> Result<Self, LockMutationAncestorError> {
        let (workspace_type, workspace_id) = lock_workspace(scope).persistence_key();
        let namespace = lock_namespace_repo::ensure_and_lock(db, workspace_type, workspace_id)
            .await
            .map_err(|error| {
                tracing::warn!(error = %error, ?scope, "failed to lock WebDAV resource-lock namespace");
                LockMutationAncestorError::Backend
            })?;
        Ok(Self {
            db,
            namespace,
            projection_changed: false,
            projected_before: Vec::new(),
        })
    }

    pub(crate) fn namespace_id(&self) -> i64 {
        self.namespace.id
    }

    pub(crate) async fn lock_ancestor_entities(
        &mut self,
        scope: WorkspaceStorageScope,
        root_folder_id: Option<i64>,
        path: &DavPath,
    ) -> Result<(), LockMutationAncestorError> {
        let projected =
            canonical::projected_locks_on(self.db, self.namespace.id, scope, root_folder_id)
                .await
                .map_err(|_| LockMutationAncestorError::Backend)?;
        self.projected_before = projected;
        let target = path.as_str();
        for ancestor in dav_path_ancestors(path) {
            match resolve_path_to_entity(self.db, scope, root_folder_id, &ancestor).await {
                Ok(LockPathTarget::Entity(entity_type, entity_id)) => {
                    lock_target_entity(self.db, entity_type.into(), entity_id)
                        .await
                        .map_err(|error| {
                            tracing::warn!(error = %error, path = %ancestor.as_str(), "failed to lock WebDAV mutation ancestor");
                            LockMutationAncestorError::Backend
                        })?;
                }
                Ok(LockPathTarget::Root) => {
                    let (entity_type, entity_id) = root_lock_target(scope, root_folder_id);
                    lock_target_entity(self.db, entity_type, entity_id)
                        .await
                        .map_err(|error| {
                            tracing::warn!(error = %error, path = %ancestor.as_str(), "failed to lock WebDAV mutation root");
                            LockMutationAncestorError::Backend
                        })?;
                }
                Ok(LockPathTarget::Missing)
                    if ancestor.as_str().trim_end_matches('/') == target.trim_end_matches('/') => {}
                Ok(LockPathTarget::Missing) => {
                    tracing::warn!(path = %ancestor.as_str(), "WebDAV mutation ancestor is missing");
                    return Err(LockMutationAncestorError::Conflict);
                }
                Err(error) => {
                    tracing::warn!(error = %error, path = %ancestor.as_str(), "failed to resolve WebDAV mutation ancestor");
                    return Err(LockMutationAncestorError::Backend);
                }
            }
        }
        Ok(())
    }

    /// Deletes roots selected from the transaction's canonical pre-mutation projection.
    pub(crate) async fn delete_rooted_locks(&mut self, path: &DavPath) -> Result<(), DavLockError> {
        let path_str = normalize_path(path);
        let locks = self.projected_before.clone();
        for lock in locks {
            if lock_path_is_under(&path_str, lock.path()) {
                delete_lock(self.db, &lock).await?;
                self.projection_changed = true;
            }
        }
        Ok(())
    }

    /// Retain the destination root's canonical lock IDs so COPY can rebind every shared lock.
    pub(crate) async fn delete_descendant_rooted_locks(
        &mut self,
        path: &DavPath,
    ) -> Result<(), DavLockError> {
        let path_str = normalize_path(path);
        let locks = self.projected_before.clone();
        for lock in locks {
            if lock.path().trim_end_matches('/') != path_str.trim_end_matches('/')
                && lock_path_is_under(&path_str, lock.path())
            {
                delete_lock(self.db, &lock).await?;
                self.projection_changed = true;
            }
        }
        Ok(())
    }

    pub(crate) async fn rebind_destination_root_locks(
        &mut self,
        path: &DavPath,
        entity_type: EntityType,
        entity_id: i64,
    ) -> Result<(), DavLockError> {
        let path_str = normalize_path(path);
        let locks = self.projected_before.clone();
        for snapshot in locks {
            if snapshot.path().trim_end_matches('/') != path_str.trim_end_matches('/') {
                continue;
            }
            let current = lock_repo::find_by_id_for_update(self.db, snapshot.id)
                .await
                .map_err(|_| {
                    DavLockError::Backend(DavBackendError::new(DavBackendErrorKind::Internal))
                })?
                .ok_or_else(|| {
                    DavLockError::Backend(DavBackendError::new(DavBackendErrorKind::Internal))
                })?;
            let mut active = current.into_active_model();
            let (kind, folder_id, file_id) = match entity_type {
                EntityType::File => (
                    aster_drive_model::types::LockRootKind::File,
                    None,
                    Some(entity_id),
                ),
                EntityType::Folder => (
                    aster_drive_model::types::LockRootKind::Folder,
                    Some(entity_id),
                    None,
                ),
            };
            active.root_kind = Set(kind);
            active.root_folder_id = Set(folder_id);
            active.root_file_id = Set(file_id);
            active.lockroot_path = Set(Some(path_str.clone()));
            active.update(self.db).await.map_err(|_| {
                DavLockError::Backend(DavBackendError::new(DavBackendErrorKind::Internal))
            })?;
            self.projection_changed = true;
        }
        Ok(())
    }

    pub(crate) async fn has_locks_rooted_below(
        &self,
        path: &DavPath,
    ) -> Result<bool, DavLockError> {
        let path_str = normalize_path(path);
        Ok(self.projected_before.iter().any(|lock| {
            lock.path().trim_end_matches('/') != path_str.trim_end_matches('/')
                && lock_path_is_under(&path_str, lock.path())
        }))
    }

    pub(crate) async fn finish(self) -> Result<(), DavLockError> {
        if self.projection_changed {
            lock_namespace_repo::increment_generation(self.db, self.namespace)
                .await
                .map_err(|error| {
                    tracing::warn!(error = %error, "failed to advance WebDAV lock namespace generation");
                    DavLockError::Backend(DavBackendError::new(DavBackendErrorKind::Internal))
                })?;
        }
        Ok(())
    }
}

async fn delete_lock<C: ConnectionTrait>(
    db: &C,
    lock: &resource_lock::Model,
) -> Result<(), DavLockError> {
    lock_repo::delete_by_id(db, lock.id)
        .await
        .map_err(|error| {
            tracing::warn!(lock_id = lock.id, error = %error, "failed to delete WebDAV lock");
            DavLockError::Backend(DavBackendError::new(DavBackendErrorKind::Internal))
        })?;
    Ok(())
}

fn lock_path_is_under(parent: &str, child: &str) -> bool {
    parent == child || path_is_ancestor(parent, child)
}

fn unlock_request_targets_lock_scope(lock_path: &str, lock_deep: bool, request_path: &str) -> bool {
    lock_path == request_path || lock_deep && path_is_ancestor(lock_path, request_path)
}

fn path_is_ancestor(parent: &str, child: &str) -> bool {
    if parent == child {
        return false;
    }
    if parent == "/" {
        return child.starts_with('/');
    }
    if parent.ends_with('/') {
        return child.starts_with(parent);
    }
    child
        .strip_prefix(parent)
        .is_some_and(|suffix| suffix.starts_with('/'))
}

const LOCK_DISCOVERY_METADATA_BUDGET: usize = 16 * 1024 * 1024;

fn reserve_lock_metadata(remaining: &mut usize, bytes: usize) -> Result<(), DavBackendError> {
    *remaining = remaining
        .checked_sub(bytes)
        .ok_or_else(|| DavBackendError::new(DavBackendErrorKind::StorageLimit))?;
    Ok(())
}

fn dav_lock_allocation_cost(lock: &DavLock) -> usize {
    std::mem::size_of::<DavLock>()
        .saturating_add(lock.token.capacity())
        .saturating_add(lock.path.as_bytes().len())
        .saturating_add(lock.owner.as_ref().map_or(0, |owner| owner.as_str().len()))
        .saturating_add(
            lock.creator
                .as_ref()
                .map_or(0, |creator| creator.as_str().len()),
        )
}

fn model_to_dav_lock(lock: &resource_lock::Model) -> DavLock {
    let dav_path = DavPath::new(&encode_href(lock.path())).unwrap_or_else(|_| DavPath::root());
    let creator = match lock.origin {
        LockOrigin::WebDav => lock
            .holder_user_id
            .and_then(|id| DavPrincipalId::new(id.to_string())),
        LockOrigin::Product | LockOrigin::Wopi => None,
    };
    let owner =
        lock_owner_xml(lock).and_then(|xml| DavXmlFragment::from_stored(xml.as_bytes()).ok());
    DavLock {
        token: lock.token.clone(),
        path: dav_path,
        creator,
        owner,
        timeout_at: lock.timeout_at.map(metadata::to_system_time),
        scope: if lock.shared() {
            DavLockScope::Shared
        } else {
            DavLockScope::Exclusive
        },
        depth: if lock.deep() {
            DavTreeDepth::Infinity
        } else {
            DavTreeDepth::Zero
        },
    }
}

fn lock_owner_xml(lock: &resource_lock::Model) -> Option<String> {
    match crate::services::files::lock::deserialize_resource_lock_owner_info(lock).ok()? {
        Some(crate::services::files::lock::ResourceLockOwnerInfo::Webdav(payload)) => {
            Some(payload.xml)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::LockAcquireTransactionError;

    #[test]
    fn lock_acquire_transaction_errors_have_stable_diagnostics() {
        assert_eq!(
            LockAcquireTransactionError::TargetBecameMissing.to_string(),
            "WebDAV LOCK target became missing"
        );
        assert_eq!(
            LockAcquireTransactionError::LimitExceeded.to_string(),
            "WebDAV active lock limit exceeded"
        );
        assert_eq!(
            LockAcquireTransactionError::Product(crate::errors::AsterError::internal_error(
                "quota lookup failed"
            ))
            .to_string(),
            "Internal Server Error: quota lookup failed"
        );
    }
}
