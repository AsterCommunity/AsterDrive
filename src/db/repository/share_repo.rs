//! 仓储模块：`share_repo`。

use chrono::{DateTime, Utc};
use std::collections::HashSet;

use crate::api::pagination::AdminShareSortBy;
use crate::db::repository::cursor;
use crate::errors::{AsterError, Result};
use aster_drive_model::entities::share::{self, Entity as Share};
use aster_forge_api::{CursorPage, DateTimeIdCursor, PageLimit, SortOrder, StringIdCursor};
use aster_forge_db::sort::{
    NullPlacement, after_id, after_optional_value, after_value, order_by_column,
    order_by_column_with_id, order_by_column_with_nulls,
};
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

/// Returns one keyset page of the user's personal shares, newest first, with the
/// total count and the next `(created_at, id)` cursor.
pub async fn find_by_user_cursor(
    db: &DatabaseConnection,
    user_id: i64,
    limit: PageLimit,
    after: Option<(chrono::DateTime<Utc>, i64)>,
) -> Result<CursorPage<share::Model, DateTimeIdCursor>> {
    let base = Share::find().filter(scope_condition(ShareScope::Personal { user_id }));
    share_created_cursor_page(db, base, limit, after).await
}

/// Returns one keyset page of the team's shares, newest first.
pub async fn find_by_team_cursor(
    db: &DatabaseConnection,
    team_id: i64,
    limit: PageLimit,
    after: Option<(chrono::DateTime<Utc>, i64)>,
) -> Result<CursorPage<share::Model, DateTimeIdCursor>> {
    let base = Share::find().filter(scope_condition(ShareScope::Team { team_id }));
    share_created_cursor_page(db, base, limit, after).await
}

async fn share_created_cursor_page(
    db: &DatabaseConnection,
    base: Select<Share>,
    limit: PageLimit,
    after: Option<(chrono::DateTime<Utc>, i64)>,
) -> Result<CursorPage<share::Model, DateTimeIdCursor>> {
    let total = base.clone().count(db).await.map_err(AsterError::from)?;
    if total == 0 {
        return Ok(CursorPage::new(Vec::new(), 0, limit.get(), None));
    }
    let mut query = base
        .order_by_desc(share::Column::CreatedAt)
        .order_by_desc(share::Column::Id);
    if let Some((created_at, id)) = after {
        query = query.filter(
            Condition::any()
                .add(share::Column::CreatedAt.lt(created_at))
                .add(
                    Condition::all()
                        .add(share::Column::CreatedAt.eq(created_at))
                        .add(share::Column::Id.lt(id)),
                ),
        );
    }
    let items = query
        .limit(limit.overfetch())
        .all(db)
        .await
        .map_err(AsterError::from)?;
    Ok(CursorPage::from_overfetch(items, total, limit, |last| {
        DateTimeIdCursor {
            value: last.created_at,
            id: last.id,
        }
    }))
}

/// Returns one admin keyset page of shares, with the total count and the next
/// `(sort value, id)` cursor.
///
/// `target_type` restricts to file or folder shares; `user_id` restricts to one owner.
pub async fn find_paginated_cursor(
    db: &DatabaseConnection,
    limit: PageLimit,
    after: Option<(String, i64)>,
    sort_by: AdminShareSortBy,
    sort_order: SortOrder,
    target_type: Option<aster_drive_model::types::EntityType>,
    user_id: Option<i64>,
) -> Result<CursorPage<share::Model, StringIdCursor>> {
    let mut query = Share::find();
    if let Some(user_id) = user_id {
        query = query.filter(share::Column::UserId.eq(user_id));
    }
    if let Some(target_type) = target_type {
        query = query.filter(match target_type {
            aster_drive_model::types::EntityType::File => share::Column::FileId.is_not_null(),
            aster_drive_model::types::EntityType::Folder => share::Column::FolderId.is_not_null(),
        });
    }
    let total = query.clone().count(db).await.map_err(AsterError::from)?;
    if total == 0 {
        return Ok(CursorPage::new(Vec::new(), 0, limit.get(), None));
    }
    if let Some((value, id)) = after {
        query = query.filter(admin_share_cursor_condition(
            &value, id, sort_by, sort_order,
        )?);
    }
    let items = apply_admin_share_sort(query, sort_by, sort_order)
        .limit(limit.overfetch())
        .all(db)
        .await
        .map_err(AsterError::from)?;
    Ok(CursorPage::from_overfetch(items, total, limit, |last| {
        StringIdCursor {
            value: admin_share_cursor_value(last, sort_by),
            id: last.id,
        }
    }))
}

fn admin_share_cursor_value(share: &share::Model, sort_by: AdminShareSortBy) -> String {
    match sort_by {
        AdminShareSortBy::Id => cursor::encode_cursor_value(&share.id),
        AdminShareSortBy::Token => cursor::encode_cursor_value(&share.token),
        AdminShareSortBy::UserId => cursor::encode_cursor_value(&share.user_id),
        AdminShareSortBy::DownloadCount => cursor::encode_cursor_value(&share.download_count),
        AdminShareSortBy::MaxDownloads => cursor::encode_cursor_value(&share.max_downloads),
        AdminShareSortBy::ExpiresAt => cursor::encode_cursor_value(&share.expires_at),
        AdminShareSortBy::CreatedAt => cursor::encode_cursor_value(&share.created_at),
        AdminShareSortBy::UpdatedAt => cursor::encode_cursor_value(&share.updated_at),
    }
}

fn admin_share_cursor_condition(
    value: &str,
    id: i64,
    sort_by: AdminShareSortBy,
    sort_order: SortOrder,
) -> Result<Condition> {
    Ok(match sort_by {
        AdminShareSortBy::Id => {
            let _: i64 = cursor::decode_cursor_value(value, "share")?;
            after_id(share::Column::Id, id, sort_order)
        }
        AdminShareSortBy::Token => after_value(
            share::Column::Token,
            share::Column::Id,
            cursor::decode_cursor_value::<String>(value, "share")?,
            id,
            sort_order,
        ),
        AdminShareSortBy::UserId => after_value(
            share::Column::UserId,
            share::Column::Id,
            cursor::decode_cursor_value::<i64>(value, "share")?,
            id,
            sort_order,
        ),
        AdminShareSortBy::DownloadCount => after_value(
            share::Column::DownloadCount,
            share::Column::Id,
            cursor::decode_cursor_value::<i64>(value, "share")?,
            id,
            sort_order,
        ),
        AdminShareSortBy::MaxDownloads => after_value(
            share::Column::MaxDownloads,
            share::Column::Id,
            cursor::decode_cursor_value::<i64>(value, "share")?,
            id,
            sort_order,
        ),
        AdminShareSortBy::ExpiresAt => after_optional_value(
            share::Column::ExpiresAt,
            share::Column::Id,
            cursor::decode_cursor_value::<Option<chrono::DateTime<Utc>>>(value, "share")?,
            id,
            sort_order,
            NullPlacement::Last,
        ),
        AdminShareSortBy::CreatedAt => after_value(
            share::Column::CreatedAt,
            share::Column::Id,
            cursor::decode_cursor_value::<chrono::DateTime<Utc>>(value, "share")?,
            id,
            sort_order,
        ),
        AdminShareSortBy::UpdatedAt => after_value(
            share::Column::UpdatedAt,
            share::Column::Id,
            cursor::decode_cursor_value::<chrono::DateTime<Utc>>(value, "share")?,
            id,
            sort_order,
        ),
    })
}

fn apply_admin_share_sort(
    query: Select<Share>,
    sort_by: AdminShareSortBy,
    sort_order: SortOrder,
) -> Select<Share> {
    match sort_by {
        AdminShareSortBy::Id => order_by_column(query, share::Column::Id, sort_order),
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
        AdminShareSortBy::ExpiresAt => order_by_column_with_nulls(
            query,
            share::Column::ExpiresAt,
            sort_order,
            NullPlacement::Last,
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
#[expect(
    clippy::disallowed_methods,
    reason = "legacy bulk entity update (`sea_orm::EntityTrait::update_many`) predates the AsterForge KeyOrdered adoption; migrate in the owning flow"
)]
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
#[expect(
    clippy::disallowed_methods,
    reason = "legacy bulk entity delete (`sea_orm::EntityTrait::delete_many`) predates the AsterForge KeyOrdered adoption; migrate in the owning flow"
)]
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
#[expect(
    clippy::disallowed_methods,
    reason = "legacy bulk entity delete (`sea_orm::EntityTrait::delete_many`) predates the AsterForge KeyOrdered adoption; migrate in the owning flow"
)]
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
#[expect(
    clippy::disallowed_methods,
    reason = "legacy bulk entity delete (`sea_orm::EntityTrait::delete_many`) predates the AsterForge KeyOrdered adoption; migrate in the owning flow"
)]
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

/// 原子递增 view_count
#[expect(
    clippy::disallowed_methods,
    reason = "legacy bulk entity update (`sea_orm::EntityTrait::update_many`) predates the AsterForge KeyOrdered adoption; migrate in the owning flow"
)]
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
#[expect(
    clippy::disallowed_methods,
    reason = "legacy bulk entity update (`sea_orm::EntityTrait::update_many`) predates the AsterForge KeyOrdered adoption; migrate in the owning flow"
)]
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
#[expect(
    clippy::disallowed_methods,
    reason = "legacy bulk entity delete (`sea_orm::EntityTrait::delete_many`) predates the AsterForge KeyOrdered adoption; migrate in the owning flow"
)]
pub async fn delete_all_by_user<C: ConnectionTrait>(db: &C, user_id: i64) -> Result<u64> {
    let res = Share::delete_many()
        .filter(share::Column::UserId.eq(user_id))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(res.rows_affected)
}

/// Deletes all shares owned by the team, returning the deleted row count.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy bulk entity delete (`sea_orm::EntityTrait::delete_many`) predates the AsterForge KeyOrdered adoption; migrate in the owning flow"
)]
pub async fn delete_all_by_team<C: ConnectionTrait>(db: &C, team_id: i64) -> Result<u64> {
    let res = Share::delete_many()
        .filter(share::Column::TeamId.eq(team_id))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(res.rows_affected)
}
