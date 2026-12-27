//! 仓储模块：`lock_repo`。

use aster_forge_db::lock::{Locked, LockingSelect};
use aster_forge_db::transaction::InTransaction;
use chrono::Utc;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, Condition, ConnectionTrait, DatabaseConnection, EntityTrait,
    PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, Select, Set, sea_query::Expr,
};

use crate::api::pagination::AdminLockSortBy;
use crate::db::repository::cursor;
use crate::errors::{AsterError, Result};
use aster_drive_model::entities::resource_lock::{self, Entity as ResourceLock};
use aster_drive_model::types::{EntityType, LockDepth, LockMode, LockRootKind};
use aster_forge_api::{CursorPage, PageLimit, SortOrder, StringIdCursor};
use aster_forge_db::sort::{
    NullPlacement, after_id, after_optional_value, after_value, order_by_column,
    order_by_column_with_id, order_by_column_with_nulls,
};

/// Inserts a new resource lock row.
pub async fn create<C: ConnectionTrait>(
    db: &C,
    model: resource_lock::ActiveModel,
) -> Result<resource_lock::Model> {
    model.insert(db).await.map_err(AsterError::from)
}

/// Lists every resource lock, ordered by id ascending.
pub async fn find_all(db: &DatabaseConnection) -> Result<Vec<resource_lock::Model>> {
    ResourceLock::find()
        .order_by_asc(resource_lock::Column::Id)
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// Returns one admin-sorted keyset page of locks together with the total row count.
pub async fn find_paginated_cursor(
    db: &DatabaseConnection,
    limit: PageLimit,
    after: Option<(String, i64)>,
    sort_by: AdminLockSortBy,
    sort_order: SortOrder,
) -> Result<CursorPage<resource_lock::Model, StringIdCursor>> {
    let base = ResourceLock::find();
    let total = base.clone().count(db).await.map_err(AsterError::from)?;
    if total == 0 {
        return Ok(CursorPage::new(Vec::new(), 0, limit.get(), None));
    }
    let mut query = base;
    if let Some((value, id)) = after {
        query = query.filter(lock_cursor_condition(&value, id, sort_by, sort_order)?);
    }
    let items = apply_admin_lock_sort(query, sort_by, sort_order)
        .limit(limit.overfetch())
        .all(db)
        .await
        .map_err(AsterError::from)?;
    Ok(CursorPage::from_overfetch(items, total, limit, |last| {
        StringIdCursor {
            value: lock_cursor_value(last, sort_by),
            id: last.id,
        }
    }))
}

fn lock_cursor_value(lock: &resource_lock::Model, sort_by: AdminLockSortBy) -> String {
    match sort_by {
        AdminLockSortBy::Id => cursor::encode_cursor_value(&lock.id),
        AdminLockSortBy::LockrootPath => cursor::encode_cursor_value(&lock.lockroot_path),
        AdminLockSortBy::RootKind => cursor::encode_cursor_value(&lock.root_kind),
        AdminLockSortBy::HolderUserId => cursor::encode_cursor_value(&lock.holder_user_id),
        AdminLockSortBy::TimeoutAt => cursor::encode_cursor_value(&lock.timeout_at),
        AdminLockSortBy::Mode => cursor::encode_cursor_value(&lock.mode),
        AdminLockSortBy::Depth => cursor::encode_cursor_value(&lock.depth),
        AdminLockSortBy::CreatedAt => cursor::encode_cursor_value(&lock.created_at),
    }
}

fn lock_cursor_condition(
    value: &str,
    id: i64,
    sort_by: AdminLockSortBy,
    sort_order: SortOrder,
) -> Result<Condition> {
    Ok(match sort_by {
        AdminLockSortBy::Id => {
            let _: i64 = cursor::decode_cursor_value(value, "lock")?;
            after_id(resource_lock::Column::Id, id, sort_order)
        }
        AdminLockSortBy::LockrootPath => after_optional_value(
            resource_lock::Column::LockrootPath,
            resource_lock::Column::Id,
            cursor::decode_cursor_value::<Option<String>>(value, "lock")?,
            id,
            sort_order,
            NullPlacement::Last,
        ),
        AdminLockSortBy::RootKind => after_value(
            resource_lock::Column::RootKind,
            resource_lock::Column::Id,
            cursor::decode_cursor_value::<LockRootKind>(value, "lock")?,
            id,
            sort_order,
        ),
        AdminLockSortBy::HolderUserId => after_optional_value(
            resource_lock::Column::HolderUserId,
            resource_lock::Column::Id,
            cursor::decode_cursor_value::<Option<i64>>(value, "lock")?,
            id,
            sort_order,
            NullPlacement::Last,
        ),
        AdminLockSortBy::TimeoutAt => after_optional_value(
            resource_lock::Column::TimeoutAt,
            resource_lock::Column::Id,
            cursor::decode_cursor_value::<Option<chrono::DateTime<chrono::Utc>>>(value, "lock")?,
            id,
            sort_order,
            NullPlacement::Last,
        ),
        AdminLockSortBy::Mode => after_value(
            resource_lock::Column::Mode,
            resource_lock::Column::Id,
            cursor::decode_cursor_value::<LockMode>(value, "lock")?,
            id,
            sort_order,
        ),
        AdminLockSortBy::Depth => after_value(
            resource_lock::Column::Depth,
            resource_lock::Column::Id,
            cursor::decode_cursor_value::<LockDepth>(value, "lock")?,
            id,
            sort_order,
        ),
        AdminLockSortBy::CreatedAt => after_value(
            resource_lock::Column::CreatedAt,
            resource_lock::Column::Id,
            cursor::decode_cursor_value::<chrono::DateTime<chrono::Utc>>(value, "lock")?,
            id,
            sort_order,
        ),
    })
}

fn apply_admin_lock_sort(
    query: Select<ResourceLock>,
    sort_by: AdminLockSortBy,
    sort_order: SortOrder,
) -> Select<ResourceLock> {
    match sort_by {
        AdminLockSortBy::Id => order_by_column(query, resource_lock::Column::Id, sort_order),
        AdminLockSortBy::LockrootPath => order_by_column_with_nulls(
            query,
            resource_lock::Column::LockrootPath,
            sort_order,
            NullPlacement::Last,
            resource_lock::Column::Id,
        ),
        AdminLockSortBy::RootKind => order_by_column_with_id(
            query,
            resource_lock::Column::RootKind,
            sort_order,
            resource_lock::Column::Id,
        ),
        AdminLockSortBy::HolderUserId => order_by_column_with_nulls(
            query,
            resource_lock::Column::HolderUserId,
            sort_order,
            NullPlacement::Last,
            resource_lock::Column::Id,
        ),
        AdminLockSortBy::TimeoutAt => order_by_column_with_nulls(
            query,
            resource_lock::Column::TimeoutAt,
            sort_order,
            NullPlacement::Last,
            resource_lock::Column::Id,
        ),
        AdminLockSortBy::Mode => order_by_column_with_id(
            query,
            resource_lock::Column::Mode,
            sort_order,
            resource_lock::Column::Id,
        ),
        AdminLockSortBy::Depth => order_by_column_with_id(
            query,
            resource_lock::Column::Depth,
            sort_order,
            resource_lock::Column::Id,
        ),
        AdminLockSortBy::CreatedAt => order_by_column_with_id(
            query,
            resource_lock::Column::CreatedAt,
            sort_order,
            resource_lock::Column::Id,
        ),
    }
}

/// Finds a lock row by primary key.
pub async fn find_by_id<C: ConnectionTrait>(
    db: &C,
    id: i64,
) -> Result<Option<resource_lock::Model>> {
    ResourceLock::find_by_id(id)
        .one(db)
        .await
        .map_err(AsterError::from)
}

/// Finds a lock row by its opaque lock token.
pub async fn find_by_token<C: ConnectionTrait>(
    db: &C,
    token: &str,
) -> Result<Option<resource_lock::Model>> {
    ResourceLock::find()
        .filter(resource_lock::Column::Token.eq(token))
        .one(db)
        .await
        .map_err(AsterError::from)
}

/// Finds a lock by token with an exclusive row lock for read-modify-write flows.
pub async fn find_by_token_for_update<C: InTransaction>(
    db: &C,
    token: &str,
) -> Result<Option<resource_lock::Model>> {
    Ok(ResourceLock::find()
        .filter(resource_lock::Column::Token.eq(token))
        .one_for_update(db)
        .await
        .map_err(AsterError::from)?
        .into_option()
        .map(Locked::into_row))
}

/// Finds a lock by id with an exclusive row lock for read-modify-write flows.
pub async fn find_by_id_for_update<C: InTransaction>(
    db: &C,
    id: i64,
) -> Result<Option<resource_lock::Model>> {
    Ok(ResourceLock::find_by_id(id)
        .one_for_update(db)
        .await
        .map_err(AsterError::from)?
        .into_option()
        .map(Locked::into_row))
}

/// 查询单个资源的第一把锁。
///
/// WebDAV shared lock 允许同一资源存在多把锁；新代码需要完整判断锁集合时，
/// 应优先使用 `find_all_by_entity` / `find_active_by_entity`。
pub async fn find_by_entity<C: ConnectionTrait>(
    db: &C,
    entity_type: EntityType,
    entity_id: i64,
) -> Result<Option<resource_lock::Model>> {
    entity_query(entity_type, entity_id)
        .order_by_asc(resource_lock::Column::Id)
        .one(db)
        .await
        .map_err(AsterError::from)
}

/// Lists every lock on a resource root, ordered by id ascending.
pub async fn find_all_by_entity<C: ConnectionTrait>(
    db: &C,
    entity_type: EntityType,
    entity_id: i64,
) -> Result<Vec<resource_lock::Model>> {
    entity_query(entity_type, entity_id)
        .order_by_asc(resource_lock::Column::Id)
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// Lists every lock on a resource root with an exclusive row lock for consistent
/// multi-lock updates.
pub async fn find_all_by_entity_for_update<C: InTransaction>(
    db: &C,
    entity_type: EntityType,
    entity_id: i64,
) -> Result<Vec<resource_lock::Model>> {
    Ok(entity_query(entity_type, entity_id)
        .order_by_asc(resource_lock::Column::Id)
        .all_for_update(db)
        .await
        .map_err(AsterError::from)?
        .into_iter()
        .map(Locked::into_row)
        .collect())
}

/// Returns at most one active lock for a resource: the first non-expired row
/// after sorting by `id` ascending. Use `find_all_by_entity` when callers need
/// the full lock set.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
pub async fn find_active_by_entity<C: ConnectionTrait>(
    db: &C,
    entity_type: EntityType,
    entity_id: i64,
) -> Result<Option<resource_lock::Model>> {
    let now = Utc::now();
    Ok(find_all_by_entity(db, entity_type, entity_id)
        .await?
        .into_iter()
        .find(|lock| lock.timeout_at.is_none_or(|timeout_at| timeout_at > now)))
}

/// 路径前缀查询（WebDAV deep lock 用）
pub async fn find_by_path_prefix<C: ConnectionTrait>(
    db: &C,
    prefix: &str,
) -> Result<Vec<resource_lock::Model>> {
    ResourceLock::find()
        .filter(resource_lock::Column::LockrootPath.starts_with(prefix))
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// Lists locks whose lockroot path starts with the given prefix within a namespace.
pub async fn find_by_path_prefix_in_namespace<C: ConnectionTrait>(
    db: &C,
    namespace_id: i64,
    prefix: &str,
) -> Result<Vec<resource_lock::Model>> {
    ResourceLock::find()
        .filter(resource_lock::Column::NamespaceId.eq(namespace_id))
        .filter(resource_lock::Column::LockrootPath.starts_with(prefix))
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// Lists locks whose lockroot path matches exactly, ordered by id ascending.
pub async fn find_by_path<C: ConnectionTrait>(
    db: &C,
    path: &str,
) -> Result<Vec<resource_lock::Model>> {
    ResourceLock::find()
        .filter(resource_lock::Column::LockrootPath.eq(path))
        .order_by_asc(resource_lock::Column::Id)
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// Repoints the root entity of every lock on a path, returning the updated row count.
///
/// The root kind and root id columns are derived from the given entity type.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy bulk entity update (`sea_orm::EntityTrait::update_many`) predates the AsterForge KeyOrdered adoption; migrate in the owning flow"
)]
pub async fn rebind_path<C: ConnectionTrait>(
    db: &C,
    path: &str,
    entity_type: EntityType,
    entity_id: i64,
) -> Result<u64> {
    let (root_kind, folder_id, file_id) = match entity_type {
        EntityType::File => (LockRootKind::File, None, Some(entity_id)),
        EntityType::Folder => (LockRootKind::Folder, Some(entity_id), None),
    };
    let result = ResourceLock::update_many()
        .col_expr(resource_lock::Column::RootKind, Expr::value(root_kind))
        .col_expr(resource_lock::Column::RootFolderId, Expr::value(folder_id))
        .col_expr(resource_lock::Column::RootFileId, Expr::value(file_id))
        .filter(resource_lock::Column::LockrootPath.eq(path))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(result.rows_affected)
}

/// Repoints the root entity of every lock on a namespace-scoped path, returning the
/// updated row count.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy bulk entity update (`sea_orm::EntityTrait::update_many`) predates the AsterForge KeyOrdered adoption; migrate in the owning flow"
)]
pub async fn rebind_path_in_namespace<C: ConnectionTrait>(
    db: &C,
    namespace_id: i64,
    path: &str,
    entity_type: EntityType,
    entity_id: i64,
) -> Result<u64> {
    let (root_kind, folder_id, file_id) = match entity_type {
        EntityType::File => (LockRootKind::File, None, Some(entity_id)),
        EntityType::Folder => (LockRootKind::Folder, Some(entity_id), None),
    };
    let result = ResourceLock::update_many()
        .col_expr(resource_lock::Column::RootKind, Expr::value(root_kind))
        .col_expr(resource_lock::Column::RootFolderId, Expr::value(folder_id))
        .col_expr(resource_lock::Column::RootFileId, Expr::value(file_id))
        .filter(resource_lock::Column::NamespaceId.eq(namespace_id))
        .filter(resource_lock::Column::LockrootPath.eq(path))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(result.rows_affected)
}

/// 祖先路径查询（WebDAV check 用）
pub async fn find_ancestors<C: ConnectionTrait>(
    db: &C,
    paths: &[String],
) -> Result<Vec<resource_lock::Model>> {
    if paths.is_empty() {
        return Ok(vec![]);
    }
    ResourceLock::find()
        .filter(resource_lock::Column::LockrootPath.is_in(paths.iter().map(|s| s.as_str())))
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// Lists locks whose lockroot path matches any of the given ancestor paths within a
/// namespace; used by WebDAV existence checks.
pub async fn find_ancestors_in_namespace<C: ConnectionTrait>(
    db: &C,
    namespace_id: i64,
    paths: &[String],
) -> Result<Vec<resource_lock::Model>> {
    if paths.is_empty() {
        return Ok(vec![]);
    }
    ResourceLock::find()
        .filter(resource_lock::Column::NamespaceId.eq(namespace_id))
        .filter(resource_lock::Column::LockrootPath.is_in(paths.iter().map(|s| s.as_str())))
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// Deletes a lock row by primary key.
pub async fn delete_by_id<C: ConnectionTrait>(db: &C, id: i64) -> Result<()> {
    ResourceLock::delete_by_id(id)
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(())
}

/// Deletes every lock row carrying the given token.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy bulk entity delete (`sea_orm::EntityTrait::delete_many`) predates the AsterForge KeyOrdered adoption; migrate in the owning flow"
)]
pub async fn delete_by_token<C: ConnectionTrait>(db: &C, token: &str) -> Result<()> {
    ResourceLock::delete_many()
        .filter(resource_lock::Column::Token.eq(token))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(())
}

/// Deletes every lock on the given file or folder root.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy bulk entity delete (`sea_orm::EntityTrait::delete_many`) predates the AsterForge KeyOrdered adoption; migrate in the owning flow"
)]
pub async fn delete_by_entity<C: ConnectionTrait>(
    db: &C,
    entity_type: EntityType,
    entity_id: i64,
) -> Result<()> {
    ResourceLock::delete_many()
        .filter(entity_condition(entity_type, entity_id))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(())
}

/// Deletes locks on the given root held by a specific user.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy bulk entity delete (`sea_orm::EntityTrait::delete_many`) predates the AsterForge KeyOrdered adoption; migrate in the owning flow"
)]
pub async fn delete_by_entity_and_owner<C: ConnectionTrait>(
    db: &C,
    entity_type: EntityType,
    entity_id: i64,
    owner_id: i64,
) -> Result<()> {
    ResourceLock::delete_many()
        .filter(entity_condition(entity_type, entity_id))
        .filter(resource_lock::Column::HolderUserId.eq(owner_id))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(())
}

/// Deletes timed locks on a root that expired at or before the cutoff, returning the
/// deleted row count.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy bulk entity delete (`sea_orm::EntityTrait::delete_many`) predates the AsterForge KeyOrdered adoption; migrate in the owning flow"
)]
pub async fn delete_expired_by_entity_before<C: ConnectionTrait>(
    db: &C,
    entity_type: EntityType,
    entity_id: i64,
    cutoff: chrono::DateTime<Utc>,
) -> Result<u64> {
    let res = ResourceLock::delete_many()
        .filter(entity_condition(entity_type, entity_id))
        .filter(resource_lock::Column::TimeoutAt.is_not_null())
        .filter(resource_lock::Column::TimeoutAt.lte(cutoff))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(res.rows_affected)
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy bulk entity delete (`sea_orm::EntityTrait::delete_many`) predates the AsterForge KeyOrdered adoption; migrate in the owning flow"
)]
pub(crate) async fn delete_expired_entity_in_namespace_before<C: ConnectionTrait>(
    db: &C,
    namespace_id: i64,
    entity_type: EntityType,
    entity_id: i64,
    cutoff: chrono::DateTime<Utc>,
) -> Result<u64> {
    let result = ResourceLock::delete_many()
        .filter(resource_lock::Column::NamespaceId.eq(namespace_id))
        .filter(entity_condition(entity_type, entity_id))
        .filter(resource_lock::Column::TimeoutAt.is_not_null())
        .filter(resource_lock::Column::TimeoutAt.lte(cutoff))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(result.rows_affected)
}

/// 删除路径前缀匹配的所有锁
#[expect(
    clippy::disallowed_methods,
    reason = "legacy bulk entity delete (`sea_orm::EntityTrait::delete_many`) predates the AsterForge KeyOrdered adoption; migrate in the owning flow"
)]
pub async fn delete_by_path_prefix<C: ConnectionTrait>(db: &C, prefix: &str) -> Result<u64> {
    let res = ResourceLock::delete_many()
        .filter(resource_lock::Column::LockrootPath.starts_with(prefix))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(res.rows_affected)
}

/// Lists timed locks that expired at or before the cutoff.
pub async fn find_expired_before<C: ConnectionTrait>(
    db: &C,
    cutoff: chrono::DateTime<Utc>,
) -> Result<Vec<resource_lock::Model>> {
    ResourceLock::find()
        .filter(resource_lock::Column::TimeoutAt.is_not_null())
        .filter(resource_lock::Column::TimeoutAt.lte(cutoff))
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// Deletes timed locks that expired at or before the cutoff, returning the deleted row count.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy bulk entity delete (`sea_orm::EntityTrait::delete_many`) predates the AsterForge KeyOrdered adoption; migrate in the owning flow"
)]
pub async fn delete_expired_before<C: ConnectionTrait>(
    db: &C,
    cutoff: chrono::DateTime<Utc>,
) -> Result<u64> {
    let res = ResourceLock::delete_many()
        .filter(resource_lock::Column::TimeoutAt.is_not_null())
        .filter(resource_lock::Column::TimeoutAt.lte(cutoff))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(res.rows_affected)
}

/// Deletes timed locks in a namespace that expired at or before the cutoff, returning the
/// deleted row count.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy bulk entity delete (`sea_orm::EntityTrait::delete_many`) predates the AsterForge KeyOrdered adoption; migrate in the owning flow"
)]
pub async fn delete_expired_by_namespace_before<C: ConnectionTrait>(
    db: &C,
    namespace_id: i64,
    cutoff: chrono::DateTime<Utc>,
) -> Result<u64> {
    let result = ResourceLock::delete_many()
        .filter(resource_lock::Column::NamespaceId.eq(namespace_id))
        .filter(resource_lock::Column::TimeoutAt.is_not_null())
        .filter(resource_lock::Column::TimeoutAt.lte(cutoff))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(result.rows_affected)
}

/// Lists every lock in a namespace with an exclusive row lock, ordered by id ascending.
pub async fn find_all_by_namespace_for_update<C: InTransaction>(
    db: &C,
    namespace_id: i64,
) -> Result<Vec<resource_lock::Model>> {
    Ok(ResourceLock::find()
        .filter(resource_lock::Column::NamespaceId.eq(namespace_id))
        .order_by_asc(resource_lock::Column::Id)
        .all_for_update(db)
        .await
        .map_err(AsterError::from)?
        .into_iter()
        .map(Locked::into_row)
        .collect())
}

/// Lists every lock in a namespace, ordered by id ascending.
pub async fn find_all_by_namespace<C: ConnectionTrait>(
    db: &C,
    namespace_id: i64,
) -> Result<Vec<resource_lock::Model>> {
    ResourceLock::find()
        .filter(resource_lock::Column::NamespaceId.eq(namespace_id))
        .order_by_asc(resource_lock::Column::Id)
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// Sets a lock's timeout, returning the updated row or `None` when the token is unknown.
pub async fn refresh<C: ConnectionTrait>(
    db: &C,
    token: &str,
    new_timeout_at: Option<chrono::DateTime<Utc>>,
) -> Result<Option<resource_lock::Model>> {
    let lock = find_by_token(db, token).await?;
    match lock {
        Some(l) => {
            let mut active: resource_lock::ActiveModel = l.into();
            active.timeout_at = Set(new_timeout_at);
            let updated = active.update(db).await.map_err(AsterError::from)?;
            Ok(Some(updated))
        }
        None => Ok(None),
    }
}

/// 查询用户持有的所有资源锁
pub async fn find_by_owner<C: ConnectionTrait>(
    db: &C,
    owner_id: i64,
) -> Result<Vec<resource_lock::Model>> {
    ResourceLock::find()
        .filter(resource_lock::Column::HolderUserId.eq(owner_id))
        .all(db)
        .await
        .map_err(AsterError::from)
}

fn entity_query(entity_type: EntityType, entity_id: i64) -> Select<ResourceLock> {
    ResourceLock::find()
        .filter(entity_condition(entity_type, entity_id))
        .order_by_asc(resource_lock::Column::Id)
}

fn entity_condition(entity_type: EntityType, entity_id: i64) -> Condition {
    match entity_type {
        EntityType::File => Condition::all()
            .add(resource_lock::Column::RootKind.eq(LockRootKind::File))
            .add(resource_lock::Column::RootFileId.eq(entity_id)),
        EntityType::Folder => Condition::all()
            .add(resource_lock::Column::RootKind.eq(LockRootKind::Folder))
            .add(resource_lock::Column::RootFolderId.eq(entity_id)),
    }
}

/// Count active locks owned by a user.
///
/// `timeout_at = NULL` is treated as active for compatibility with legacy or
/// non-WebDAV lock rows.
pub async fn count_active_by_owner<C: ConnectionTrait>(
    db: &C,
    owner_id: i64,
    now: chrono::DateTime<Utc>,
) -> Result<u64> {
    ResourceLock::find()
        .filter(resource_lock::Column::HolderUserId.eq(owner_id))
        .filter(
            Condition::any()
                .add(resource_lock::Column::TimeoutAt.is_null())
                .add(resource_lock::Column::TimeoutAt.gt(now)),
        )
        .count(db)
        .await
        .map_err(AsterError::from)
}

/// 批量删除用户持有的所有资源锁
#[expect(
    clippy::disallowed_methods,
    reason = "legacy bulk entity delete (`sea_orm::EntityTrait::delete_many`) predates the AsterForge KeyOrdered adoption; migrate in the owning flow"
)]
pub async fn delete_all_by_owner<C: ConnectionTrait>(db: &C, owner_id: i64) -> Result<u64> {
    let res = ResourceLock::delete_many()
        .filter(resource_lock::Column::HolderUserId.eq(owner_id))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(res.rows_affected)
}

/// Deletes all locks held by a user within a namespace, returning the deleted row count.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy bulk entity delete (`sea_orm::EntityTrait::delete_many`) predates the AsterForge KeyOrdered adoption; migrate in the owning flow"
)]
pub async fn delete_by_owner_in_namespace<C: ConnectionTrait>(
    db: &C,
    namespace_id: i64,
    owner_id: i64,
) -> Result<u64> {
    let res = ResourceLock::delete_many()
        .filter(resource_lock::Column::NamespaceId.eq(namespace_id))
        .filter(resource_lock::Column::HolderUserId.eq(owner_id))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(res.rows_affected)
}
