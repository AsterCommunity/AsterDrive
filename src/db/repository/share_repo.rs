//! 仓储模块：`share_repo`。

use chrono::{DateTime, Utc};
use std::collections::HashSet;

use crate::api::pagination::AdminShareSortBy;
use crate::errors::{AsterError, Result};
use aster_drive_model::entities::folder;
use aster_drive_model::entities::share::{self, Entity as Share};
use aster_forge_api::SortOrder;
use aster_forge_db::lock::{Locked, LockingSelect};
use aster_forge_db::pagination::fetch_offset_page;
use aster_forge_db::sort::{order_by_column_with_id, order_by_id};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, Condition, ConnectionTrait, DatabaseConnection, EntityTrait,
    ExprTrait, PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, Select, sea_query::Expr,
};

#[derive(Clone, Copy)]
enum ShareScope {
    Personal { user_id: i64 },
    Team { team_id: i64 },
}

fn scope_condition(scope: ShareScope) -> Condition {
    match scope {
        ShareScope::Personal { user_id } => Condition::all()
            .add(share::Column::UserId.eq(user_id))
            .add(share::Column::TeamId.is_null()),
        ShareScope::Team { team_id } => Condition::all().add(share::Column::TeamId.eq(team_id)),
    }
}

/// Finds a share by id.
///
/// Errors with `ShareNotFound` when the share does not exist.
pub async fn find_by_id<C: ConnectionTrait>(db: &C, id: i64) -> Result<share::Model> {
    Share::find_by_id(id)
        .one(db)
        .await
        .map_err(AsterError::from)?
        .ok_or_else(|| AsterError::share_not_found(format!("share #{id}")))
}

/// 统计所有分享总数
pub async fn count_all(db: &DatabaseConnection) -> Result<u64> {
    Share::find().count(db).await.map_err(AsterError::from)
}

/// Lists the shares with the given ids; unknown ids are simply absent from the result.
pub async fn find_by_ids<C: ConnectionTrait>(db: &C, ids: &[i64]) -> Result<Vec<share::Model>> {
    if ids.is_empty() {
        return Ok(vec![]);
    }
    Share::find()
        .filter(share::Column::Id.is_in(ids.iter().copied()))
        .all(db)
        .await
        .map_err(AsterError::from)
}

async fn find_by_ids_in_scope<C: ConnectionTrait>(
    db: &C,
    scope: ShareScope,
    ids: &[i64],
) -> Result<Vec<share::Model>> {
    if ids.is_empty() {
        return Ok(vec![]);
    }
    Share::find()
        .filter(scope_condition(scope))
        .filter(share::Column::Id.is_in(ids.iter().copied()))
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// Lists the given ids' shares owned by the user; shares outside the personal scope are
/// dropped.
pub async fn find_by_ids_in_personal_scope<C: ConnectionTrait>(
    db: &C,
    user_id: i64,
    ids: &[i64],
) -> Result<Vec<share::Model>> {
    find_by_ids_in_scope(db, ShareScope::Personal { user_id }, ids).await
}

/// Lists the given ids' shares belonging to the team; shares outside the team scope are
/// dropped.
pub async fn find_by_ids_in_team_scope<C: ConnectionTrait>(
    db: &C,
    team_id: i64,
    ids: &[i64],
) -> Result<Vec<share::Model>> {
    find_by_ids_in_scope(db, ShareScope::Team { team_id }, ids).await
}

/// Finds a share by its public access token.
pub async fn find_by_token<C: ConnectionTrait>(
    db: &C,
    token: &str,
) -> Result<Option<share::Model>> {
    Share::find()
        .filter(share::Column::Token.eq(token))
        .one(db)
        .await
        .map_err(AsterError::from)
}

/// Lists the user's personal shares, newest first.
pub async fn find_by_user<C: ConnectionTrait>(db: &C, user_id: i64) -> Result<Vec<share::Model>> {
    Share::find()
        .filter(scope_condition(ShareScope::Personal { user_id }))
        .order_by_desc(share::Column::CreatedAt)
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// Lists the team's shares, newest first.
pub async fn find_by_team<C: ConnectionTrait>(db: &C, team_id: i64) -> Result<Vec<share::Model>> {
    Share::find()
        .filter(scope_condition(ShareScope::Team { team_id }))
        .order_by_desc(share::Column::CreatedAt)
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// Returns one page of the user's personal shares and the total count, newest first.
pub async fn find_by_user_paginated(
    db: &DatabaseConnection,
    user_id: i64,
    limit: u64,
    offset: u64,
) -> Result<(Vec<share::Model>, u64)> {
    fetch_offset_page(
        db,
        Share::find()
            .filter(scope_condition(ShareScope::Personal { user_id }))
            .order_by_desc(share::Column::CreatedAt),
        limit,
        offset,
    )
    .await
}

/// Returns one page of the team's shares and the total count, newest first.
pub async fn find_by_team_paginated(
    db: &DatabaseConnection,
    team_id: i64,
    limit: u64,
    offset: u64,
) -> Result<(Vec<share::Model>, u64)> {
    fetch_offset_page(
        db,
        Share::find()
            .filter(scope_condition(ShareScope::Team { team_id }))
            .order_by_desc(share::Column::CreatedAt),
        limit,
        offset,
    )
    .await
}

/// Returns one admin page of shares and the total count.
///
/// `target_type` restricts to file or folder shares; `user_id` restricts to one owner.
pub async fn find_paginated(
    db: &DatabaseConnection,
    limit: u64,
    offset: u64,
    sort_by: AdminShareSortBy,
    sort_order: SortOrder,
    target_type: Option<aster_drive_model::types::EntityType>,
    user_id: Option<i64>,
) -> Result<(Vec<share::Model>, u64)> {
    let mut query = Share::find();
    if let Some(user_id) = user_id {
        query = query.filter(share::Column::UserId.eq(user_id));
    }
    if let Some(target_type) = target_type {
        query = match target_type {
            aster_drive_model::types::EntityType::File => {
                query.filter(share::Column::FileId.is_not_null())
            }
            aster_drive_model::types::EntityType::Folder => {
                query.filter(share::Column::FolderId.is_not_null())
            }
        };
    }
    fetch_offset_page(
        db,
        apply_admin_share_sort(query, sort_by, sort_order),
        limit,
        offset,
    )
    .await
}

fn apply_admin_share_sort(
    query: Select<Share>,
    sort_by: AdminShareSortBy,
    sort_order: SortOrder,
) -> Select<Share> {
    match sort_by {
        AdminShareSortBy::Id => order_by_id(query, share::Column::Id, sort_order),
        AdminShareSortBy::Token => {
            order_by_column_with_id(query, share::Column::Token, sort_order, share::Column::Id)
        }
        AdminShareSortBy::UserId => {
            order_by_column_with_id(query, share::Column::UserId, sort_order, share::Column::Id)
        }
        AdminShareSortBy::DownloadCount => order_by_column_with_id(
            query,
            share::Column::DownloadCount,
            sort_order,
            share::Column::Id,
        ),
        AdminShareSortBy::MaxDownloads => order_by_column_with_id(
            query,
            share::Column::MaxDownloads,
            sort_order,
            share::Column::Id,
        ),
        AdminShareSortBy::ExpiresAt => order_by_column_with_id(
            query,
            share::Column::ExpiresAt,
            sort_order,
            share::Column::Id,
        ),
        AdminShareSortBy::CreatedAt => order_by_column_with_id(
            query,
            share::Column::CreatedAt,
            sort_order,
            share::Column::Id,
        ),
        AdminShareSortBy::UpdatedAt => order_by_column_with_id(
            query,
            share::Column::UpdatedAt,
            sort_order,
            share::Column::Id,
        ),
    }
}

/// 查找用户对同一资源是否已有活跃分享
async fn find_active_by_resource_in_scope<C: ConnectionTrait>(
    db: &C,
    scope: ShareScope,
    file_id: Option<i64>,
    folder_id: Option<i64>,
    now: DateTime<Utc>,
) -> Result<Option<share::Model>> {
    let mut q = Share::find()
        .filter(scope_condition(scope))
        .filter(active_share_condition(now));
    if let Some(file_id) = file_id {
        q = q.filter(share::Column::FileId.eq(file_id));
    }
    if let Some(folder_id) = folder_id {
        q = q.filter(share::Column::FolderId.eq(folder_id));
    }
    q.one(db).await.map_err(AsterError::from)
}

/// Returns the user's active share of a file or folder, ignoring expired or exhausted ones.
pub async fn find_active_by_resource<C: ConnectionTrait>(
    db: &C,
    user_id: i64,
    file_id: Option<i64>,
    folder_id: Option<i64>,
    now: DateTime<Utc>,
) -> Result<Option<share::Model>> {
    find_active_by_resource_in_scope(
        db,
        ShareScope::Personal { user_id },
        file_id,
        folder_id,
        now,
    )
    .await
}

/// Returns the team's active share of a file or folder, ignoring expired or exhausted ones.
pub async fn find_active_by_team_resource<C: ConnectionTrait>(
    db: &C,
    team_id: i64,
    file_id: Option<i64>,
    folder_id: Option<i64>,
    now: DateTime<Utc>,
) -> Result<Option<share::Model>> {
    find_active_by_resource_in_scope(db, ShareScope::Team { team_id }, file_id, folder_id, now)
        .await
}

fn active_share_condition(now: DateTime<Utc>) -> Condition {
    Condition::all()
        .add(
            Condition::any()
                .add(share::Column::ExpiresAt.is_null())
                .add(share::Column::ExpiresAt.gte(now)),
        )
        .add(available_downloads_condition())
}

fn available_downloads_condition() -> Condition {
    Condition::any()
        .add(share::Column::MaxDownloads.eq(0))
        .add(Expr::col(share::Column::DownloadCount).lt(Expr::col(share::Column::MaxDownloads)))
}

async fn find_active_ids_in_scope<C: ConnectionTrait>(
    db: &C,
    scope: ShareScope,
    column: share::Column,
    ids: &[i64],
    now: DateTime<Utc>,
) -> Result<HashSet<i64>> {
    if ids.is_empty() {
        return Ok(HashSet::new());
    }

    let rows = Share::find()
        .select_only()
        .column(column)
        .filter(scope_condition(scope))
        .filter(column.is_in(ids.iter().copied()))
        .filter(column.is_not_null())
        .filter(active_share_condition(now))
        .into_tuple::<Option<i64>>()
        .all(db)
        .await
        .map_err(AsterError::from)?;

    Ok(rows.into_iter().flatten().collect())
}

/// Returns the subset of the given file ids that have an active share owned by the user.
pub async fn find_active_file_ids<C: ConnectionTrait>(
    db: &C,
    user_id: i64,
    file_ids: &[i64],
    now: DateTime<Utc>,
) -> Result<HashSet<i64>> {
    find_active_ids_in_scope(
        db,
        ShareScope::Personal { user_id },
        share::Column::FileId,
        file_ids,
        now,
    )
    .await
}

/// Returns the subset of the given file ids that have an active share in the team.
pub async fn find_active_team_file_ids<C: ConnectionTrait>(
    db: &C,
    team_id: i64,
    file_ids: &[i64],
    now: DateTime<Utc>,
) -> Result<HashSet<i64>> {
    find_active_ids_in_scope(
        db,
        ShareScope::Team { team_id },
        share::Column::FileId,
        file_ids,
        now,
    )
    .await
}

/// Returns the subset of the given folder ids that have an active share owned by the user.
pub async fn find_active_folder_ids<C: ConnectionTrait>(
    db: &C,
    user_id: i64,
    folder_ids: &[i64],
    now: DateTime<Utc>,
) -> Result<HashSet<i64>> {
    find_active_ids_in_scope(
        db,
        ShareScope::Personal { user_id },
        share::Column::FolderId,
        folder_ids,
        now,
    )
    .await
}

/// Returns the subset of the given folder ids that have an active share in the team.
pub async fn find_active_team_folder_ids<C: ConnectionTrait>(
    db: &C,
    team_id: i64,
    folder_ids: &[i64],
    now: DateTime<Utc>,
) -> Result<HashSet<i64>> {
    find_active_ids_in_scope(
        db,
        ShareScope::Team { team_id },
        share::Column::FolderId,
        folder_ids,
        now,
    )
    .await
}

/// Inserts a new share row.
pub async fn create<C: ConnectionTrait>(db: &C, model: share::ActiveModel) -> Result<share::Model> {
    model.insert(db).await.map_err(AsterError::from)
}

/// Updates an existing share row.
pub async fn update<C: ConnectionTrait>(db: &C, model: share::ActiveModel) -> Result<share::Model> {
    model.update(db).await.map_err(AsterError::from)
}

/// Replaces a share password hash only when it has not changed since verification.
pub async fn update_password_hash_if_current<C: ConnectionTrait>(
    db: &C,
    share_id: i64,
    current_hash: &str,
    new_hash: &str,
) -> Result<bool> {
    let result = Share::update_many()
        .col_expr(share::Column::Password, Expr::value(Some(new_hash)))
        .filter(share::Column::Id.eq(share_id))
        .filter(share::Column::Password.eq(current_hash))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(result.rows_affected == 1)
}

/// Deletes a share row by id.
pub async fn delete<C: ConnectionTrait>(db: &C, id: i64) -> Result<()> {
    Share::delete_by_id(id)
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(())
}

/// Deletes the shares with the given ids.
pub async fn delete_many<C: ConnectionTrait>(db: &C, ids: &[i64]) -> Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    Share::delete_many()
        .filter(share::Column::Id.is_in(ids.iter().copied()))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(())
}

/// Deletes all shares of the given files, returning the deleted row count.
pub async fn delete_by_file_ids<C: ConnectionTrait>(db: &C, file_ids: &[i64]) -> Result<u64> {
    if file_ids.is_empty() {
        return Ok(0);
    }
    let res = Share::delete_many()
        .filter(share::Column::FileId.is_in(file_ids.iter().copied()))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(res.rows_affected)
}

/// Deletes all shares of the given folders, returning the deleted row count.
pub async fn delete_by_folder_ids<C: ConnectionTrait>(db: &C, folder_ids: &[i64]) -> Result<u64> {
    if folder_ids.is_empty() {
        return Ok(0);
    }
    let res = Share::delete_many()
        .filter(share::Column::FolderId.is_in(folder_ids.iter().copied()))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(res.rows_affected)
}

/// Points the shares of the folder `from` at `to` and returns their tokens.
///
/// Creating a share locks its folder row first, so with both rows locked no share can appear
/// meanwhile. The locking read also sees rows newer than the transaction's MySQL snapshot. The
/// workspace filter lets both statements use an index, so they lock only this folder's shares.
pub(crate) async fn rebind_folder<C: aster_forge_db::transaction::InTransaction>(
    txn: &C,
    from: &Locked<'_, folder::Model>,
    to: &Locked<'_, folder::Model>,
) -> Result<Vec<String>> {
    let scope = match (from.team_id, from.owner_user_id) {
        (Some(team_id), _) => ShareScope::Team { team_id },
        (None, Some(user_id)) => ShareScope::Personal { user_id },
        (None, None) => return Err(AsterError::internal_error("folder has no workspace")),
    };
    let of_folder = || scope_condition(scope).add(share::Column::FolderId.eq(from.id));
    let shares = Share::find()
        .filter(of_folder())
        .all_for_update(txn)
        .await
        .map_err(AsterError::from)?;
    Share::update_many()
        .col_expr(share::Column::FolderId, Expr::value(Some(to.id)))
        .filter(of_folder())
        .exec(txn)
        .await
        .map_err(AsterError::from)?;
    Ok(shares.iter().map(|share| share.token.clone()).collect())
}

/// 原子递增 view_count
pub async fn increment_view_count<C: ConnectionTrait>(db: &C, id: i64) -> Result<()> {
    Share::update_many()
        .col_expr(
            share::Column::ViewCount,
            Expr::col(share::Column::ViewCount).add(1i64),
        )
        .filter(share::Column::Id.eq(id))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(())
}

/// 原子递增 download_count，同时校验下载限制。
/// 返回 false 表示已达上限未递增。
pub async fn increment_download_count<C: ConnectionTrait>(db: &C, id: i64) -> Result<bool> {
    let result = Share::update_many()
        .col_expr(
            share::Column::DownloadCount,
            Expr::col(share::Column::DownloadCount).add(1i64),
        )
        .filter(share::Column::Id.eq(id))
        // 只在未达上限时递增（max_downloads=0 表示不限）
        .filter(available_downloads_condition())
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(result.rows_affected > 0)
}

/// 批量删除用户的所有分享链接
pub async fn delete_all_by_user<C: ConnectionTrait>(db: &C, user_id: i64) -> Result<u64> {
    let res = Share::delete_many()
        .filter(share::Column::UserId.eq(user_id))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(res.rows_affected)
}

/// Deletes all shares owned by the team, returning the deleted row count.
pub async fn delete_all_by_team<C: ConnectionTrait>(db: &C, team_id: i64) -> Result<u64> {
    let res = Share::delete_many()
        .filter(share::Column::TeamId.eq(team_id))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(res.rows_affected)
}
