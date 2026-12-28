//! Administrator authorization is separate from resource ownership and storage delivery.
mod download;
mod types;
mod workspace;

pub use download::{download, init_download};
pub use types::*;
pub use workspace::{
    AdminFolderInfo, AdminWorkspaceContents, AdminWorkspaceQuery, get_file, get_folder,
    get_thumbnail, list_trash, list_versions, list_workspace,
};

use crate::{
    api::api_error_code::ApiErrorCode,
    db::repository::{admin_content_access_repo, config_repo, team_repo, user_repo},
    errors::{Result, auth_forbidden_with_code},
    runtime::SharedRuntimeState,
    services::{auth::local::Claims, ops::audit, workspace::scope::WorkspaceResourceScope},
};
use aster_drive_model::entities::admin_content_access;
use aster_forge_db::clock::WaitBound;
use chrono::Duration;
use sea_orm::Set;

use crate::config::definitions::ADMIN_WORKSPACE_CONTENT_ACCESS_ENABLED_KEY;
const ACCESS_TTL_SECONDS: i64 = 10 * 60;

fn denied(code: ApiErrorCode) -> crate::errors::AsterError {
    auth_forbidden_with_code(code, "administrator content access denied")
}

/// Deletes expired administrator content-access grants and returns how many were removed.
pub async fn cleanup_expired(state: &impl SharedRuntimeState) -> Result<u64> {
    let now = state
        .clock()
        .now_unlocked(WaitBound::RowLocksOf("an admin content access transaction"))?;
    admin_content_access_repo::delete_expired(state.writer_db(), now).await
}

/// Read the authority, not a potentially stale per-instance configuration projection.
pub async fn is_enabled(state: &impl SharedRuntimeState) -> Result<bool> {
    Ok(config_repo::find_by_key(
        state.system_config(),
        ADMIN_WORKSPACE_CONTENT_ACCESS_ENABLED_KEY,
    )
    .await?
    .and_then(|m| crate::config::bool_like::parse_bool_like(&m.value))
    .unwrap_or(false))
}

async fn require_target(
    state: &impl SharedRuntimeState,
    scope: &AccessScope,
) -> Result<WorkspaceResourceScope> {
    let resource = match scope.scope_kind {
        AdminScopeKind::Personal => WorkspaceResourceScope::Personal {
            user_id: scope.target_id,
        },
        AdminScopeKind::Team => WorkspaceResourceScope::Team {
            team_id: scope.target_id,
        },
    };
    // 管理端的错误契约隐藏目标不存在/失效细节；生命周期决策由统一授权模块拥有。
    crate::services::workspace::scope::authorize_resource_lifecycle_on(state.writer_db(), resource)
        .await
        .map_err(|error| match error {
            crate::errors::AsterError::RecordNotFound(_)
            | crate::errors::AsterError::AuthForbidden(_) => {
                denied(ApiErrorCode::AdminContentTargetUnavailable)
            }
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
            | error @ crate::errors::AsterError::FileNotFound(_)
            | error @ crate::errors::AsterError::FileTooLarge(_)
            | error @ crate::errors::AsterError::FileTypeNotAllowed(_)
            | error @ crate::errors::AsterError::FileUploadFailed(_)
            | error @ crate::errors::AsterError::PayloadTooLarge(_)
            | error @ crate::errors::AsterError::StoragePolicyNotFound(_)
            | error @ crate::errors::AsterError::StorageDriverError(_)
            | error @ crate::errors::AsterError::StorageQuotaExceeded(_)
            | error @ crate::errors::AsterError::UnsupportedDriver(_)
            | error @ crate::errors::AsterError::FolderNotFound(_)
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
            | error @ crate::errors::AsterError::ServiceUnavailable(_) => error,
        })?;
    Ok(resource)
}

fn validate_request(request: &CreateAdminContentAccess) -> Result<WorkspaceAccess> {
    let reason = request
        .reason
        .ok_or_else(|| denied(ApiErrorCode::AdminContentReasonRequired))?;
    if request.target_id <= 0
        || request
            .remark
            .as_ref()
            .is_some_and(|s| s.chars().count() > 500 || s.chars().any(|c| c.is_control()))
    {
        return Err(crate::errors::AsterError::validation_error(
            "invalid content access request",
        ));
    }
    Ok(WorkspaceAccess {
        scope: AccessScope {
            scope_kind: request.scope_kind,
            target_id: request.target_id,
        },
        reason,
        remark: request
            .remark
            .as_ref()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty()),
    })
}

/// Creates a short-lived administrator content access grant after verifying
/// the actor's authority and the target's existence, and writes the audit entry.
pub async fn create(
    state: &impl SharedRuntimeState,
    claims: &Claims,
    ctx: &audit::AuditContext,
    request: &CreateAdminContentAccess,
) -> Result<AdminContentAccessInfo> {
    crate::services::workspace::scope::authorize_admin_actor(
        state,
        claims,
        crate::services::workspace::scope::AdminContentOperation::Inspect,
    )
    .await?;
    let payload = validate_request(request)?;
    require_target(state, &payload.scope).await?;
    let txn = aster_forge_db::transaction::begin_write(state.writer_db()).await?;
    let id = uuid::Uuid::new_v4().simple().to_string();
    let now = state
        .clock()
        .now_unlocked(WaitBound::RowLocksOf("an admin content access transaction"))?;
    let info = persist(
        &txn,
        claims,
        &AccessPayload::Workspace(payload.clone()),
        &id,
        now,
    )
    .await?;
    record(
        state,
        &txn,
        ctx,
        &payload.scope,
        Some(&payload),
        audit::AuditAction::AdminWorkspaceInspect,
        (None, None),
        "authorized",
    )
    .await?;
    aster_forge_db::transaction::commit(txn).await?;
    Ok(info)
}

async fn persist<C: sea_orm::ConnectionTrait>(
    db: &C,
    claims: &Claims,
    payload: &AccessPayload,
    id: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<AdminContentAccessInfo> {
    let expires_at = now
        .checked_add_signed(Duration::seconds(ACCESS_TTL_SECONDS))
        .unwrap_or(chrono::DateTime::<chrono::Utc>::MAX_UTC);
    let id = id.to_owned();
    let encoded = serde_json::to_string(payload)
        .map_err(|_| crate::errors::AsterError::internal_error("cannot encode content access"))?;
    admin_content_access_repo::insert(
        db,
        admin_content_access::ActiveModel {
            id: Set(id.clone()),
            actor_user_id: Set(claims.user_id),
            session_id: Set(claims.sid.clone()),
            payload: Set(encoded),
            expires_at: Set(expires_at),
        },
    )
    .await?;
    Ok(AdminContentAccessInfo { id, expires_at })
}

#[expect(
    clippy::too_many_arguments,
    reason = "the record binds the state, transaction, actor context, access scope, inspection, action, target and result in one audited entry"
)]
pub(super) async fn record<S: SharedRuntimeState>(
    state: &S,
    txn: &impl aster_forge_db::transaction::InTransaction,
    ctx: &audit::AuditContext,
    scope: &AccessScope,
    inspection: Option<&WorkspaceAccess>,
    action: audit::AuditAction,
    target: (Option<i64>, Option<i64>),
    result: &str,
) -> Result<()> {
    let (entity_type, entity_id) = match scope.scope_kind {
        AdminScopeKind::Team => (audit::AuditEntityType::Team, scope.target_id),
        AdminScopeKind::Personal => (audit::AuditEntityType::User, scope.target_id),
    };
    // Snapshot target identity with the evidence; later account renames must not rewrite history.
    let entity_name = match scope.scope_kind {
        AdminScopeKind::Personal => {
            user_repo::find_by_id(txn, state.account_store(), scope.target_id)
                .await?
                .username
        }
        AdminScopeKind::Team => team_repo::find_by_id(txn, scope.target_id).await?.name,
    };
    let mut details = serde_json::json!({
        "scope_kind": scope.scope_kind, "target_id": scope.target_id,
        "file_id": target.0, "revision_id": target.1,
        "result": result, "source": "admin",
    });
    if let Some(inspection) = inspection
        && let Some(object) = details.as_object_mut()
    {
        object.insert("reason".to_string(), serde_json::json!(inspection.reason));
        if let Some(remark) = &inspection.remark {
            object.insert("remark".to_string(), serde_json::json!(remark));
        }
    }
    audit::log_required(
        txn,
        state,
        audit::AuditLogInput {
            ctx,
            action,
            entity_type,
            entity_id: Some(entity_id),
            entity_name: Some(&entity_name),
        },
        details,
    )
    .await
}
