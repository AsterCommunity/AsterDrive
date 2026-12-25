//! 仓储模块：`lock_repo`。

use aster_forge_db::lock::LockingSelect;
use chrono::Utc;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, Condition, ConnectionTrait, DatabaseConnection, EntityTrait,
    PaginatorTrait, QueryFilter, QueryOrder, Select, Set, sea_query::Expr,
};

use crate::api::pagination::AdminLockSortBy;
use crate::db::repository::cursor;
use crate::errors::{AsterError, Result};
use aster_drive_model::entities::resource_lock::{self, Entity as ResourceLock};
use aster_drive_model::types::{EntityType, LockDepth, LockMode, LockRootKind};
use aster_forge_api::{CursorPage, PageLimit, SortOrder, StringIdCursor};
use aster_forge_db::sort::{order_by_column, order_by_column_with_id};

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
pub async fn find_paginated(
    db: &DatabaseConnection,
    limit: PageLimit,
    after: Option<(String, i64)>,
    sort_by: AdminLockSortBy,
    sort_order: SortOrder,
) -> Result<CursorPage<resource_lock::Model, StringIdCursor>> {
    let base = apply_admin_lock_sort(ResourceLock::find(), sort_by, sort_order);
    let total = base.clone().count(db).await.map_err(AsterError::from)?;
    let query = apply_admin_lock_cursor(base, sort_by, sort_order, after.as_ref())?;
    let items = query
        .limit(limit.overfetch())
        .all(db)
        .await
        .map_err(AsterError::from)?;
    Ok(CursorPage::from_overfetch(
        items,
        total,
        limit,
        |lock| StringIdCursor {
            value: admin_lock_cursor_value(lock, sort_by),
            id: lock.id,
        },
    ))
}

fn admin_lock_cursor_value(lock: &resource_lock::Model, sort_by: AdminLockSortBy) -> String {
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

fn apply_admin_lock_cursor(
    query: Select<ResourceLock>,
    sort_by: AdminLockSortBy,
    sort_order: SortOrder,
    after: Option<&(String, i64)>,
) -> Result<Select<ResourceLock>> {
    let Some((raw, id)) = after else {
        return Ok(query);
    };
    let id = *id;
    let query = match sort_by {
        AdminLockSortBy::Id => {
            let _: i64 = cursor::decode_cursor_value(raw, "admin lock")?;
            query.filter(cursor::after_id(resource_lock::Column::Id, id, sort_order))
        }
        AdminLockSortBy::LockrootPath => {
            let value = cursor::decode_cursor_value::<Option<String>>(raw, "admin lock")?;
            query.filter(cursor::after_optional_value(
                resource_lock::Column::LockrootPath,
                resource_lock::Column::Id,
                value,
                id,
                sort_order,
            ))
        }
        AdminLockSortBy::RootKind => {
            let value = cursor::decode_cursor_value::<LockRootKind>(raw, "admin lock")?;
            query.filter(cursor::after_value(
                resource_lock::Column::RootKind,
                resource_lock::Column::Id,
                value,
                id,
                sort_order,
            ))
        }
        AdminLockSortBy::HolderUserId => {
            let value = cursor::decode_cursor_value::<Option<i64>>(raw, "admin lock")?;
            query.filter(cursor::after_optional_value(
                resource_lock::Column::HolderUserId,
                resource_lock::Column::Id,
                value,
                id,
                sort_order,
            ))
        }
        AdminLockSortBy::TimeoutAt => {
            let value =
                cursor::decode_cursor_value::<Option<chrono::DateTime<Utc>>>(raw, "admin lock")?;
            query.filter(cursor::after_optional_value(
                resource_lock::Column::TimeoutAt,
                resource_lock::Column::Id,
                value,
                id,
                sort_order,
            ))
        }
        AdminLockSortBy::Mode => {
            let value = cursor::decode_cursor_value::<LockMode>(raw, "admin lock")?;
            query.filter(cursor::after_value(
                resource_lock::Column::Mode,
                resource_lock::Column::Id,
                value,
                id,
                sort_order,
            ))
        }
        AdminLockSortBy::Depth => {
            let value = cursor::decode_cursor_value::<LockDepth>(raw, "admin lock")?;
            query.filter(cursor::after_value(
                resource_lock::Column::Depth,
                resource_lock::Column::Id,
                value,
                id,
                sort_order,
            ))
        }
        AdminLockSortBy::CreatedAt => {
            let value = cursor::decode_cursor_value::<chrono::DateTime<Utc>>(raw, "admin lock")?;
            query.filter(cursor::after_value(
                resource_lock::Column::CreatedAt,
                resource_lock::Column::Id,
                value,
                id,
                sort_order,
            ))
        }
    };
    Ok(query)
}

fn apply_admin_lock_sort(
    query: Select<ResourceLock>,
    sort_by: AdminLockSortBy,
    sort_order: SortOrder,
) -> Select<ResourceLock> {
    match sort_by {
        AdminLockSortBy::Id => order_by_column(query, resource_lock::Column::Id, sort_order),
        AdminLockSortBy::LockrootPath => cursor::order_by_optional_value(
            query,
            resource_lock::Column::LockrootPath,
            sort_order,
            resource_lock::Column::Id,
        ),
        AdminLockSortBy::RootKind => order_by_column_with_id(
            query,
            resource_lock::Column::RootKind,
            sort_order,
            resource_lock::Column::Id,
        ),
        AdminLockSortBy::HolderUserId => cursor::order_by_optional_value(
            query,
            resource_lock::Column::HolderUserId,
            sort_order,
            resource_lock::Column::Id,
        ),
        AdminLockSortBy::TimeoutAt => cursor::order_by_optional_value(
            query,
            resource_lock::Column::TimeoutAt,
            sort_order,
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
pub async fn find_by_token_for_update<C: ConnectionTrait>(
    db: &C,
    token: &str,
) -> Result<Option<resource_lock::Model>> {
    ResourceLock::find()
        .filter(resource_lock::Column::Token.eq(token))
        .one_for_update(db)
        .await
        .map_err(AsterError::from)
}

/// Finds a lock by id with an exclusive row lock for read-modify-write flows.
pub async fn find_by_id_for_update<C: ConnectionTrait>(
    db: &C,
    id: i64,
) -> Result<Option<resource_lock::Model>> {
    ResourceLock::find_by_id(id)
        .one_for_update(db)
        .await
        .map_err(AsterError::from)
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
pub async fn find_all_by_entity_for_update<C: ConnectionTrait>(
    db: &C,
    entity_type: EntityType,
    entity_id: i64,
) -> Result<Vec<resource_lock::Model>> {
    entity_query(entity_type, entity_id)
        .order_by_asc(resource_lock::Column::Id)
        .all_for_update(db)
        .await
        .map_err(AsterError::from)
}

/// Returns at most one active lock for a resource: the first non-expired row
/// after sorting by `id` ascending. Use `find_all_by_entity` when callers need
/// the full lock set.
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
pub async fn delete_by_token<C: ConnectionTrait>(db: &C, token: &str) -> Result<()> {
    ResourceLock::delete_many()
        .filter(resource_lock::Column::Token.eq(token))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(())
}

/// Deletes every lock on the given file or folder root.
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
pub async fn find_all_by_namespace_for_update<C: ConnectionTrait>(
    db: &C,
    namespace_id: i64,
) -> Result<Vec<resource_lock::Model>> {
    ResourceLock::find()
        .filter(resource_lock::Column::NamespaceId.eq(namespace_id))
        .order_by_asc(resource_lock::Column::Id)
        .all_for_update(db)
        .await
        .map_err(AsterError::from)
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
pub async fn delete_all_by_owner<C: ConnectionTrait>(db: &C, owner_id: i64) -> Result<u64> {
    let res = ResourceLock::delete_many()
        .filter(resource_lock::Column::HolderUserId.eq(owner_id))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(res.rows_affected)
}

/// Deletes all locks held by a user within a namespace, returning the deleted row count.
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
