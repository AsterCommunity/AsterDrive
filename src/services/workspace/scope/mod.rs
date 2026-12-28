//! 统一描述“当前操作落在哪个工作空间里”。
//!
//! 个人空间和团队空间共用大部分文件主链路，但权限和资源归属并不完全相同。
//! 这里负责把 scope 相关规则收口，避免每个上层 service 都自己拼一套
//! `user_id` / `team_id` / `actor_user_id` 判断。

mod authorization;
mod cache;
mod resource_access;
pub(crate) use resource_access::{
    AdminContentOperation, AuthorizedResourceRead, authorize_admin_actor,
    authorize_admin_content_access, authorize_resource_lifecycle_on, authorize_share_resources_on,
};

pub(crate) use authorization::{
    AuthorizedFileCreation, AuthorizedResourceLock, AuthorizedWorkspaceAccess,
    WorkspaceAccessConstraints, WorkspaceOperation, authorize_workspace_mutation,
    authorize_workspace_mutation_on, authorize_workspace_on, require_task_control_on,
};

use crate::api::api_error_code::ApiErrorCode;
use crate::db::repository::{file_repo, folder_repo, team_member_repo, team_repo, user_repo};
use crate::errors::{AsterError, Result, auth_forbidden_with_code};
use crate::runtime::SharedRuntimeState;
use aster_drive_model::entities::{file, folder};
use aster_drive_model::types::TeamMemberRole;
use sea_orm::ConnectionTrait;
use serde::{Deserialize, Serialize};

/// scope 同时表达“资源属于哪个空间”和“是谁在操作”。
///
/// 个人空间里两者通常是同一个人；团队空间里则必须同时保留 `team_id`
/// 和 `actor_user_id`，否则后续无法同时做成员校验和归属校验。
#[derive(Clone, Copy, Debug)]
pub(crate) enum WorkspaceStorageScope {
    Personal { user_id: i64 },
    Team { team_id: i64, actor_user_id: i64 },
}

/// 只描述资源归属空间，不携带当前操作者。
///
/// 后台维护、公开分享等路径经常只需要“按哪个用户/团队记账或过滤资源”，
/// 不能为了复用 `WorkspaceStorageScope` 而伪造 `actor_user_id`。
#[derive(Clone, Copy, Debug)]
pub(crate) enum WorkspaceResourceScope {
    Personal { user_id: i64 },
    Team { team_id: i64 },
}

impl From<WorkspaceStorageScope> for WorkspaceResourceScope {
    fn from(scope: WorkspaceStorageScope) -> Self {
        match scope {
            WorkspaceStorageScope::Personal { user_id } => Self::Personal { user_id },
            WorkspaceStorageScope::Team { team_id, .. } => Self::Team { team_id },
        }
    }
}

impl WorkspaceResourceScope {
    pub(crate) fn from_folder_model(folder: &folder::Model) -> Result<Self> {
        if let Some(team_id) = folder.team_id {
            Ok(Self::Team { team_id })
        } else {
            let user_id = folder.owner_user_id.ok_or_else(|| {
                auth_forbidden_with_code(
                    ApiErrorCode::WorkspaceScopeDenied,
                    "folder missing both team_id and owner_user_id: data integrity violation",
                )
            })?;
            Ok(Self::Personal { user_id })
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct CachedTeamAccess {
    team_id: i64,
    policy_group_id: Option<i64>,
    role: TeamMemberRole,
}

impl From<team_member_repo::ActiveTeamAccessSnapshot> for CachedTeamAccess {
    fn from(snapshot: team_member_repo::ActiveTeamAccessSnapshot) -> Self {
        Self {
            team_id: snapshot.team_id,
            policy_group_id: snapshot.policy_group_id,
            role: snapshot.role,
        }
    }
}

pub(crate) async fn invalidate_team_access_cache_for_team(
    state: &impl SharedRuntimeState,
    team_id: i64,
) {
    cache::invalidate_team_access_for_team(state, team_id).await;
}

pub(crate) async fn invalidate_team_access_cache_for_member(
    state: &impl SharedRuntimeState,
    team_id: i64,
    user_id: i64,
) {
    cache::invalidate_team_access_for_member(state, team_id, user_id).await;
}

impl WorkspaceStorageScope {
    pub(crate) fn actor_user_id(self) -> i64 {
        match self {
            Self::Personal { user_id } => user_id,
            Self::Team { actor_user_id, .. } => actor_user_id,
        }
    }

    pub(crate) fn owner_user_id(self) -> Option<i64> {
        match self {
            Self::Personal { user_id } => Some(user_id),
            Self::Team { .. } => None,
        }
    }

    pub(crate) fn team_id(self) -> Option<i64> {
        match self {
            Self::Personal { .. } => None,
            Self::Team { team_id, .. } => Some(team_id),
        }
    }
}

async fn load_team_access<C: ConnectionTrait>(
    state: &impl SharedRuntimeState,
    db: &C,
    team_id: i64,
    user_id: i64,
) -> Result<CachedTeamAccess> {
    authorize_workspace_on(
        state.writer_db(),
        WorkspaceStorageScope::Team {
            team_id,
            actor_user_id: user_id,
        },
        WorkspaceOperation::ReadMetadata,
        &WorkspaceAccessConstraints::default(),
    )
    .await?;
    let lookup = cache::lookup_team_access(state, team_id, user_id).await;
    if let Some(cached) = lookup.value {
        let access = match load_team_access_from_database(db, team_id, user_id).await {
            Ok(access) => access,
            Err(error @ (AsterError::RecordNotFound(_) | AsterError::AuthForbidden(_))) => {
                cache::invalidate_team_access_for_member(state, team_id, user_id).await;
                return Err(error);
            }
            Err(error) => return Err(error),
        };
        if access == cached {
            tracing::debug!(team_id, user_id, "team access cache hit");
        } else {
            cache::fill_team_access(state, lookup.fill, &access).await;
            tracing::debug!(
                team_id,
                user_id,
                "team access cache stale; refreshed from database"
            );
        }
        return Ok(access);
    }

    let access = load_team_access_from_database(db, team_id, user_id).await?;
    cache::fill_team_access(state, lookup.fill, &access).await;
    tracing::debug!(team_id, user_id, "team access cache miss");
    Ok(access)
}

async fn load_team_access_from_database<C: ConnectionTrait>(
    db: &C,
    team_id: i64,
    user_id: i64,
) -> Result<CachedTeamAccess> {
    if let Some(snapshot) = team_member_repo::find_active_team_access(db, team_id, user_id).await? {
        return Ok(snapshot.into());
    }

    // 保持旧语义：团队不存在或已归档时返回 not found；团队仍活跃但用户不是成员时返回 forbidden。
    team_repo::find_active_by_id(db, team_id).await?;
    Err(auth_forbidden_with_code(
        ApiErrorCode::TeamNotMember,
        "not a member of this team",
    ))
}

pub(crate) async fn load_scope_actor_username<C: ConnectionTrait>(
    db: &C,
    accounts: &aster_forge_auth::accounts::AccountStore,
    scope: WorkspaceStorageScope,
) -> Result<String> {
    user_repo::find_username(db, accounts, scope.actor_user_id()).await
}

pub(crate) async fn load_scope_actor_username_cached(
    state: &impl SharedRuntimeState,
    scope: WorkspaceStorageScope,
) -> Result<String> {
    let user_id = scope.actor_user_id();
    if let Some(username) = cache::load_actor_username(state, user_id).await {
        tracing::debug!(user_id, "actor username cache hit");
        return Ok(username);
    }

    let username =
        load_scope_actor_username(state.reader_db(), state.account_store(), scope).await?;
    cache::store_actor_username(state, user_id, &username).await;
    tracing::debug!(user_id, "actor username cache miss");
    Ok(username)
}

pub(crate) fn ensure_personal_file_scope(file: &file::Model) -> Result<()> {
    if file.team_id.is_some() {
        return Err(auth_forbidden_with_code(
            ApiErrorCode::WorkspaceScopeDenied,
            "file belongs to a team workspace",
        ));
    }
    Ok(())
}

pub(crate) fn ensure_personal_folder_scope(folder: &folder::Model) -> Result<()> {
    if folder.team_id.is_some() {
        return Err(auth_forbidden_with_code(
            ApiErrorCode::WorkspaceScopeDenied,
            "folder belongs to a team workspace",
        ));
    }
    Ok(())
}

pub(crate) fn ensure_file_scope(file: &file::Model, scope: WorkspaceStorageScope) -> Result<()> {
    ensure_file_resource_scope(file, scope.into())
}

pub(crate) fn ensure_file_resource_scope(
    file: &file::Model,
    scope: WorkspaceResourceScope,
) -> Result<()> {
    match scope {
        WorkspaceResourceScope::Personal { user_id } => {
            ensure_personal_file_scope(file)?;
            crate::ownership::verify_owner(
                file.owner_user_id.ok_or_else(|| {
                    auth_forbidden_with_code(
                        ApiErrorCode::WorkspaceScopeDenied,
                        "file has no personal owner",
                    )
                })?,
                user_id,
                "file",
            )?;
        }
        WorkspaceResourceScope::Team { team_id } => {
            if file.team_id != Some(team_id) {
                return Err(auth_forbidden_with_code(
                    ApiErrorCode::WorkspaceScopeDenied,
                    "file is outside team workspace",
                ));
            }
        }
    }

    Ok(())
}

pub(crate) fn ensure_active_file_scope(
    file: &file::Model,
    scope: WorkspaceStorageScope,
) -> Result<()> {
    ensure_file_scope(file, scope)?;

    if file.deleted_at.is_some() {
        return Err(AsterError::file_not_found(format!(
            "file #{} is in trash",
            file.id
        )));
    }

    Ok(())
}

pub(crate) fn ensure_folder_scope(
    folder: &folder::Model,
    scope: WorkspaceStorageScope,
) -> Result<()> {
    ensure_folder_resource_scope(folder, scope.into())
}

pub(crate) fn ensure_folder_resource_scope(
    folder: &folder::Model,
    scope: WorkspaceResourceScope,
) -> Result<()> {
    match scope {
        WorkspaceResourceScope::Personal { user_id } => {
            ensure_personal_folder_scope(folder)?;
            crate::ownership::verify_owner(
                folder.owner_user_id.ok_or_else(|| {
                    auth_forbidden_with_code(
                        ApiErrorCode::WorkspaceScopeDenied,
                        "folder has no personal owner",
                    )
                })?,
                user_id,
                "folder",
            )?;
        }
        WorkspaceResourceScope::Team { team_id } => {
            if folder.team_id != Some(team_id) {
                return Err(auth_forbidden_with_code(
                    ApiErrorCode::WorkspaceScopeDenied,
                    "folder is outside team workspace",
                ));
            }
        }
    }

    Ok(())
}

pub(crate) fn ensure_active_folder_scope(
    folder: &folder::Model,
    scope: WorkspaceStorageScope,
) -> Result<()> {
    ensure_folder_scope(folder, scope)?;

    if folder.deleted_at.is_some() {
        return Err(AsterError::folder_not_found(format!(
            "Folder #{} is in trash",
            folder.id
        )));
    }

    Ok(())
}

pub(crate) async fn load_team_member_role(
    state: &impl SharedRuntimeState,
    team_id: i64,
    user_id: i64,
) -> Result<TeamMemberRole> {
    load_team_access(state, state.writer_db(), team_id, user_id)
        .await
        .map(|access| access.role)
}

pub(crate) async fn verify_folder_access(
    state: &impl SharedRuntimeState,
    scope: WorkspaceStorageScope,
    folder_id: i64,
) -> Result<folder::Model> {
    verify_folder_access_with_db(state.writer_db(), state, scope, folder_id).await
}

pub(crate) async fn verify_folder_access_for_read(
    state: &impl SharedRuntimeState,
    scope: WorkspaceStorageScope,
    folder_id: i64,
) -> Result<folder::Model> {
    verify_folder_access_with_db(state.reader_db(), state, scope, folder_id).await
}

async fn verify_folder_access_with_db<C: ConnectionTrait>(
    db: &C,
    state: &impl SharedRuntimeState,
    scope: WorkspaceStorageScope,
    folder_id: i64,
) -> Result<folder::Model> {
    // 先校验当前 scope 还有效，再取实体做归属检查。
    // 这样所有调用方都能拿到“存在 + 属于当前空间 + 未进回收站”的 folder。
    crate::services::workspace::scope::authorize_workspace_on(
        state.writer_db(),
        scope,
        crate::services::workspace::scope::WorkspaceOperation::ReadMetadata,
        &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
    )
    .await?;
    let folder = folder_repo::find_by_id(db, folder_id)
        .await
        .map_err(|error| map_folder_lookup_error(folder_id, error))?;
    ensure_active_folder_scope(&folder, scope)?;

    Ok(folder)
}

fn map_folder_lookup_error(folder_id: i64, error: AsterError) -> AsterError {
    match error {
        AsterError::RecordNotFound(_) => AsterError::folder_not_found(format!(
            "Folder #{folder_id} does not exist or has been permanently removed"
        )),
        other @ AsterError::DatabaseConnection(_)
        | other @ AsterError::DatabaseOperation(_)
        | other @ AsterError::ConfigError(_)
        | other @ AsterError::InternalError(_)
        | other @ AsterError::ValidationError(_)
        | other @ AsterError::RateLimited(_)
        | other @ AsterError::MailNotConfigured(_)
        | other @ AsterError::MailDeliveryFailed(_)
        | other @ AsterError::AuthInvalidCredentials(_)
        | other @ AsterError::AuthTokenExpired(_)
        | other @ AsterError::AuthTokenInvalid(_)
        | other @ AsterError::AuthForbidden(_)
        | other @ AsterError::AuthPendingActivation(_)
        | other @ AsterError::ContactVerificationInvalid(_)
        | other @ AsterError::ContactVerificationExpired(_)
        | other @ AsterError::AuthTokenMissing(_)
        | other @ AsterError::AuthMfaFailed(_)
        | other @ AsterError::AuthRefreshTokenStale(_)
        | other @ AsterError::FileNotFound(_)
        | other @ AsterError::FileTooLarge(_)
        | other @ AsterError::FileTypeNotAllowed(_)
        | other @ AsterError::FileUploadFailed(_)
        | other @ AsterError::PayloadTooLarge(_)
        | other @ AsterError::StoragePolicyNotFound(_)
        | other @ AsterError::StorageDriverError(_)
        | other @ AsterError::StorageQuotaExceeded(_)
        | other @ AsterError::UnsupportedDriver(_)
        | other @ AsterError::FolderNotFound(_)
        | other @ AsterError::ShareNotFound(_)
        | other @ AsterError::ShareExpired(_)
        | other @ AsterError::SharePasswordRequired(_)
        | other @ AsterError::ShareDownloadLimit(_)
        | other @ AsterError::UploadSessionNotFound(_)
        | other @ AsterError::UploadSessionExpired(_)
        | other @ AsterError::ChunkUploadFailed(_)
        | other @ AsterError::UploadAssemblyFailed(_)
        | other @ AsterError::ThumbnailGenerationFailed(_)
        | other @ AsterError::ResourceLocked(_)
        | other @ AsterError::PreconditionFailed(_)
        | other @ AsterError::UploadAssembling(_)
        | other @ AsterError::AuthRefreshTokenReuseDetected(_)
        | other @ AsterError::OperationResourceLimitExceeded(_)
        | other @ AsterError::Conflict(_)
        | other @ AsterError::UploadTargetCapacityInsufficient(_)
        | other @ AsterError::UploadStagingCapacityInsufficient(_)
        | other @ AsterError::ExternalAuthProviderUnavailable(_)
        | other @ AsterError::ExternalAuthProviderInvalid(_)
        | other @ AsterError::TaskInterrupted(_)
        | other @ AsterError::ServiceUnavailable(_) => other,
    }
}

pub(crate) async fn lock_folder_access_on<C: aster_forge_db::transaction::InTransaction>(
    db: &C,
    scope: WorkspaceStorageScope,
    folder_id: i64,
) -> Result<folder::Model> {
    let access = authorize_workspace_mutation_on(
        db,
        scope,
        WorkspaceOperation::UpdateMetadata,
        &WorkspaceAccessConstraints::default(),
    )
    .await?;
    let folder = folder_repo::lock_by_id(db, folder_id).await?;
    access.folder(&folder).await?;
    Ok(folder)
}

pub(crate) async fn verify_file_access(
    state: &impl SharedRuntimeState,
    scope: WorkspaceStorageScope,
    file_id: i64,
) -> Result<file::Model> {
    verify_file_access_with_db(state.writer_db(), state, scope, file_id).await
}

pub(crate) async fn verify_file_access_for_read(
    state: &impl SharedRuntimeState,
    scope: WorkspaceStorageScope,
    file_id: i64,
) -> Result<file::Model> {
    verify_file_access_with_db(state.reader_db(), state, scope, file_id).await
}

async fn verify_file_access_with_db<C: ConnectionTrait>(
    db: &C,
    state: &impl SharedRuntimeState,
    scope: WorkspaceStorageScope,
    file_id: i64,
) -> Result<file::Model> {
    // 文件访问和文件夹访问保持同样语义：返回值一旦成功，就已经完成 scope
    // 校验和 trash 过滤，上层不需要再手写重复判断。
    crate::services::workspace::scope::authorize_workspace_on(
        state.writer_db(),
        scope,
        crate::services::workspace::scope::WorkspaceOperation::ReadMetadata,
        &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
    )
    .await?;
    let file = file_repo::find_by_id(db, file_id).await?;
    ensure_active_file_scope(&file, scope)?;

    Ok(file)
}

pub(crate) async fn list_files_in_folder(
    state: &impl SharedRuntimeState,
    scope: WorkspaceStorageScope,
    folder_id: Option<i64>,
) -> Result<Vec<file::Model>> {
    match scope {
        WorkspaceStorageScope::Personal { user_id } => {
            file_repo::find_by_folder(state.reader_db(), user_id, folder_id).await
        }
        WorkspaceStorageScope::Team { team_id, .. } => {
            file_repo::find_by_team_folder(state.reader_db(), team_id, folder_id).await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{WorkspaceStorageScope, load_team_access, map_folder_lookup_error};
    use crate::config::{Config, RuntimeConfig};
    use crate::db::repository::{
        policy_group_repo, policy_placement_repo, policy_repo, team_member_repo, team_repo,
    };
    use crate::runtime::PrimaryAppState;
    use crate::services::workspace::scope::SharedRuntimeState;
    use crate::services::{files::folder, mail::sender};
    use crate::storage::{DriverRegistry, PolicySnapshot};
    use aster_drive_model::entities::{
        storage_policy_group, storage_policy_group_rule, storage_policy_group_rule_target, team,
        team_member, user, webdav_account,
    };
    use aster_drive_model::types::{TeamMemberRole, WebdavAccessMode};
    use aster_forge_cache as cache;
    use aster_forge_cache::CacheConfig;
    use chrono::Utc;
    use sea_orm::{ActiveModelTrait, IntoActiveModel, Set};
    use std::sync::Arc;

    async fn build_cached_state() -> PrimaryAppState {
        let db = crate::db::connect_with_metrics(
            &crate::config::DatabaseConfig {
                url: "sqlite::memory:".into(),
                pool_size: 1,
                retry_count: 0,
            },
            &aster_drive_metrics::NoopMetrics::arc(),
        )
        .await
        .expect("test database should connect");
        crate::storage::connectors::test_support::migrate_current_storage_test_schema(&db).await;

        let cache = cache::create_cache(
            &CacheConfig {
                backend: "memory".to_string(),
                ..Default::default()
            },
            aster_forge_cache::CacheBackendFailurePolicy::FallbackToMemory,
            aster_forge_cache::CacheMetrics::disabled(),
        )
        .await
        .expect("test memory cache should build");
        let runtime_config = Arc::new(RuntimeConfig::new());
        let storage_change_bus = crate::services::events::storage_change::StorageChangeBus::new(
            crate::services::events::storage_change::STORAGE_CHANGE_CHANNEL_CAPACITY,
        );
        let forge_stores = crate::runtime::test_support::TestForgeStores::connect(&db).await;

        let outbox_dispatcher = forge_stores.mail_outbox(
            runtime_config.clone(),
            sender::runtime_sender(runtime_config.clone()),
        );
        PrimaryAppState {
            audit_writer: forge_stores.audit_writer.clone(),
            clock: forge_stores.clock.clone(),
            audit_store: forge_stores.audit_store.clone(),
            account_store: forge_stores.account_store.clone(),
            account_kernel: forge_stores
                .account_kernel(
                    &db,
                    runtime_config.clone(),
                    Config::default(),
                    cache.clone(),
                    &outbox_dispatcher,
                )
                .await,
            audit_health_checkpoint: forge_stores.audit_health_checkpoint.clone(),
            system_config: forge_stores.system_config.clone(),
            runtime_lease_store: forge_stores.runtime_lease_store.clone(),
            scheduled_task_store: forge_stores.scheduled_task_store.clone(),
            mail_outbox_store: forge_stores.mail_outbox_store.clone(),
            db_handles: aster_forge_db::DbHandles::single(db),
            driver_registry: Arc::new(
                DriverRegistry::noop().expect("built-in storage connector registry"),
            ),
            runtime_config: runtime_config.clone(),
            policy_snapshot: Arc::new(PolicySnapshot::new()),
            config: Arc::new(Config::default()),
            cache,
            config_sync: crate::test_support::disabled_config_sync(),
            metrics: aster_drive_metrics::NoopMetrics::arc(),
            mail_sender: sender::runtime_sender(runtime_config),
            storage_change_bus,
            storage_event_streams: Default::default(),
            remote_protocol: crate::runtime::PrimaryAppState::new_remote_protocol(),
            mail_outbox: outbox_dispatcher,
            task_queue: forge_stores.task_queue.clone(),
        }
    }

    #[test]
    fn folder_lookup_error_mapping_is_specific_and_preserves_other_errors() {
        let missing = map_folder_lookup_error(
            42,
            crate::errors::AsterError::record_not_found("folder #42"),
        );
        assert!(matches!(
            missing,
            crate::errors::AsterError::FolderNotFound(_)
        ));
        assert_eq!(
            missing.raw_message(),
            "Folder #42 does not exist or has been permanently removed"
        );

        let database = crate::errors::AsterError::database_operation("database unavailable");
        let preserved = map_folder_lookup_error(42, database);
        assert!(matches!(
            preserved,
            crate::errors::AsterError::DatabaseOperation(_)
        ));
        assert_eq!(preserved.raw_message(), "database unavailable");
    }

    async fn create_user(state: &impl SharedRuntimeState, username: &str) -> user::Model {
        crate::runtime::test_support::create_test_account(
            state,
            username,
            &format!("{username}@example.test"),
        )
        .await
        .expect("test user should be created")
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
    )]
    async fn create_policy_group_with_policy(
        state: &impl SharedRuntimeState,
        name: &str,
    ) -> storage_policy_group::Model {
        let now = Utc::now();
        let mut policy = crate::storage::connectors::test_support::local_policy(format!(
            "/tmp/asterdrive-{name}"
        ));
        policy.name = format!("{name} Policy");
        policy.chunk_size = 5_242_880;
        policy.created_at = now;
        policy.updated_at = now;
        let policy = policy_repo::create(
            state.writer_db(),
            crate::storage::connectors::test_support::insertable_policy(policy),
        )
        .await
        .expect("test policy should insert");
        let group = policy_group_repo::create_group(
            state.writer_db(),
            storage_policy_group::ActiveModel {
                name: Set(format!("{name} Group")),
                description: Set(String::new()),
                is_enabled: Set(true),
                is_default: Set(false),
                admission_config: Set(serde_json::to_string(&crate::services::storage_policy::policy::placement::PlacementPayloadEnvelope::new(crate::services::storage_policy::policy::placement::StorageAdmissionConstraints::default())).unwrap()),
                upload_execution_preference: Set("automatic".to_string()),
                routing_revision: Set(1),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            },
        )
        .await
        .expect("test policy group should insert");
        let rule = policy_placement_repo::create_rule(
            state.writer_db(),
            storage_policy_group_rule::ActiveModel {
                group_id: Set(group.id),
                name: Set("Test Rule".to_string()),
                description: Set(String::new()),
                priority: Set(1),
                is_enabled: Set(true),
                matcher: Set(serde_json::to_string(&crate::services::storage_policy::policy::placement::PlacementPayloadEnvelope::new(crate::services::storage_policy::policy::placement::PlacementMatcher::default())).unwrap()),
                selection_mode: Set("first_available".to_string()),
                unavailable_behavior: Set("reject".to_string()),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            },
        )
        .await
        .expect("test placement rule should insert");
        policy_placement_repo::create_target(
            state.writer_db(),
            storage_policy_group_rule_target::ActiveModel {
                rule_id: Set(rule.id),
                policy_id: Set(policy.id),
                weight: Set(100),
                accepting_new_writes: Set(true),
                stable_order: Set(1),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            },
        )
        .await
        .expect("test placement target should insert");
        state
            .policy_snapshot()
            .reload(state.writer_db(), state.driver_registry().connectors())
            .await
            .expect("policy snapshot should reload");
        group
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
    )]
    async fn create_team_with_member(
        state: &impl SharedRuntimeState,
        owner: &user::Model,
        member: &user::Model,
        policy_group_id: i64,
    ) -> (team::Model, team_member::Model) {
        let now = Utc::now();
        let team = team_repo::create(
            state.writer_db(),
            team::ActiveModel {
                name: Set("Cache Test Team".to_string()),
                description: Set(String::new()),
                created_by: Set(owner.id),
                storage_used: Set(0),
                storage_quota: Set(0),
                policy_group_id: Set(Some(policy_group_id)),
                created_at: Set(now),
                updated_at: Set(now),
                archived_at: Set(None),
                ..Default::default()
            },
        )
        .await
        .expect("test team should insert");
        team_member_repo::create(
            state.writer_db(),
            team_member::ActiveModel {
                team_id: Set(team.id),
                user_id: Set(owner.id),
                role: Set(TeamMemberRole::Owner),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            },
        )
        .await
        .expect("test owner membership should insert");
        let membership = team_member_repo::create(
            state.writer_db(),
            team_member::ActiveModel {
                team_id: Set(team.id),
                user_id: Set(member.id),
                role: Set(TeamMemberRole::Member),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            },
        )
        .await
        .expect("test member membership should insert");
        (team, membership)
    }

    /// Verify team access cache hit rechecks membership and policy group.
    #[tokio::test]
    async fn team_access_cache_hit_rechecks_membership_and_policy_group() {
        let state = build_cached_state().await;
        let owner = create_user(&state, "owner").await;
        let member = create_user(&state, "member").await;
        let first_group = create_policy_group_with_policy(&state, "first").await;
        let second_group = create_policy_group_with_policy(&state, "second").await;
        let (team, membership) =
            create_team_with_member(&state, &owner, &member, first_group.id).await;

        crate::services::workspace::scope::authorize_workspace_on(
            state.writer_db(),
            crate::services::workspace::scope::WorkspaceStorageScope::Team {
                team_id: team.id,
                actor_user_id: member.id,
            },
            crate::services::workspace::scope::WorkspaceOperation::ReadMetadata,
            &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
        )
        .await
        .expect("first access should populate cache");

        let mut active = team.clone().into_active_model();
        active.policy_group_id = Set(Some(second_group.id));
        team_repo::update(state.writer_db(), active)
            .await
            .expect("team policy group should update");
        let access = load_team_access(&state, state.reader_db(), team.id, member.id)
            .await
            .expect("cached access should refresh policy group from database");
        assert_eq!(access.policy_group_id, Some(second_group.id));

        team_member_repo::delete(state.writer_db(), membership.id)
            .await
            .expect("membership should delete");
        let error = crate::services::workspace::scope::authorize_workspace_on(
            state.writer_db(),
            crate::services::workspace::scope::WorkspaceStorageScope::Team {
                team_id: team.id,
                actor_user_id: member.id,
            },
            crate::services::workspace::scope::WorkspaceOperation::ReadMetadata,
            &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
        )
        .await
        .err()
        .expect("cached access must not authorize removed members");
        assert!(matches!(error, crate::errors::AsterError::AuthForbidden(_)));
    }

    #[tokio::test]
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
    )]
    async fn folder_path_cache_hit_rebuilds_path_from_database_names() {
        let state = build_cached_state().await;
        let user = create_user(&state, "folder-owner").await;
        let now = Utc::now();
        let parent = crate::db::repository::folder_repo::create(
            state.writer_db(),
            aster_drive_model::entities::folder::ActiveModel {
                name: Set("Parent".to_string()),
                parent_id: Set(None),
                team_id: Set(None),
                owner_user_id: Set(Some(user.id)),
                created_by_user_id: Set(Some(user.id)),
                created_by_username: Set(user.username.clone()),
                policy_id: Set(None),
                created_at: Set(now),
                updated_at: Set(now),
                deleted_at: Set(None),
                ..Default::default()
            },
        )
        .await
        .expect("parent folder should insert");
        let child = crate::db::repository::folder_repo::create(
            state.writer_db(),
            aster_drive_model::entities::folder::ActiveModel {
                name: Set("Child".to_string()),
                parent_id: Set(Some(parent.id)),
                team_id: Set(None),
                owner_user_id: Set(Some(user.id)),
                created_by_user_id: Set(Some(user.id)),
                created_by_username: Set(user.username.clone()),
                policy_id: Set(None),
                created_at: Set(now),
                updated_at: Set(now),
                deleted_at: Set(None),
                ..Default::default()
            },
        )
        .await
        .expect("child folder should insert");

        let first = folder::build_folder_paths_cached(&state, &[child.id])
            .await
            .expect("first path build should succeed");
        assert_eq!(
            first.get(&child.id).map(String::as_str),
            Some("/Parent/Child")
        );

        let mut active = parent.into_active_model();
        active.name = Set("Renamed".to_string());
        active.updated_at = Set(Utc::now());
        active
            .update(state.writer_db())
            .await
            .expect("parent should rename");

        let second = folder::build_folder_paths_cached(&state, &[child.id])
            .await
            .expect("cached path build should use current database names");
        assert_eq!(
            second.get(&child.id).map(String::as_str),
            Some("/Renamed/Child")
        );
    }

    #[tokio::test]
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
    )]
    async fn team_scope_access_cache_hit_rejects_archived_team() {
        let state = build_cached_state().await;
        let owner = create_user(&state, "archived-owner").await;
        let member = create_user(&state, "archived-member").await;
        let group = create_policy_group_with_policy(&state, "archived").await;
        let (team, _) = create_team_with_member(&state, &owner, &member, group.id).await;

        crate::services::workspace::scope::authorize_workspace_on(
            state.writer_db(),
            crate::services::workspace::scope::WorkspaceStorageScope::Team {
                team_id: team.id,
                actor_user_id: member.id,
            },
            crate::services::workspace::scope::WorkspaceOperation::ReadMetadata,
            &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
        )
        .await
        .expect("first access should populate cache");

        let team_id = team.id;
        let mut active = team.into_active_model();
        active.archived_at = Set(Some(Utc::now()));
        team_repo::update(state.writer_db(), active)
            .await
            .expect("team should archive");

        let scope = WorkspaceStorageScope::Team {
            team_id,
            actor_user_id: member.id,
        };
        let error = crate::services::workspace::scope::authorize_workspace_on(
            state.writer_db(),
            scope,
            crate::services::workspace::scope::WorkspaceOperation::ReadMetadata,
            &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
        )
        .await
        .err()
        .expect("cached access must not authorize archived teams");
        assert!(matches!(
            error,
            crate::errors::AsterError::RecordNotFound(_)
        ));
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
    )]
    async fn seed_webdav_account_for_scope(
        state: &impl SharedRuntimeState,
        user_id: i64,
        access_mode: WebdavAccessMode,
    ) -> webdav_account::Model {
        let now = Utc::now();
        webdav_account::ActiveModel {
            user_id: Set(user_id),
            username: Set(format!("dav-scope-{user_id}-{}", now.timestamp_millis())),
            password_hash: Set("scope-test-hash".to_string()),
            root_folder_id: Set(None),
            access_mode: Set(access_mode),
            team_id: Set(None),
            is_active: Set(true),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(state.writer_db())
        .await
        .expect("test webdav account should insert")
    }

    fn webdav_constraints_for(
        account: &webdav_account::Model,
        read_only: bool,
    ) -> crate::services::workspace::scope::WorkspaceAccessConstraints {
        crate::services::workspace::scope::WorkspaceAccessConstraints::for_webdav(
            account.id,
            aster_forge_crypto::sha256_hex(account.password_hash.as_bytes()),
            account.root_folder_id,
            read_only,
        )
    }

    /// The constraint snapshot itself rejects every mutating operation before
    /// any lock, membership check, or side effect is taken.
    #[tokio::test]
    async fn read_only_webdav_credential_rejects_mutations_and_permits_reads() {
        let state = build_cached_state().await;
        let owner = create_user(&state, "dav-read-only").await;
        let account =
            seed_webdav_account_for_scope(&state, owner.id, WebdavAccessMode::ReadOnly).await;
        let constraints = webdav_constraints_for(&account, true);
        let scope = WorkspaceStorageScope::Personal { user_id: owner.id };

        for operation in [
            crate::services::workspace::scope::WorkspaceOperation::ReadMetadata,
            crate::services::workspace::scope::WorkspaceOperation::ReadContent,
        ] {
            crate::services::workspace::scope::authorize_workspace_on(
                state.writer_db(),
                scope,
                operation,
                &constraints,
            )
            .await
            .unwrap_or_else(|error| {
                panic!("read-only account must keep read access for {operation:?}: {error}")
            });
        }

        for operation in [
            crate::services::workspace::scope::WorkspaceOperation::CreateFile,
            crate::services::workspace::scope::WorkspaceOperation::CreateFolder,
            crate::services::workspace::scope::WorkspaceOperation::UpdateContent,
            crate::services::workspace::scope::WorkspaceOperation::UpdateMetadata,
            crate::services::workspace::scope::WorkspaceOperation::Copy,
            crate::services::workspace::scope::WorkspaceOperation::Move,
            crate::services::workspace::scope::WorkspaceOperation::Delete,
            crate::services::workspace::scope::WorkspaceOperation::Restore,
            crate::services::workspace::scope::WorkspaceOperation::ManageLock,
            crate::services::workspace::scope::WorkspaceOperation::ManageWorkspace,
            crate::services::workspace::scope::WorkspaceOperation::CreateShare,
        ] {
            let error = crate::services::workspace::scope::authorize_workspace_mutation(
                state.writer_db(),
                scope,
                operation,
                &constraints,
            )
            .await
            .err()
            .unwrap_or_else(|| panic!("read-only account must reject {operation:?}"));
            assert_eq!(
                error.api_error_code(),
                crate::api::api_error_code::ApiErrorCode::WebdavAccessReadOnly,
                "mutation {operation:?} must fail closed with the stable read-only code"
            );
        }
    }

    /// The database row is the live authority for the access mode: even a
    /// forged stale snapshot claiming read_write must be rejected while the
    /// row says read_only, and a flip back to read_write takes effect on the
    /// next request without any invalidation notice.
    #[tokio::test]
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
    )]
    async fn webdav_access_mode_is_rechecked_from_the_database_row_on_mutation() {
        let state = build_cached_state().await;
        let owner = create_user(&state, "dav-recheck").await;
        let account =
            seed_webdav_account_for_scope(&state, owner.id, WebdavAccessMode::ReadOnly).await;
        let scope = WorkspaceStorageScope::Personal { user_id: owner.id };
        let stale_write_snapshot = webdav_constraints_for(&account, false);

        let error = crate::services::workspace::scope::authorize_workspace_mutation(
            state.writer_db(),
            scope,
            crate::services::workspace::scope::WorkspaceOperation::UpdateMetadata,
            &stale_write_snapshot,
        )
        .await
        .expect_err("a stale read_write snapshot must not outrank a read_only database row");
        assert_eq!(
            error.api_error_code(),
            crate::api::api_error_code::ApiErrorCode::WebdavAccessReadOnly
        );

        let mut active = account.clone().into_active_model();
        active.access_mode = Set(WebdavAccessMode::ReadWrite);
        active.updated_at = Set(Utc::now());
        let updated = active
            .update(state.writer_db())
            .await
            .expect("test webdav account access mode should update");

        let live_write_snapshot = webdav_constraints_for(&updated, false);
        crate::services::workspace::scope::authorize_workspace_mutation(
            state.writer_db(),
            scope,
            crate::services::workspace::scope::WorkspaceOperation::UpdateMetadata,
            &live_write_snapshot,
        )
        .await
        .expect("read_write accounts must keep write access after the row flips");
    }
}
