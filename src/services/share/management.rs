//! 分享管理侧逻辑。
//!
//! 这里处理的是“谁可以创建、查看、删除 share”，而不是公开 token 访问。
//! 因此所有入口都先建立在 `WorkspaceStorageScope` 之上，再进入 share 记录本身。

use aster_forge_db::clock::WaitBound;
use aster_forge_db::transaction;
use std::collections::HashMap;

use chrono::Utc;
use sea_orm::{DatabaseConnection, Set};

use crate::api::pagination::AdminShareSortBy;
use crate::db::repository::{file_repo, folder_repo, share_repo};
use crate::errors::{AsterError, Result};
use crate::runtime::SharedRuntimeState;
use crate::services::{
    commit_effects::CommitEffects, files::batch, user::account, user::profile,
    workspace::storage::WorkspaceStorageScope,
};
use aster_drive_model::entities::share;
use aster_forge_api::{CursorPage, DateTimeIdCursor, PageLimit, SortOrder, StringIdCursor};
use aster_forge_utils::id;

use super::cache::{
    invalidate_active_share_target_cache_for_scope, invalidate_active_share_target_cache_for_share,
    invalidate_share_token_record_cache, invalidate_share_token_record_cache_for_share,
};
use super::models::{
    MyShareInfo, ShareInfo, ShareTarget, ShareUpdateOutcome, share_info_from_model,
    share_target_for_share,
};
use super::shared::{
    load_share_in_scope, lock_share_resource_in_scope, remaining_downloads, resolve_share_resource,
    resolve_share_status, validate_max_downloads,
};

pub(crate) async fn create_share_in_scope(
    state: &impl SharedRuntimeState,
    scope: WorkspaceStorageScope,
    target: ShareTarget,
    password: Option<String>,
    expires_at: Option<chrono::DateTime<Utc>>,
    max_downloads: i64,
) -> Result<ShareInfo> {
    let db = state.writer_db();
    let (file_id, folder_id) = target.into_ids();
    tracing::debug!(
        scope = ?scope,
        target = ?target,
        has_password = password.as_ref().is_some_and(|value| !value.is_empty()),
        has_expiry = expires_at.is_some(),
        max_downloads,
        "creating share"
    );
    crate::services::workspace::scope::authorize_workspace_on(
        db,
        scope,
        crate::services::workspace::scope::WorkspaceOperation::ReadMetadata,
        &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
    )
    .await?;

    validate_max_downloads(max_downloads)?;

    let password_hash = match password {
        Some(ref value) if !value.is_empty() => Some(
            state
                .runtime_config()
                .password_hash_runtime()
                .hash_password(value)
                .await?
                .into_string(),
        ),
        _ => None,
    };

    let clock = state.clock().clone();
    let created = transaction::with_transaction_effects(
        db,
        CommitEffects::new(state),
        async |txn, effects| {
            let result: Result<share::Model> = async {
                // Authorize inside the writer transaction: the mutating grant locks the workspace
                // namespace and the user/team row before the target file/folder row is locked, so a
                // concurrent folder move (which takes the same rows in the same order) cannot deadlock
                // the insert's foreign-key check against the target row lock (#862).
                crate::services::workspace::scope::authorize_workspace_mutation_on(
                    txn,
                    scope,
                    crate::services::workspace::scope::WorkspaceOperation::CreateShare,
                    &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
                )
                .await?;
                lock_share_resource_in_scope(txn, scope, file_id, folder_id).await?;
                aster_forge_db::pause_point!("share.create.after_resource_lock");
                let now = clock.now_unlocked(WaitBound::RowLocksOf("a share transaction"))?;

                // share 对同一资源只允许保留一条活跃记录。
                // 这里在锁住目标资源后再检查，可避免并发创建时双写活跃 share。
                let existing = match scope {
                    WorkspaceStorageScope::Personal { user_id } => {
                        share_repo::find_active_by_resource(txn, user_id, file_id, folder_id, now)
                            .await?
                    }
                    WorkspaceStorageScope::Team { team_id, .. } => {
                        share_repo::find_active_by_team_resource(
                            txn, team_id, file_id, folder_id, now,
                        )
                        .await?
                    }
                };

                if let Some(existing) = existing {
                    let is_expired = existing.expires_at.is_some_and(|exp| exp < now);
                    if !is_expired {
                        return Err(AsterError::validation_error(
                            "an active share already exists for this resource",
                        ));
                    }
                    share_repo::delete(txn, existing.id).await?;
                }

                let model = share::ActiveModel {
                    token: Set(id::new_short_token()),
                    user_id: Set(scope.actor_user_id()),
                    team_id: Set(scope.team_id()),
                    file_id: Set(file_id),
                    folder_id: Set(folder_id),
                    password: Set(password_hash),
                    expires_at: Set(expires_at),
                    max_downloads: Set(max_downloads),
                    download_count: Set(0),
                    view_count: Set(0),
                    created_at: Set(now),
                    updated_at: Set(now),
                    ..Default::default()
                };
                let created = share_repo::create(txn, model).await?;
                Ok(created)
            }
            .await;
            let created = result?;
            effects.invalidate_share_targets(scope);
            Ok::<_, AsterError>(created)
        },
    )
    .await?;
    tracing::debug!(
        scope = ?scope,
        share_id = created.id,
        target = ?target,
        "created share"
    );
    share_info_from_model_with_user(state, created).await
}

/// Creates a share in a user's personal workspace.
///
/// At most one active share may exist per target resource; an expired share
/// on the same resource is deleted and replaced. The password is stored only
/// as a hash, and a `max_downloads` of `0` means unlimited downloads.
pub async fn create_share(
    state: &impl SharedRuntimeState,
    user_id: i64,
    target: ShareTarget,
    password: Option<String>,
    expires_at: Option<chrono::DateTime<Utc>>,
    max_downloads: i64,
) -> Result<ShareInfo> {
    create_share_in_scope(
        state,
        WorkspaceStorageScope::Personal { user_id },
        target,
        password,
        expires_at,
        max_downloads,
    )
    .await
}

pub(crate) async fn list_shares_paginated_in_scope(
    state: &impl SharedRuntimeState,
    scope: WorkspaceStorageScope,
    limit: PageLimit,
    after: Option<(chrono::DateTime<Utc>, i64)>,
) -> Result<CursorPage<MyShareInfo, DateTimeIdCursor>> {
    tracing::debug!(
        scope = ?scope,
        limit = limit.get(),
        has_cursor = after.is_some(),
        "listing paginated shares"
    );
    crate::services::workspace::scope::authorize_workspace_on(
        state.writer_db(),
        scope,
        crate::services::workspace::scope::WorkspaceOperation::ReadMetadata,
        &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
    )
    .await?;
    let page = match scope {
        WorkspaceStorageScope::Personal { user_id } => {
            share_repo::find_by_user_cursor(state.reader_db(), user_id, limit, after).await?
        }
        WorkspaceStorageScope::Team { team_id, .. } => {
            share_repo::find_by_team_cursor(state.reader_db(), team_id, limit, after).await?
        }
    };
    let now = state.clock().now_unlocked(WaitBound::NoLock)?;
    let items = build_my_share_infos(state.reader_db(), page.items, now).await?;
    let page = CursorPage::new(items, page.total, page.limit, page.next_cursor);
    tracing::debug!(
        scope = ?scope,
        total = page.total,
        returned = page.items.len(),
        limit = page.limit,
        has_next_cursor = page.next_cursor.is_some(),
        "listed paginated shares"
    );
    Ok(page)
}

pub(crate) async fn delete_share_in_scope(
    state: &impl SharedRuntimeState,
    scope: WorkspaceStorageScope,
    share_id: i64,
) -> Result<()> {
    tracing::debug!(scope = ?scope, share_id, "deleting share");
    let share = load_share_in_scope(state, scope, share_id).await?;
    share_repo::delete(state.writer_db(), share_id).await?;
    invalidate_active_share_target_cache_for_scope(state, scope).await;
    invalidate_share_token_record_cache_for_share(state, &share).await;
    tracing::debug!(scope = ?scope, share_id, "deleted share");
    Ok(())
}

pub(crate) async fn update_share_in_scope(
    state: &impl SharedRuntimeState,
    scope: WorkspaceStorageScope,
    share_id: i64,
    password: Option<String>,
    expires_at: Option<chrono::DateTime<Utc>>,
    max_downloads: i64,
) -> Result<ShareUpdateOutcome> {
    tracing::debug!(
        scope = ?scope,
        share_id,
        update_password = password.is_some(),
        has_expiry = expires_at.is_some(),
        max_downloads,
        "updating share"
    );
    validate_max_downloads(max_downloads)?;

    let existing = load_share_in_scope(state, scope, share_id).await?;
    let existing_token = existing.token.clone();
    let has_password = match password.as_deref() {
        Some(value) => !value.is_empty(),
        None => existing.password.is_some(),
    };
    let mut active: share::ActiveModel = existing.into();

    if let Some(password) = password {
        active.password = if password.is_empty() {
            Set(None)
        } else {
            Set(Some(
                state
                    .runtime_config()
                    .password_hash_runtime()
                    .hash_password(&password)
                    .await?
                    .into_string(),
            ))
        };
    }

    active.expires_at = Set(expires_at);
    active.max_downloads = Set(max_downloads);
    active.updated_at = Set(state
        .clock()
        .now_unlocked(WaitBound::RowLocksOf("a share update"))?);

    let updated = share_info_from_model_with_user(
        state,
        share_repo::update(state.writer_db(), active).await?,
    )
    .await?;
    invalidate_active_share_target_cache_for_scope(state, scope).await;
    invalidate_share_token_record_cache(state, &existing_token).await;
    tracing::debug!(
        scope = ?scope,
        share_id = updated.id,
        max_downloads = updated.max_downloads,
        has_expiry = updated.expires_at.is_some(),
        "updated share"
    );
    Ok(ShareUpdateOutcome {
        share: updated,
        has_password,
    })
}

pub(crate) async fn batch_delete_shares_in_scope(
    state: &impl SharedRuntimeState,
    scope: WorkspaceStorageScope,
    share_ids: &[i64],
) -> Result<batch::BatchResult> {
    tracing::debug!(
        scope = ?scope,
        share_count = share_ids.len(),
        "batch deleting shares"
    );
    crate::services::workspace::scope::authorize_workspace_on(
        state.writer_db(),
        scope,
        crate::services::workspace::scope::WorkspaceOperation::ReadMetadata,
        &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
    )
    .await?;
    let mut result = batch::BatchResult {
        succeeded: 0,
        failed: 0,
        errors: vec![],
    };

    let scoped_shares = match scope {
        WorkspaceStorageScope::Personal { user_id } => {
            share_repo::find_by_ids_in_personal_scope(state.writer_db(), user_id, share_ids).await?
        }
        WorkspaceStorageScope::Team { team_id, .. } => {
            share_repo::find_by_ids_in_team_scope(state.writer_db(), team_id, share_ids).await?
        }
    };
    let share_map: HashMap<i64, share::Model> = scoped_shares
        .into_iter()
        .map(|share| (share.id, share))
        .collect();
    let mut ids_to_delete = Vec::new();
    let mut deleted_once = std::collections::HashSet::new();

    for &id in share_ids {
        if share_map.contains_key(&id) && deleted_once.insert(id) {
            result.succeeded = result.succeeded.saturating_add(1);
            ids_to_delete.push(id);
        } else {
            result.failed = result.failed.saturating_add(1);
            result.errors.push(batch::BatchItemError {
                entity_type: "share".to_string(),
                entity_id: id,
                error: AsterError::share_not_found(format!("share #{id}")).to_string(),
            });
        }
    }

    if !ids_to_delete.is_empty() {
        let deleted_tokens = ids_to_delete
            .iter()
            .filter_map(|share_id| share_map.get(share_id).map(|share| share.token.clone()))
            .collect();
        transaction::with_transaction_effects(
            state.writer_db(),
            CommitEffects::new(state),
            async |txn, effects| {
                share_repo::delete_many(txn, &ids_to_delete).await?;
                effects.invalidate_share_targets(scope);
                effects.invalidate_share_tokens(deleted_tokens);
                Ok::<_, AsterError>(())
            },
        )
        .await?;
    }

    tracing::debug!(
        scope = ?scope,
        succeeded = result.succeeded,
        failed = result.failed,
        "batch deleted shares"
    );
    Ok(result)
}

/// Lists the shares in a user's personal workspace with cursor pagination.
///
/// Includes shares in every status (active, expired, exhausted, or with a
/// deleted target); each item carries the resolved resource summary.
pub async fn list_my_shares_paginated(
    state: &impl SharedRuntimeState,
    user_id: i64,
    limit: PageLimit,
    after: Option<(chrono::DateTime<Utc>, i64)>,
) -> Result<CursorPage<MyShareInfo, DateTimeIdCursor>> {
    list_shares_paginated_in_scope(
        state,
        WorkspaceStorageScope::Personal { user_id },
        limit,
        after,
    )
    .await
}

/// Lists all shares in a team workspace with cursor pagination.
///
/// `user_id` is the acting user for workspace authorization, not an owner
/// filter: shares of every team member are included.
pub async fn list_team_shares_paginated(
    state: &impl SharedRuntimeState,
    team_id: i64,
    user_id: i64,
    limit: PageLimit,
    after: Option<(chrono::DateTime<Utc>, i64)>,
) -> Result<CursorPage<MyShareInfo, DateTimeIdCursor>> {
    list_shares_paginated_in_scope(
        state,
        WorkspaceStorageScope::Team {
            team_id,
            actor_user_id: user_id,
        },
        limit,
        after,
    )
    .await
}

/// Deletes a share from a user's personal workspace.
///
/// Deletion immediately revokes anonymous access through the share token by
/// invalidating the token record and active-target caches.
pub async fn delete_share(
    state: &impl SharedRuntimeState,
    share_id: i64,
    user_id: i64,
) -> Result<()> {
    delete_share_in_scope(state, WorkspaceStorageScope::Personal { user_id }, share_id).await
}

/// Deletes a share from a team workspace on behalf of the acting user.
///
/// Deletion immediately revokes anonymous access through the share token.
pub async fn delete_team_share(
    state: &impl SharedRuntimeState,
    team_id: i64,
    share_id: i64,
    user_id: i64,
) -> Result<()> {
    delete_share_in_scope(
        state,
        WorkspaceStorageScope::Team {
            team_id,
            actor_user_id: user_id,
        },
        share_id,
    )
    .await
}

/// Updates the password, expiry, and download limit of a personal share.
///
/// An empty password string removes protection and omitting the password
/// keeps the current one; a new hash also invalidates previously issued
/// password-verification cookies. Returns the updated share info.
pub async fn update_share(
    state: &impl SharedRuntimeState,
    share_id: i64,
    user_id: i64,
    password: Option<String>,
    expires_at: Option<chrono::DateTime<Utc>>,
    max_downloads: i64,
) -> Result<ShareInfo> {
    update_share_in_scope(
        state,
        WorkspaceStorageScope::Personal { user_id },
        share_id,
        password,
        expires_at,
        max_downloads,
    )
    .await
    .map(|outcome| outcome.share)
}

/// Updates the password, expiry, and download limit of a team share.
///
/// An empty password string removes protection and omitting the password
/// keeps the current one; a new hash also invalidates previously issued
/// password-verification cookies. Returns the updated share info.
pub async fn update_team_share(
    state: &impl SharedRuntimeState,
    team_id: i64,
    share_id: i64,
    user_id: i64,
    password: Option<String>,
    expires_at: Option<chrono::DateTime<Utc>>,
    max_downloads: i64,
) -> Result<ShareInfo> {
    update_share_in_scope(
        state,
        WorkspaceStorageScope::Team {
            team_id,
            actor_user_id: user_id,
        },
        share_id,
        password,
        expires_at,
        max_downloads,
    )
    .await
    .map(|outcome| outcome.share)
}

/// Validates a batch delete request: at least one share ID and no more than
/// the configured batch size limit.
pub fn validate_batch_share_ids(share_ids: &[i64]) -> Result<()> {
    if share_ids.is_empty() {
        return Err(AsterError::validation_error(
            "at least one share ID is required",
        ));
    }
    if share_ids.len() > batch::MAX_BATCH_ITEMS {
        return Err(AsterError::validation_error(format!(
            "batch size cannot exceed {} items",
            batch::MAX_BATCH_ITEMS
        )));
    }
    Ok(())
}

/// Deletes multiple personal shares in a single transaction.
///
/// IDs that do not resolve to a share in the caller's scope are reported
/// per-item as failures; token and target caches are invalidated for every
/// deleted share so their public tokens stop working.
pub async fn batch_delete_shares(
    state: &impl SharedRuntimeState,
    user_id: i64,
    share_ids: &[i64],
) -> Result<batch::BatchResult> {
    validate_batch_share_ids(share_ids)?;
    batch_delete_shares_in_scope(
        state,
        WorkspaceStorageScope::Personal { user_id },
        share_ids,
    )
    .await
}

/// Deletes multiple team shares in a single transaction on behalf of the
/// acting user.
///
/// IDs that do not resolve to a share in the team's scope are reported
/// per-item as failures.
pub async fn batch_delete_team_shares(
    state: &impl SharedRuntimeState,
    team_id: i64,
    user_id: i64,
    share_ids: &[i64],
) -> Result<batch::BatchResult> {
    validate_batch_share_ids(share_ids)?;
    batch_delete_shares_in_scope(
        state,
        WorkspaceStorageScope::Team {
            team_id,
            actor_user_id: user_id,
        },
        share_ids,
    )
    .await
}

/// Lists every share in the deployment for the admin console.
///
/// Cursor-paginated, with sorting, target-type filtering, and per-user
/// filtering; intended for administration, not for owner-facing listings.
pub async fn list_paginated(
    state: &impl SharedRuntimeState,
    limit: PageLimit,
    after: Option<(String, i64)>,
    sort_by: AdminShareSortBy,
    sort_order: SortOrder,
    target_type: Option<aster_drive_model::types::EntityType>,
    user_id: Option<i64>,
) -> Result<CursorPage<ShareInfo, StringIdCursor>> {
    let page = share_repo::find_paginated_cursor(
        state.reader_db(),
        limit,
        after,
        sort_by,
        sort_order,
        target_type,
        user_id,
    )
    .await?;
    let items = share_infos_from_models(state, page.items).await?;
    Ok(CursorPage::new(
        items,
        page.total,
        page.limit,
        page.next_cursor,
    ))
}

/// Deletes any share regardless of its owning workspace.
///
/// Admin-only entry point that bypasses personal/team scoping; invalidates
/// the target and token caches so the public token stops working immediately.
/// Deletes a share as an administrator and returns the removed share for
/// audit trails.
///
/// # Errors
/// Propagates repository errors, including not-found when the share is gone.
pub async fn admin_delete_share(
    state: &impl SharedRuntimeState,
    share_id: i64,
) -> Result<share::Model> {
    let share = share_repo::find_by_id(state.writer_db(), share_id).await?;
    share_repo::delete(state.writer_db(), share_id).await?;
    invalidate_active_share_target_cache_for_share(state, &share).await;
    invalidate_share_token_record_cache_for_share(state, &share).await;
    Ok(share)
}

async fn load_share_resources(
    db: &DatabaseConnection,
    shares: &[share::Model],
) -> Result<(
    HashMap<i64, aster_drive_model::entities::file::Model>,
    HashMap<i64, aster_drive_model::entities::folder::Model>,
)> {
    let mut file_ids = Vec::new();
    let mut folder_ids = Vec::new();
    for share in shares {
        match share_target_for_share(share)? {
            ShareTarget {
                r#type: aster_drive_model::types::EntityType::File,
                id,
            } => file_ids.push(id),
            ShareTarget {
                r#type: aster_drive_model::types::EntityType::Folder,
                id,
            } => folder_ids.push(id),
        }
    }

    let files = file_repo::find_by_ids(db, &file_ids).await?;
    let folders = folder_repo::find_by_ids(db, &folder_ids).await?;

    let file_map: HashMap<i64, aster_drive_model::entities::file::Model> =
        files.into_iter().map(|file| (file.id, file)).collect();
    let folder_map: HashMap<i64, aster_drive_model::entities::folder::Model> = folders
        .into_iter()
        .map(|folder| (folder.id, folder))
        .collect();

    Ok((file_map, folder_map))
}

async fn build_my_share_infos(
    db: &DatabaseConnection,
    shares: Vec<share::Model>,
    now: chrono::DateTime<Utc>,
) -> Result<Vec<MyShareInfo>> {
    let (file_map, folder_map) = load_share_resources(db, &shares).await?;

    let mut items = Vec::with_capacity(shares.len());
    for share in shares {
        let (resource_id, resource_name, resource_type, resource_deleted) =
            resolve_share_resource(&share, &file_map, &folder_map)?;
        let status = resolve_share_status(&share, resource_deleted, now);
        let remaining_downloads = remaining_downloads(share.max_downloads, share.download_count);

        items.push(MyShareInfo {
            id: share.id,
            token: share.token,
            resource_id,
            resource_name,
            resource_type,
            folder_icon: share
                .folder_id
                .and_then(|folder_id| folder_map.get(&folder_id))
                .map(crate::services::files::folder::FolderIcon::from_model),
            resource_deleted,
            has_password: share.password.is_some(),
            status,
            expires_at: share.expires_at,
            max_downloads: share.max_downloads,
            download_count: share.download_count,
            view_count: share.view_count,
            remaining_downloads,
            created_at: share.created_at,
            updated_at: share.updated_at,
        });
    }

    Ok(items)
}

async fn share_infos_from_models(
    state: &impl SharedRuntimeState,
    shares: Vec<share::Model>,
) -> Result<Vec<ShareInfo>> {
    let user_ids: Vec<i64> = shares.iter().map(|share| share.user_id).collect();
    let users =
        account::user_summaries_by_ids(state, &user_ids, profile::AvatarAudience::AdminUser)
            .await?;

    let (files, folders) = load_share_resources(state.reader_db(), &shares).await?;
    shares
        .into_iter()
        .map(|share| {
            let (_, name, _, deleted) = resolve_share_resource(&share, &files, &folders)?;
            let user = users.get(&share.user_id).cloned();
            share_info_from_model(share, user, (!deleted).then_some(name))
        })
        .collect()
}

async fn share_info_from_model_with_user(
    state: &impl SharedRuntimeState,
    share: share::Model,
) -> Result<ShareInfo> {
    let user =
        account::user_summary_by_id(state, share.user_id, profile::AvatarAudience::AdminUser)
            .await?;
    let (files, folders) =
        load_share_resources(state.writer_db(), std::slice::from_ref(&share)).await?;
    let (_, name, _, deleted) = resolve_share_resource(&share, &files, &folders)?;
    share_info_from_model(share, user, (!deleted).then_some(name))
}
