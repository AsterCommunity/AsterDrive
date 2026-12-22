//! 服务模块：`webdav::account`。

use chrono::Utc;
use sea_orm::{ActiveModelTrait, DbErr, Set};
use serde::Serialize;
#[cfg(all(debug_assertions, feature = "openapi"))]
use utoipa::ToSchema;

use crate::api::api_error_code::ApiErrorCode;
use crate::api::pagination::load_offset_page;
use crate::db::repository::{folder_repo, team_member_repo, webdav_account_repo};
use crate::errors::{AsterError, Result, validation_error_with_code};
use crate::runtime::SharedRuntimeState;
use crate::services::{
    user::{
        account::{self, UserSummary},
        profile,
    },
    workspace::scope::{
        WorkspaceAccessConstraints, WorkspaceOperation, WorkspaceResourceScope,
        WorkspaceStorageScope, authorize_workspace_on,
    },
};
use aster_drive_model::entities::webdav_account;
use aster_drive_model::types::WebdavAccessMode;
use aster_forge_api::{NullablePatch, OffsetPage};
use aster_forge_db::transaction;

/// WebDAV Basic auth 把 user-id 与 password 用冒号分隔（RFC 7617），
/// 用户名因此不能包含 ':'；同时限制为可见 ASCII，避免控制字符与同形字符
/// 进入认证路径。长度上限与主站用户名同量级。
const WEBDAV_USERNAME_MAX_BYTES: usize = 64;

/// 客户端自带密码的最小长度；不提供时由服务端生成 16 位随机密码。
const WEBDAV_PASSWORD_MIN_LENGTH: usize = 8;

pub(crate) fn validate_username(username: &str) -> Result<()> {
    let trimmed = username.trim();
    if trimmed.is_empty() {
        return Err(AsterError::validation_error(
            "WebDAV username cannot be empty",
        ));
    }
    if trimmed.len() > WEBDAV_USERNAME_MAX_BYTES {
        return Err(AsterError::validation_error("WebDAV username is too long"));
    }
    if !trimmed
        .bytes()
        .all(|byte| (0x21..=0x7e).contains(&byte) && byte != b':')
    {
        return Err(AsterError::validation_error(
            "WebDAV username must only contain printable ASCII characters other than ':'",
        ));
    }
    Ok(())
}

fn webdav_username_exists_error() -> AsterError {
    validation_error_with_code(
        ApiErrorCode::WebdavUsernameExists,
        "WebDAV username already exists",
    )
}

fn map_webdav_account_create_db_err(err: DbErr) -> AsterError {
    if aster_forge_db::database_error_kind(&err)
        == Some(aster_forge_db::DatabaseErrorKind::UniqueConstraint)
    {
        webdav_username_exists_error()
    } else {
        AsterError::from(err)
    }
}

/// 创建账号后返回的响应（包含一次性明文密码）
#[derive(Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct WebdavAccountCreated {
    /// 新建账号的 ID。
    pub id: i64,
    /// WebDAV 登录用户名，全局唯一。
    pub username: String,
    /// 所属团队；个人账号为 `None`。
    pub team_id: Option<i64>,
    /// Access mode assigned to the account.
    pub access_mode: WebdavAccessMode,
    /// 明文密码，只返回一次
    pub password: String,
    /// 根目录完整路径；`None` 表示可访问整个存储空间。
    pub root_folder_path: Option<String>,
}

/// 列表返回用的带路径的账号信息
#[derive(Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct WebdavAccountInfo {
    /// 账号 ID。
    pub id: i64,
    /// WebDAV 登录用户名。
    pub username: String,
    /// 所属用户的 ID。
    pub user_id: i64,
    /// 所属用户摘要；查不到时为 `None`。
    pub user: Option<UserSummary>,
    /// 所属团队；个人账号为 `None`。
    pub team_id: Option<i64>,
    /// 访问根目录的文件夹 ID；`None` 表示全部访问。
    pub root_folder_id: Option<i64>,
    /// 文件夹路径，如 "/Documents/Photos"，None 表示全部访问
    pub root_folder_path: Option<String>,
    /// Access mode assigned to the account.
    pub access_mode: WebdavAccessMode,
    /// 是否启用；禁用后该账号认证直接失败。
    pub is_active: bool,
    /// 创建时间（UTC）。
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = String))]
    pub created_at: chrono::DateTime<Utc>,
    /// 最近更新时间（UTC）。
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = String))]
    pub updated_at: chrono::DateTime<Utc>,
}

/// WebDAV 账号实体（不含密码散列）。
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct WebdavAccount {
    /// 账号 ID。
    pub id: i64,
    /// 所属用户的 ID。
    pub user_id: i64,
    /// 所属团队；个人账号为 `None`。
    pub team_id: Option<i64>,
    /// WebDAV 登录用户名，全局唯一。
    pub username: String,
    /// 访问根目录的文件夹 ID；`None` 表示全部访问。
    pub root_folder_id: Option<i64>,
    /// Access mode assigned to the account.
    pub access_mode: WebdavAccessMode,
    /// 是否启用；禁用后该账号认证直接失败。
    pub is_active: bool,
    /// 创建时间（UTC）。
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = String))]
    pub created_at: chrono::DateTime<Utc>,
    /// 最近更新时间（UTC）。
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = String))]
    pub updated_at: chrono::DateTime<Utc>,
}

impl From<webdav_account::Model> for WebdavAccount {
    fn from(model: webdav_account::Model) -> Self {
        Self {
            id: model.id,
            user_id: model.user_id,
            team_id: model.team_id,
            username: model.username,
            root_folder_id: model.root_folder_id,
            access_mode: model.access_mode,
            is_active: model.is_active,
            created_at: model.created_at,
            updated_at: model.updated_at,
        }
    }
}

/// Result of updating a WebDAV account's mutable settings, carrying before/after
/// scope and mode snapshots for audit logging.
pub(crate) struct WebdavAccountUpdateResult {
    /// Updated account entity (without password hash).
    pub account: WebdavAccount,
    /// Previous root folder ID (`None` = whole workspace).
    pub old_root_folder_id: Option<i64>,
    /// Previous resolved root folder path (`None` = whole workspace or unavailable).
    pub old_root_folder_path: Option<String>,
    /// New resolved root folder path (`None` = whole workspace or unavailable).
    pub new_root_folder_path: Option<String>,
    /// Access mode before the update.
    pub old_access_mode: WebdavAccessMode,
}

/// 创建 WebDAV 账号
///
/// password 为 None 时自动生成 16 位随机密码
pub async fn create(
    state: &impl SharedRuntimeState,
    user_id: i64,
    username: &str,
    password: Option<&str>,
    root_folder_id: Option<i64>,
    access_mode: WebdavAccessMode,
) -> Result<WebdavAccountCreated> {
    create_in_scope(
        state,
        WorkspaceStorageScope::Personal { user_id },
        username,
        password,
        root_folder_id,
        access_mode,
    )
    .await
}

/// 在团队工作空间创建 WebDAV 账号；`actor_user_id` 需具备团队元数据读取权限。
pub async fn create_for_team(
    state: &impl SharedRuntimeState,
    actor_user_id: i64,
    team_id: i64,
    username: &str,
    password: Option<&str>,
    root_folder_id: Option<i64>,
    access_mode: WebdavAccessMode,
) -> Result<WebdavAccountCreated> {
    crate::services::workspace::scope::authorize_workspace_on(
        state.writer_db(),
        crate::services::workspace::scope::WorkspaceStorageScope::Team {
            team_id,
            actor_user_id,
        },
        crate::services::workspace::scope::WorkspaceOperation::ReadMetadata,
        &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
    )
    .await?;
    create_in_scope(
        state,
        WorkspaceStorageScope::Team {
            team_id,
            actor_user_id,
        },
        username,
        password,
        root_folder_id,
        access_mode,
    )
    .await
}

async fn create_in_scope(
    state: &impl SharedRuntimeState,
    scope: WorkspaceStorageScope,
    username: &str,
    password: Option<&str>,
    root_folder_id: Option<i64>,
    access_mode: WebdavAccessMode,
) -> Result<WebdavAccountCreated> {
    crate::services::workspace::scope::authorize_workspace_on(
        state.writer_db(),
        scope,
        crate::services::workspace::scope::WorkspaceOperation::ReadMetadata,
        &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
    )
    .await?;
    // trim 后重绑定，保证校验值与入库值一致
    let username = username.trim();
    validate_username(username)?;

    // 检查用户名是否已存在
    if webdav_account_repo::find_by_username(state.writer_db(), username)
        .await?
        .is_some()
    {
        return Err(webdav_username_exists_error());
    }

    // 生成或使用指定密码
    let plain_password = match password {
        Some(p) if !p.is_empty() => {
            if p.chars().count() < WEBDAV_PASSWORD_MIN_LENGTH {
                return Err(AsterError::validation_error(format!(
                    "WebDAV password must contain at least {WEBDAV_PASSWORD_MIN_LENGTH} characters"
                )));
            }
            p.to_string()
        }
        _ => generate_random_password(16),
    };

    let password_hash = state
        .runtime_config()
        .password_hash_runtime()
        .hash_password(&plain_password)
        .await?;
    let now = Utc::now();

    // 如果指定了 root_folder_id，验证文件夹属于账号所在工作空间。
    let root_folder_path = if let Some(fid) = root_folder_id {
        crate::services::workspace::storage::verify_folder_access(state, scope, fid).await?;
        crate::services::files::folder::build_folder_paths_cached(state, &[fid])
            .await?
            .remove(&fid)
    } else {
        None
    };

    let actor_user_id = scope.actor_user_id();
    let model = webdav_account::ActiveModel {
        user_id: Set(actor_user_id),
        team_id: Set(scope.team_id()),
        username: Set(username.to_string()),
        password_hash: Set(password_hash),
        root_folder_id: Set(root_folder_id),
        access_mode: Set(access_mode),
        is_active: Set(true),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    };

    let created = model
        .insert(state.writer_db())
        .await
        .map_err(map_webdav_account_create_db_err)?;
    crate::webdav::auth::invalidate_webdav_auth_for_username(state, &created.username).await;

    Ok(WebdavAccountCreated {
        id: created.id,
        username: created.username,
        team_id: created.team_id,
        access_mode: created.access_mode,
        password: plain_password,
        root_folder_path,
    })
}

/// 列出用户的所有 WebDAV 账号（带文件夹路径）
pub async fn list(state: &impl SharedRuntimeState, user_id: i64) -> Result<Vec<WebdavAccountInfo>> {
    let accounts = webdav_account_repo::find_by_user(state.writer_db(), user_id).await?;
    build_account_infos(
        state,
        WorkspaceResourceScope::Personal { user_id },
        accounts,
    )
    .await
}

/// 列出团队的 WebDAV 账号；团队管理者可见全部，普通成员只见自己名下的。
pub async fn list_for_team(
    state: &impl SharedRuntimeState,
    actor_user_id: i64,
    team_id: i64,
) -> Result<Vec<WebdavAccountInfo>> {
    let role =
        crate::services::workspace::storage::load_team_member_role(state, team_id, actor_user_id)
            .await?;
    let accounts = if role.can_manage_team() {
        webdav_account_repo::find_by_team(state.writer_db(), team_id).await?
    } else {
        webdav_account_repo::find_by_team_and_user(state.writer_db(), team_id, actor_user_id)
            .await?
    };
    build_account_infos(state, WorkspaceResourceScope::Team { team_id }, accounts).await
}

/// 分页列出用户的 WebDAV 账号（带文件夹路径）。
pub async fn list_paginated(
    state: &impl SharedRuntimeState,
    user_id: i64,
    limit: u64,
    offset: u64,
) -> Result<OffsetPage<WebdavAccountInfo>> {
    load_offset_page(limit, offset, 100, |limit, offset| async move {
        let (items, total) =
            webdav_account_repo::find_by_user_paginated(state.writer_db(), user_id, limit, offset)
                .await?;
        let items =
            build_account_infos(state, WorkspaceResourceScope::Personal { user_id }, items).await?;
        Ok((items, total))
    })
    .await
}

/// 分页列出团队的 WebDAV 账号；可见范围与 [`list_for_team`] 一致。
pub async fn list_team_paginated(
    state: &impl SharedRuntimeState,
    actor_user_id: i64,
    team_id: i64,
    limit: u64,
    offset: u64,
) -> Result<OffsetPage<WebdavAccountInfo>> {
    let role =
        crate::services::workspace::storage::load_team_member_role(state, team_id, actor_user_id)
            .await?;
    load_offset_page(limit, offset, 100, |limit, offset| async move {
        let (items, total) = if role.can_manage_team() {
            webdav_account_repo::find_by_team_paginated(state.writer_db(), team_id, limit, offset)
                .await?
        } else {
            webdav_account_repo::find_by_team_and_user_paginated(
                state.writer_db(),
                team_id,
                actor_user_id,
                limit,
                offset,
            )
            .await?
        };
        let items =
            build_account_infos(state, WorkspaceResourceScope::Team { team_id }, items).await?;
        Ok((items, total))
    })
    .await
}

async fn build_account_infos(
    state: &impl SharedRuntimeState,
    scope: WorkspaceResourceScope,
    accounts: Vec<webdav_account::Model>,
) -> Result<Vec<WebdavAccountInfo>> {
    let folder_ids: Vec<i64> = accounts
        .iter()
        .filter_map(|acc| acc.root_folder_id)
        .collect();
    let folder_ids = existing_root_folder_ids(state.reader_db(), scope, &folder_ids).await?;
    let paths =
        crate::services::files::folder::build_folder_paths_cached(state, &folder_ids).await?;
    let user_ids: Vec<i64> = accounts.iter().map(|acc| acc.user_id).collect();
    let users =
        account::user_summaries_by_ids(state, &user_ids, profile::AvatarAudience::AdminUser)
            .await?;

    let mut result = Vec::with_capacity(accounts.len());
    for acc in accounts {
        let root_folder_path = acc.root_folder_id.and_then(|fid| paths.get(&fid).cloned());
        let user = users.get(&acc.user_id).cloned();
        result.push(WebdavAccountInfo {
            id: acc.id,
            username: acc.username,
            user_id: acc.user_id,
            user,
            team_id: acc.team_id,
            root_folder_id: acc.root_folder_id,
            root_folder_path,
            access_mode: acc.access_mode,
            is_active: acc.is_active,
            created_at: acc.created_at,
            updated_at: acc.updated_at,
        });
    }

    Ok(result)
}

// A purged root still restricts its credential. Only omit it from path lookup so
// the account can be listed and reassigned without treating it as unrestricted.
async fn existing_root_folder_ids(
    db: &impl sea_orm::ConnectionTrait,
    scope: WorkspaceResourceScope,
    ids: &[i64],
) -> Result<Vec<i64>> {
    let folders = match scope {
        WorkspaceResourceScope::Personal { user_id } => {
            folder_repo::find_by_ids_in_personal_scope(db, user_id, ids).await?
        }
        WorkspaceResourceScope::Team { team_id } => {
            folder_repo::find_by_ids_in_team_scope(db, team_id, ids).await?
        }
    };
    Ok(folders.into_iter().map(|folder| folder.id).collect())
}

/// 删除 WebDAV 账号（需要验证归属），返回被删除账号供审计明细使用。
pub async fn delete(
    state: &impl SharedRuntimeState,
    id: i64,
    user_id: i64,
) -> Result<WebdavAccount> {
    let account = webdav_account_repo::find_by_id(state.writer_db(), id).await?;
    if account.team_id.is_some() {
        return Err(AsterError::auth_forbidden(
            "team WebDAV account must be managed from the team workspace",
        ));
    }
    crate::ownership::verify_owner(account.user_id, user_id, "account")?;
    webdav_account_repo::delete(state.writer_db(), id).await?;
    crate::webdav::auth::invalidate_webdav_auth_for_username(state, &account.username).await;
    tracing::debug!(
        webdav_account_id = id,
        user_id,
        username = %account.username,
        "deleted WebDAV account"
    );
    Ok(WebdavAccount::from(account))
}

/// 删除团队 WebDAV 账号；仅账号属主或团队管理者可操作。返回被删除账号供审计明细使用。
pub async fn delete_for_team(
    state: &impl SharedRuntimeState,
    id: i64,
    actor_user_id: i64,
    team_id: i64,
) -> Result<WebdavAccount> {
    let role =
        crate::services::workspace::storage::load_team_member_role(state, team_id, actor_user_id)
            .await?;
    let account = webdav_account_repo::find_by_id(state.writer_db(), id).await?;
    if account.team_id != Some(team_id) {
        return Err(AsterError::record_not_found(format!(
            "webdav_account #{id}"
        )));
    }
    if account.user_id != actor_user_id && !role.can_manage_team() {
        return Err(AsterError::auth_forbidden(
            "team WebDAV account can only be managed by its owner or a team manager",
        ));
    }
    webdav_account_repo::delete(state.writer_db(), id).await?;
    crate::webdav::auth::invalidate_webdav_auth_for_username(state, &account.username).await;
    tracing::debug!(
        webdav_account_id = id,
        team_id,
        actor_user_id,
        username = %account.username,
        "deleted team WebDAV account"
    );
    Ok(WebdavAccount::from(account))
}

/// 切换启用/禁用
pub async fn toggle_active(
    state: &impl SharedRuntimeState,
    id: i64,
    user_id: i64,
) -> Result<WebdavAccount> {
    let account = webdav_account_repo::find_by_id(state.writer_db(), id).await?;
    if account.team_id.is_some() {
        return Err(AsterError::auth_forbidden(
            "team WebDAV account must be managed from the team workspace",
        ));
    }
    crate::ownership::verify_owner(account.user_id, user_id, "account")?;
    let new_is_active = !account.is_active;
    let username = account.username.clone();
    let mut active: webdav_account::ActiveModel = account.into();
    active.is_active = Set(new_is_active);
    active.updated_at = Set(Utc::now());
    let updated = webdav_account_repo::update(state.writer_db(), active)
        .await
        .map(Into::into)?;
    crate::webdav::auth::invalidate_webdav_auth_for_username(state, &username).await;
    Ok(updated)
}

/// 切换团队账号的启用/禁用；仅账号属主或团队管理者可操作。
pub async fn toggle_team_active(
    state: &impl SharedRuntimeState,
    id: i64,
    actor_user_id: i64,
    team_id: i64,
) -> Result<WebdavAccount> {
    let role =
        crate::services::workspace::storage::load_team_member_role(state, team_id, actor_user_id)
            .await?;
    let account = webdav_account_repo::find_by_id(state.writer_db(), id).await?;
    if account.team_id != Some(team_id) {
        return Err(AsterError::record_not_found(format!(
            "webdav_account #{id}"
        )));
    }
    if account.user_id != actor_user_id && !role.can_manage_team() {
        return Err(AsterError::auth_forbidden(
            "team WebDAV account can only be managed by its owner or a team manager",
        ));
    }
    let new_is_active = !account.is_active;
    let username = account.username.clone();
    let mut active: webdav_account::ActiveModel = account.into();
    active.is_active = Set(new_is_active);
    active.updated_at = Set(Utc::now());
    let updated = webdav_account_repo::update(state.writer_db(), active)
        .await
        .map(Into::into)?;
    crate::webdav::auth::invalidate_webdav_auth_for_username(state, &username).await;
    Ok(updated)
}

/// Updates an account's access mode. The change takes effect immediately
/// (authorization rechecks the writer database on every request) and the
/// account's auth cache is invalidated following the established convention.
pub async fn set_access_mode(
    state: &impl SharedRuntimeState,
    id: i64,
    user_id: i64,
    access_mode: WebdavAccessMode,
) -> Result<WebdavAccount> {
    let account = webdav_account_repo::find_by_id(state.writer_db(), id).await?;
    if account.team_id.is_some() {
        return Err(AsterError::auth_forbidden(
            "team WebDAV account must be managed from the team workspace",
        ));
    }
    crate::ownership::verify_owner(account.user_id, user_id, "account")?;
    apply_access_mode_update(state, account, access_mode).await
}

/// Updates a team account's access mode; only the owner or a team manager
/// may do so.
pub async fn set_team_access_mode(
    state: &impl SharedRuntimeState,
    id: i64,
    actor_user_id: i64,
    team_id: i64,
    access_mode: WebdavAccessMode,
) -> Result<WebdavAccount> {
    let role =
        crate::services::workspace::storage::load_team_member_role(state, team_id, actor_user_id)
            .await?;
    let account = webdav_account_repo::find_by_id(state.writer_db(), id).await?;
    if account.team_id != Some(team_id) {
        return Err(AsterError::record_not_found(format!(
            "webdav_account #{id}"
        )));
    }
    if account.user_id != actor_user_id && !role.can_manage_team() {
        return Err(AsterError::auth_forbidden(
            "team WebDAV account can only be managed by its owner or a team manager",
        ));
    }
    apply_access_mode_update(state, account, access_mode).await
}

async fn apply_access_mode_update(
    state: &impl SharedRuntimeState,
    account: webdav_account::Model,
    access_mode: WebdavAccessMode,
) -> Result<WebdavAccount> {
    let username = account.username.clone();
    let mut active: webdav_account::ActiveModel = account.into();
    active.access_mode = Set(access_mode);
    active.updated_at = Set(Utc::now());
    let updated = webdav_account_repo::update(state.writer_db(), active)
        .await
        .map(Into::into)?;
    crate::webdav::auth::invalidate_webdav_auth_for_username(state, &username).await;
    Ok(updated)
}

/// Apply an account edit using the writer's current permissions and folder scope.
pub(crate) async fn update(
    state: &impl SharedRuntimeState,
    id: i64,
    scope: WorkspaceStorageScope,
    root_folder_id: NullablePatch<i64>,
    access_mode: Option<WebdavAccessMode>,
) -> Result<WebdavAccountUpdateResult> {
    let result = transaction::with_transaction(state.writer_db(), async |txn| {
        // Match the workspace → actor → credential lock order used by WebDAV writes.
        let access = authorize_workspace_on(
            txn,
            scope,
            WorkspaceOperation::UpdateMetadata,
            &WorkspaceAccessConstraints::default(),
        )
        .await?;
        let account = webdav_account_repo::find_for_authorization(txn, id, true)
            .await?
            .ok_or_else(|| AsterError::record_not_found(format!("webdav_account #{id}")))?;
        match scope {
            WorkspaceStorageScope::Personal { user_id } => {
                if account.team_id.is_some() {
                    return Err(AsterError::auth_forbidden(
                        "team WebDAV account must be managed from the team workspace",
                    ));
                }
                crate::ownership::verify_owner(account.user_id, user_id, "account")?;
            }
            WorkspaceStorageScope::Team {
                team_id,
                actor_user_id,
            } => {
                if account.team_id != Some(team_id) {
                    return Err(AsterError::record_not_found(format!(
                        "webdav_account #{id}"
                    )));
                }
                if account.user_id != actor_user_id
                    && !team_member_repo::find_by_team_and_user_for_authorization(
                        txn,
                        team_id,
                        actor_user_id,
                        true,
                    )
                    .await?
                    .is_some_and(|member| member.role.can_manage_team())
                {
                    return Err(AsterError::auth_forbidden(
                        "team WebDAV account can only be managed by its owner or a team manager",
                    ));
                }
            }
        }

        let old_root_folder_id = account.root_folder_id;
        let old_access_mode = account.access_mode;
        let mut active: webdav_account::ActiveModel = account.into();
        // Leave omitted fields Unchanged so they never appear in the SQL SET list.
        match root_folder_id {
            NullablePatch::Absent => {}
            NullablePatch::Null => active.root_folder_id = Set(None),
            NullablePatch::Value(fid) => {
                if fid <= 0 {
                    return Err(AsterError::validation_error(
                        "root_folder_id must be greater than 0",
                    ));
                }
                access.parent(Some(fid)).await?;
                active.root_folder_id = Set(Some(fid));
            }
        }
        if let Some(mode) = access_mode {
            active.access_mode = Set(mode);
        }
        active.updated_at = Set(Utc::now());
        let account: WebdavAccount = webdav_account_repo::update(txn, active).await?.into();
        let folder_ids: Vec<_> = [old_root_folder_id, account.root_folder_id]
            .into_iter()
            .flatten()
            .collect();
        let folder_ids = existing_root_folder_ids(txn, scope.into(), &folder_ids).await?;
        let paths = crate::services::files::folder::build_folder_paths(txn, &folder_ids).await?;
        Ok(WebdavAccountUpdateResult {
            old_root_folder_id,
            old_root_folder_path: old_root_folder_id.and_then(|fid| paths.get(&fid).cloned()),
            new_root_folder_path: account
                .root_folder_id
                .and_then(|fid| paths.get(&fid).cloned()),
            old_access_mode,
            account,
        })
    })
    .await?;

    crate::webdav::auth::invalidate_webdav_auth_for_username(state, &result.account.username).await;
    Ok(result)
}

/// 测试 WebDAV 凭据是否正确
pub async fn test_credentials(
    state: &impl SharedRuntimeState,
    actor_user_id: i64,
    username: &str,
    password: &str,
) -> Result<()> {
    let invalid_credentials = || AsterError::auth_invalid_credentials("invalid WebDAV credentials");
    let account = webdav_account_repo::find_by_username(state.writer_db(), username)
        .await?
        .ok_or_else(invalid_credentials)?;

    let can_manage = match account.team_id {
        Some(team_id) => crate::services::workspace::storage::load_team_member_role(
            state,
            team_id,
            actor_user_id,
        )
        .await
        .is_ok_and(|role| account.user_id == actor_user_id || role.can_manage_team()),
        None => account.user_id == actor_user_id,
    };
    if !can_manage {
        return Err(invalid_credentials());
    }

    if !account.is_active {
        return Err(invalid_credentials());
    }

    let verification = state
        .runtime_config()
        .password_hash_runtime()
        .verify_password(password, &account.password_hash)
        .await?;
    if !verification.is_valid {
        return Err(invalid_credentials());
    }

    let user =
        crate::db::repository::user_repo::find_by_id(state.writer_db(), account.user_id).await?;
    if !user.status.is_active() {
        return Err(invalid_credentials());
    }

    if let Some(team_id) = account.team_id
        && crate::services::workspace::scope::authorize_workspace_on(
            state.writer_db(),
            crate::services::workspace::scope::WorkspaceStorageScope::Team {
                team_id,
                actor_user_id: account.user_id,
            },
            crate::services::workspace::scope::WorkspaceOperation::ReadMetadata,
            &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
        )
        .await
        .is_err()
    {
        return Err(invalid_credentials());
    }

    if verification.needs_rehash {
        upgrade_password_hash_if_needed(state, &account, password).await;
    }

    Ok(())
}

pub(crate) async fn upgrade_password_hash_if_needed(
    state: &impl SharedRuntimeState,
    account: &webdav_account::Model,
    password: &str,
) {
    let new_hash = match state
        .runtime_config()
        .password_hash_runtime()
        .hash_password(password)
        .await
    {
        Ok(hash) => hash,
        Err(error) => {
            tracing::warn!(
                webdav_account_id = account.id,
                "failed to generate upgraded WebDAV password hash: {error}"
            );
            return;
        }
    };

    match webdav_account_repo::update_password_hash_if_current(
        state.writer_db(),
        account.id,
        &account.password_hash,
        &new_hash,
    )
    .await
    {
        Ok(true) => tracing::info!(
            webdav_account_id = account.id,
            "upgraded WebDAV password hash policy"
        ),
        Ok(false) => tracing::debug!(
            webdav_account_id = account.id,
            "skipped WebDAV password hash upgrade after concurrent credential change"
        ),
        Err(error) => tracing::warn!(
            webdav_account_id = account.id,
            "failed to persist upgraded WebDAV password hash: {error}"
        ),
    }
}

/// 生成随机密码
fn generate_random_password(len: usize) -> String {
    use rand::RngExt;
    const CHARSET: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let mut rng = rand::rng();
    (0..len)
        .map(|_| {
            let idx = rng.random_range(0..CHARSET.len());
            CHARSET[idx] as char
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{WEBDAV_PASSWORD_MIN_LENGTH, WEBDAV_USERNAME_MAX_BYTES, validate_username};

    #[test]
    fn username_validation_accepts_printable_ascii_without_colon() {
        assert!(validate_username("reader").is_ok());
        assert!(validate_username("user-01_backup@example").is_ok());
        assert!(validate_username("  padded-name  ").is_ok());
        assert!(validate_username(&"a".repeat(WEBDAV_USERNAME_MAX_BYTES)).is_ok());
    }

    #[test]
    fn username_validation_rejects_colon_non_ascii_and_oversize() {
        // ':' 是 Basic auth user-id 与 password 的分隔符
        assert!(validate_username("user:pass").is_err());
        assert!(validate_username("").is_err());
        assert!(validate_username("   ").is_err());
        // 非 ASCII（中文）与控制字符都不允许
        assert!(validate_username("用户").is_err());
        assert!(validate_username("bad\nnewline").is_err());
        assert!(validate_username(&"a".repeat(WEBDAV_USERNAME_MAX_BYTES + 1)).is_err());
    }

    #[test]
    fn password_min_length_constant_covers_generated_passwords() {
        // 服务端自动生成的 16 位密码必须始终高于最小长度约束
        const { assert!(WEBDAV_PASSWORD_MIN_LENGTH <= 16) };
    }
}
