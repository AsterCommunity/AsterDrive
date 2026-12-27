//! `folder_repo` 仓储子模块：`query`。

use aster_forge_db::lock::{Locked, LockingSelect};
use aster_forge_db::transaction::InTransaction;
use aster_forge_validation::name_key::FoldedName;

use sea_orm::{
    ColumnTrait, ConnectionTrait, EntityTrait, PaginatorTrait, QueryFilter, QueryOrder, QuerySelect,
};

use crate::api::pagination::SortBy;
use crate::errors::{AsterError, Result};
use aster_drive_model::entities::folder::{self, Entity as Folder};
use aster_forge_api::SortOrder;
use aster_forge_db::sort::after_value;
use chrono::{DateTime, Utc};

use super::common::{FolderScope, active_scope_condition, apply_parent_condition, scope_condition};

/// 以排他行锁按 id 读取文件夹：PostgreSQL/MySQL 走 `SELECT ... FOR UPDATE`；SQLite 无
/// 行级锁，依赖单写连接的连接池配置，直接普通读。不存在时报 folder-not-found。
pub async fn lock_by_id<C: InTransaction>(db: &C, id: i64) -> Result<folder::Model> {
    Folder::find_by_id(id)
        .one_for_update(db)
        .await
        .map_err(AsterError::from)?
        .into_option()
        .map(Locked::into_row)
        .ok_or_else(|| AsterError::folder_not_found(format!("folder #{id}")))
}

/// 按 id 查文件夹（含已删除），不存在时报 folder-not-found。
pub async fn find_by_id<C: ConnectionTrait>(db: &C, id: i64) -> Result<folder::Model> {
    Folder::find_by_id(id)
        .one(db)
        .await
        .map_err(AsterError::from)?
        .ok_or_else(|| AsterError::record_not_found(format!("folder #{id}")))
}

/// 按 id 批量查文件夹（含已删除），只返回实际存在的行，顺序不保证。
pub async fn find_by_ids<C: ConnectionTrait>(db: &C, ids: &[i64]) -> Result<Vec<folder::Model>> {
    if ids.is_empty() {
        return Ok(vec![]);
    }
    Folder::find()
        .filter(folder::Column::Id.is_in(ids.iter().copied()))
        .all(db)
        .await
        .map_err(AsterError::from)
}

async fn find_by_ids_in_scope<C: ConnectionTrait>(
    db: &C,
    scope: FolderScope,
    ids: &[i64],
) -> Result<Vec<folder::Model>> {
    if ids.is_empty() {
        return Ok(vec![]);
    }
    Folder::find()
        .filter(scope_condition(scope))
        .filter(folder::Column::Id.is_in(ids.iter().copied()))
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// 个人空间版本：在属主范围内（`owner_user_id` 且 `team_id IS NULL`）批量按 id 查文件夹
/// （含已删除），越权的 id 静默跳过。
pub async fn find_by_ids_in_personal_scope<C: ConnectionTrait>(
    db: &C,
    user_id: i64,
    ids: &[i64],
) -> Result<Vec<folder::Model>> {
    find_by_ids_in_scope(db, FolderScope::Personal { user_id }, ids).await
}

/// 团队空间版本：在 `team_id` 范围内批量按 id 查文件夹（含已删除），越权的 id 静默跳过。
pub async fn find_by_ids_in_team_scope<C: ConnectionTrait>(
    db: &C,
    team_id: i64,
    ids: &[i64],
) -> Result<Vec<folder::Model>> {
    find_by_ids_in_scope(db, FolderScope::Team { team_id }, ids).await
}

async fn find_children_in_scope<C: ConnectionTrait>(
    db: &C,
    scope: FolderScope,
    parent_id: Option<i64>,
) -> Result<Vec<folder::Model>> {
    Folder::find()
        .filter(apply_parent_condition(
            active_scope_condition(scope),
            parent_id,
        ))
        .order_by_asc(folder::Column::Name)
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// 查询子文件夹（排除已删除）
pub async fn find_children<C: ConnectionTrait>(
    db: &C,
    user_id: i64,
    parent_id: Option<i64>,
) -> Result<Vec<folder::Model>> {
    find_children_in_scope(db, FolderScope::Personal { user_id }, parent_id).await
}

/// 团队空间版本的 [`find_children`]。
pub async fn find_team_children<C: ConnectionTrait>(
    db: &C,
    team_id: i64,
    parent_id: Option<i64>,
) -> Result<Vec<folder::Model>> {
    find_children_in_scope(db, FolderScope::Team { team_id }, parent_id).await
}

/// WebDAV directory enumeration keyset page ordered by immutable folder id.
async fn find_children_after_id_in_scope<C: ConnectionTrait>(
    db: &C,
    scope: FolderScope,
    parent_id: Option<i64>,
    after_id: Option<i64>,
    limit: u64,
) -> Result<Vec<folder::Model>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let mut query = Folder::find().filter(apply_parent_condition(
        active_scope_condition(scope),
        parent_id,
    ));
    if let Some(after_id) = after_id {
        query = query.filter(folder::Column::Id.gt(after_id));
    }
    query
        .order_by_asc(folder::Column::Id)
        .limit(limit)
        .all(db)
        .await
        .map_err(AsterError::from)
}

pub(crate) async fn find_child_ids_after_id_in_scope<C: ConnectionTrait>(
    db: &C,
    scope: FolderScope,
    parent_id: i64,
    after_id: Option<i64>,
    include_deleted: bool,
    limit: u64,
) -> Result<Vec<i64>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let mut query = Folder::find()
        .select_only()
        .column(folder::Column::Id)
        .filter(if include_deleted {
            scope_condition(scope)
        } else {
            active_scope_condition(scope)
        })
        .filter(folder::Column::ParentId.eq(parent_id));
    if let Some(after_id) = after_id {
        query = query.filter(folder::Column::Id.gt(after_id));
    }
    query
        .order_by_asc(folder::Column::Id)
        .limit(limit)
        .into_tuple::<i64>()
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// 个人空间目录枚举的 keyset 分页：按不可变的文件夹 id 升序返回 `after_id` 之后的最多
/// `limit` 条（排除已删除）。
pub async fn find_children_after_id<C: ConnectionTrait>(
    db: &C,
    user_id: i64,
    parent_id: Option<i64>,
    after_id: Option<i64>,
    limit: u64,
) -> Result<Vec<folder::Model>> {
    find_children_after_id_in_scope(
        db,
        FolderScope::Personal { user_id },
        parent_id,
        after_id,
        limit,
    )
    .await
}

/// 团队空间版本的 [`find_children_after_id`]。
pub async fn find_team_children_after_id<C: ConnectionTrait>(
    db: &C,
    team_id: i64,
    parent_id: Option<i64>,
    after_id: Option<i64>,
    limit: u64,
) -> Result<Vec<folder::Model>> {
    find_children_after_id_in_scope(
        db,
        FolderScope::Team { team_id },
        parent_id,
        after_id,
        limit,
    )
    .await
}

/// 批量查询多个父文件夹下的未删除子文件夹
async fn find_children_in_parents_in_scope<C: ConnectionTrait>(
    db: &C,
    scope: FolderScope,
    parent_ids: &[i64],
) -> Result<Vec<folder::Model>> {
    if parent_ids.is_empty() {
        return Ok(vec![]);
    }
    Folder::find()
        .filter(active_scope_condition(scope))
        .filter(folder::Column::ParentId.is_in(parent_ids.iter().copied()))
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// 个人空间：批量查询多个父文件夹下的未删除子文件夹。
pub async fn find_children_in_parents<C: ConnectionTrait>(
    db: &C,
    user_id: i64,
    parent_ids: &[i64],
) -> Result<Vec<folder::Model>> {
    find_children_in_parents_in_scope(db, FolderScope::Personal { user_id }, parent_ids).await
}

/// 团队空间版本的 [`find_children_in_parents`]。
pub async fn find_team_children_in_parents<C: ConnectionTrait>(
    db: &C,
    team_id: i64,
    parent_ids: &[i64],
) -> Result<Vec<folder::Model>> {
    find_children_in_parents_in_scope(db, FolderScope::Team { team_id }, parent_ids).await
}

/// 详情占用统计专用的轻量子目录查询。
///
/// 只返回子目录 id；调用方按当前 BFS 层分批调用，避免为了统计占用空间加载完整
/// folder 记录或累计整棵树的目录模型。
pub(crate) async fn find_child_ids_in_parents<C: ConnectionTrait>(
    db: &C,
    scope: FolderScope,
    parent_ids: &[i64],
    include_deleted: bool,
    limit: Option<u64>,
) -> Result<Vec<i64>> {
    if parent_ids.is_empty() {
        return Ok(vec![]);
    }
    let mut query = Folder::find()
        .select_only()
        .column(folder::Column::Id)
        .filter(scope_condition(scope))
        .filter(folder::Column::ParentId.is_in(parent_ids.iter().copied()));
    if !include_deleted {
        query = query.filter(folder::Column::DeletedAt.is_null());
    }
    // Apply the caller's remaining budget in SQL, before materializing rows.
    if let Some(limit) = limit {
        query = query.limit(limit);
    }
    query
        .into_tuple::<i64>()
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// 查询子文件夹的 keyset 分页参数（默认只查未删除）：按 `sort_by`/`sort_order`
/// 排序、文件夹 id 作稳定次级排序。
pub(crate) struct FolderChildrenQuery {
    pub parent_id: Option<i64>,
    pub limit: u64,
    pub after: Option<(String, i64)>,
    pub sort_by: SortBy,
    pub sort_order: SortOrder,
    pub deleted: bool,
}

fn parse_folder_cursor_time(value: &str) -> Result<DateTime<Utc>> {
    value.parse::<DateTime<Utc>>().map_err(|_| {
        AsterError::validation_error("invalid folder cursor value for timestamp order")
    })
}

pub(crate) async fn find_children_paginated_in_scope<C: ConnectionTrait>(
    db: &C,
    scope: FolderScope,
    query: FolderChildrenQuery,
) -> Result<(Vec<folder::Model>, u64)> {
    let FolderChildrenQuery {
        parent_id,
        limit,
        after,
        sort_by,
        sort_order,
        deleted,
    } = query;
    let base = Folder::find().filter(apply_parent_condition(
        scope_condition(scope).add(if deleted {
            folder::Column::DeletedAt.is_not_null()
        } else {
            folder::Column::DeletedAt.is_null()
        }),
        parent_id,
    ));

    let total = base.clone().count(db).await.map_err(AsterError::from)?;
    if total == 0 || limit == 0 {
        return Ok((vec![], total));
    }

    let is_asc = sort_order == SortOrder::Asc;
    let order = |q: sea_orm::Select<Folder>, column: folder::Column| {
        if is_asc {
            q.order_by_asc(column).order_by_asc(folder::Column::Id)
        } else {
            q.order_by_desc(column).order_by_desc(folder::Column::Id)
        }
    };
    let items = match sort_by {
        SortBy::CreatedAt => {
            let mut q = base;
            if let Some((value, id)) = after {
                let value = parse_folder_cursor_time(&value)?;
                q = q.filter(after_value(
                    folder::Column::CreatedAt,
                    folder::Column::Id,
                    value,
                    id,
                    sort_order,
                ));
            }
            order(q, folder::Column::CreatedAt)
        }
        SortBy::UpdatedAt => {
            let mut q = base;
            if let Some((value, id)) = after {
                let value = parse_folder_cursor_time(&value)?;
                q = q.filter(after_value(
                    folder::Column::UpdatedAt,
                    folder::Column::Id,
                    value,
                    id,
                    sort_order,
                ));
            }
            order(q, folder::Column::UpdatedAt)
        }
        SortBy::Name | SortBy::Size | SortBy::Type => {
            let mut q = base;
            if let Some((value, id)) = after {
                q = q.filter(after_value(
                    folder::Column::Name,
                    folder::Column::Id,
                    value,
                    id,
                    sort_order,
                ));
            }
            order(q, folder::Column::Name)
        }
    }
    .limit(limit)
    .all(db)
    .await
    .map_err(AsterError::from)?;

    Ok((items, total))
}

/// 个人空间子文件夹分页（keyset cursor，默认只查未删除）：按 `sort_by`/`sort_order`
/// 排序、文件夹 id 作稳定次级排序；返回当前页和匹配总数。
pub async fn find_children_paginated<C: ConnectionTrait>(
    db: &C,
    user_id: i64,
    parent_id: Option<i64>,
    limit: u64,
    after: Option<(String, i64)>,
    sort_by: SortBy,
    sort_order: SortOrder,
) -> Result<(Vec<folder::Model>, u64)> {
    find_children_paginated_in_scope(
        db,
        FolderScope::Personal { user_id },
        FolderChildrenQuery {
            parent_id,
            limit,
            after,
            sort_by,
            sort_order,
            deleted: false,
        },
    )
    .await
}

/// 团队空间版本的 [`find_children_paginated`]。
pub async fn find_team_children_paginated<C: ConnectionTrait>(
    db: &C,
    team_id: i64,
    parent_id: Option<i64>,
    limit: u64,
    after: Option<(String, i64)>,
    sort_by: SortBy,
    sort_order: SortOrder,
) -> Result<(Vec<folder::Model>, u64)> {
    find_children_paginated_in_scope(
        db,
        FolderScope::Team { team_id },
        FolderChildrenQuery {
            parent_id,
            limit,
            after,
            sort_by,
            sort_order,
            deleted: false,
        },
    )
    .await
}

/// 按名称查文件夹（排除已删除）：以 Forge name key 匹配，并确认折叠后的名称一致。
async fn find_by_name_in_parent_in_scope<C: ConnectionTrait>(
    db: &C,
    scope: FolderScope,
    parent_id: Option<i64>,
    name: &str,
) -> Result<Option<folder::Model>> {
    let wanted = FoldedName::new(name);
    let found = Folder::find()
        .filter(apply_parent_condition(
            active_scope_condition(scope),
            parent_id,
        ))
        .filter(folder::Column::NameKey.eq(wanted.key()))
        .one(db)
        .await
        .map_err(AsterError::from)?;
    Ok(found.filter(|folder| wanted.matches(&folder.name)))
}

async fn lock_by_name_in_parent_in_scope<C: InTransaction>(
    db: &C,
    scope: FolderScope,
    parent_id: Option<i64>,
    name: &str,
) -> Result<Option<folder::Model>> {
    let wanted = FoldedName::new(name);
    Ok(Folder::find()
        .filter(apply_parent_condition(
            active_scope_condition(scope),
            parent_id,
        ))
        .filter(folder::Column::NameKey.eq(wanted.key()))
        .one_for_update(db)
        .await
        .map_err(AsterError::from)?
        .into_option()
        .map(Locked::into_row)
        .filter(|folder| wanted.matches(&folder.name)))
}

async fn find_by_names_in_parent_in_scope<C: ConnectionTrait>(
    db: &C,
    scope: FolderScope,
    parent_id: Option<i64>,
    names: &[String],
) -> Result<Vec<folder::Model>> {
    let wanted: Vec<FoldedName> = names.iter().map(|name| FoldedName::new(name)).collect();
    if wanted.is_empty() {
        return Ok(vec![]);
    }
    let keys: Vec<_> = wanted.iter().map(FoldedName::key).collect();

    let folders = Folder::find()
        .filter(apply_parent_condition(
            active_scope_condition(scope),
            parent_id,
        ))
        .filter(folder::Column::NameKey.is_in(keys))
        .all(db)
        .await
        .map_err(AsterError::from)?;

    Ok(folders
        .into_iter()
        .filter(|folder| wanted.iter().any(|name| name.matches(&folder.name)))
        .collect())
}

/// 个人空间：按名称查父文件夹下的子文件夹（排除已删除），按 case/Unicode 无关的
/// name key 匹配。
pub async fn find_by_name_in_parent<C: ConnectionTrait>(
    db: &C,
    user_id: i64,
    parent_id: Option<i64>,
    name: &str,
) -> Result<Option<folder::Model>> {
    find_by_name_in_parent_in_scope(db, FolderScope::Personal { user_id }, parent_id, name).await
}

/// 个人空间：按名称加排他锁读取父文件夹下的未删除子文件夹，未命中返回 `None`；
/// get-or-create 冲突恢复用它锁定唯一索引的胜者。
pub async fn lock_by_name_in_parent<C: InTransaction>(
    db: &C,
    user_id: i64,
    parent_id: Option<i64>,
    name: &str,
) -> Result<Option<folder::Model>> {
    lock_by_name_in_parent_in_scope(db, FolderScope::Personal { user_id }, parent_id, name).await
}

/// 个人空间：按名称批量查父文件夹下的子文件夹（排除已删除）；非 ASCII 名称会追加
/// NFC/NFD 归一化变体一起匹配。
pub async fn find_by_names_in_parent<C: ConnectionTrait>(
    db: &C,
    user_id: i64,
    parent_id: Option<i64>,
    names: &[String],
) -> Result<Vec<folder::Model>> {
    find_by_names_in_parent_in_scope(db, FolderScope::Personal { user_id }, parent_id, names).await
}

/// 团队空间版本的 [`find_by_name_in_parent`]。
pub async fn find_by_name_in_team_parent<C: ConnectionTrait>(
    db: &C,
    team_id: i64,
    parent_id: Option<i64>,
    name: &str,
) -> Result<Option<folder::Model>> {
    find_by_name_in_parent_in_scope(db, FolderScope::Team { team_id }, parent_id, name).await
}

/// 团队空间版本的 [`lock_by_name_in_parent`]。
pub async fn lock_by_name_in_team_parent<C: InTransaction>(
    db: &C,
    team_id: i64,
    parent_id: Option<i64>,
    name: &str,
) -> Result<Option<folder::Model>> {
    lock_by_name_in_parent_in_scope(db, FolderScope::Team { team_id }, parent_id, name).await
}

/// 团队空间版本的 [`find_by_names_in_parent`]。
pub async fn find_by_names_in_team_parent<C: ConnectionTrait>(
    db: &C,
    team_id: i64,
    parent_id: Option<i64>,
    names: &[String],
) -> Result<Vec<folder::Model>> {
    find_by_names_in_parent_in_scope(db, FolderScope::Team { team_id }, parent_id, names).await
}

/// 查找某文件夹下的所有子文件夹（含已删除，递归收集用）
pub async fn find_all_children<C: ConnectionTrait>(
    db: &C,
    parent_id: i64,
) -> Result<Vec<folder::Model>> {
    Folder::find()
        .filter(folder::Column::ParentId.eq(parent_id))
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// 批量查询多个父文件夹下的子文件夹（含已删除）
pub async fn find_all_children_in_parents<C: ConnectionTrait>(
    db: &C,
    parent_ids: &[i64],
) -> Result<Vec<folder::Model>> {
    if parent_ids.is_empty() {
        return Ok(vec![]);
    }
    Folder::find()
        .filter(folder::Column::ParentId.is_in(parent_ids.iter().copied()))
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// 查找某文件夹下的所有文件（含已删除，递归收集用）
pub async fn find_all_files_in_folder<C: ConnectionTrait>(
    db: &C,
    folder_id: i64,
) -> Result<Vec<aster_drive_model::entities::file::Model>> {
    use aster_drive_model::entities::file::{self, Entity as File};

    File::find()
        .filter(file::Column::FolderId.eq(folder_id))
        .all(db)
        .await
        .map_err(AsterError::from)
}
