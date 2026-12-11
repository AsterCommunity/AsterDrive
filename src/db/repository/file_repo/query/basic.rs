use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseConnection, DbBackend, EntityTrait, ExprTrait,
    PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, sea_query::Expr,
};

use crate::errors::{AsterError, Result};
use aster_drive_model::entities::file::{self, Entity as File};
use aster_forge_db::lock::LockingSelect;

use crate::db::repository::file_repo::common::{
    FileScope, active_scope_condition, apply_folder_condition, scope_condition,
};

pub(crate) type FileIdSize = (i64, i64);

fn sum_as_i64_expr(
    backend: DbBackend,
    column: impl sea_orm::sea_query::IntoColumnRef + Copy,
) -> sea_orm::sea_query::SimpleExpr {
    let type_name = match backend {
        DbBackend::Postgres => "bigint",
        DbBackend::MySql => "signed",
        _ => "integer",
    };
    Expr::col(column).sum().cast_as(type_name)
}

/// 统计未删除文件总数
pub async fn count_live_files(db: &DatabaseConnection) -> Result<u64> {
    File::find()
        .filter(file::Column::DeletedAt.is_null())
        .count(db)
        .await
        .map_err(AsterError::from)
}

/// 统计未删除文件总字节数
pub async fn sum_live_file_bytes(db: &DatabaseConnection) -> Result<i64> {
    Ok(File::find()
        .select_only()
        .column_as(
            sum_as_i64_expr(db.get_database_backend(), file::Column::Size),
            "sum",
        )
        .filter(file::Column::DeletedAt.is_null())
        .into_tuple::<Option<i64>>()
        .one(db)
        .await?
        .flatten()
        .unwrap_or(0))
}

/// 按 id 查文件，不存在时报 file-not-found。
pub async fn find_by_id<C: ConnectionTrait>(db: &C, id: i64) -> Result<file::Model> {
    File::find_by_id(id)
        .one(db)
        .await
        .map_err(AsterError::from)?
        .ok_or_else(|| AsterError::file_not_found(format!("file #{id}")))
}

/// 以排他锁读取文件记录，用于防止并发操作同一文件时的竞态。
///
/// - Postgres/MySQL：使用 `SELECT ... FOR UPDATE`，有真正的行锁保障。
/// - SQLite：`FOR UPDATE` 不被支持，fallback 到普通读。SQLite 的写操作本身依赖 WAL 写锁，
///   对于 AsterDrive 的写入场景（覆盖上传等）已有 blob ref_count 原子操作兜底，
///   此函数在 SQLite 上的并发保护能力有限，设计上接受这一限制。
pub async fn lock_by_id<C: aster_forge_db::transaction::InTransaction>(
    db: &C,
    id: i64,
) -> Result<file::Model> {
    File::find_by_id(id)
        .one_for_update(db)
        .await
        .map(|locked| {
            locked
                .into_option()
                .map(aster_forge_db::lock::Locked::into_row)
        })
        .map_err(AsterError::from)?
        .ok_or_else(|| AsterError::file_not_found(format!("file #{id}")))
}

/// 按 id 批量查文件（含已删除），只返回实际存在的行，顺序不保证。
pub async fn find_by_ids<C: ConnectionTrait>(db: &C, ids: &[i64]) -> Result<Vec<file::Model>> {
    if ids.is_empty() {
        return Ok(vec![]);
    }
    File::find()
        .filter(file::Column::Id.is_in(ids.iter().copied()))
        .all(db)
        .await
        .map_err(AsterError::from)
}

pub(super) async fn find_by_ids_in_scope<C: ConnectionTrait>(
    db: &C,
    scope: FileScope,
    ids: &[i64],
) -> Result<Vec<file::Model>> {
    if ids.is_empty() {
        return Ok(vec![]);
    }
    File::find()
        .filter(scope_condition(scope))
        .filter(file::Column::Id.is_in(ids.iter().copied()))
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// 个人空间版本：在属主范围内（`owner_user_id` 且 `team_id IS NULL`）批量按 id 查文件
/// （含已删除），越权的 id 静默跳过。
pub async fn find_by_ids_in_personal_scope<C: ConnectionTrait>(
    db: &C,
    user_id: i64,
    ids: &[i64],
) -> Result<Vec<file::Model>> {
    find_by_ids_in_scope(db, FileScope::Personal { user_id }, ids).await
}

/// 团队空间版本：在 `team_id` 范围内批量按 id 查文件（含已删除），越权的 id 静默跳过。
pub async fn find_by_ids_in_team_scope<C: ConnectionTrait>(
    db: &C,
    team_id: i64,
    ids: &[i64],
) -> Result<Vec<file::Model>> {
    find_by_ids_in_scope(db, FileScope::Team { team_id }, ids).await
}

/// 批量查询多个文件夹下的未删除文件
pub async fn find_by_folders<C: ConnectionTrait>(
    db: &C,
    user_id: i64,
    folder_ids: &[i64],
) -> Result<Vec<file::Model>> {
    find_by_folders_in_scope(db, FileScope::Personal { user_id }, folder_ids).await
}

/// 团队空间版本的 [`find_by_folders`]：批量查询多个文件夹下的未删除文件。
pub async fn find_by_team_folders<C: ConnectionTrait>(
    db: &C,
    team_id: i64,
    folder_ids: &[i64],
) -> Result<Vec<file::Model>> {
    find_by_folders_in_scope(db, FileScope::Team { team_id }, folder_ids).await
}

/// 详情占用统计专用的轻量 cursor 查询。
///
/// 只返回 `(file_id, size)`，并按 `files.id` 做 cursor 分页；调用方应逐页累加并释放
/// `file_ids`，避免打开大目录详情时把整棵树的文件记录或所有文件 ID 留在内存里。
pub(crate) async fn find_id_size_by_folders<C: ConnectionTrait>(
    db: &C,
    scope: FileScope,
    folder_ids: &[i64],
    after_id: Option<i64>,
    limit: u64,
) -> Result<Vec<FileIdSize>> {
    if folder_ids.is_empty() || limit == 0 {
        return Ok(vec![]);
    }
    let mut query = File::find()
        .select_only()
        .column(file::Column::Id)
        .column(file::Column::Size)
        .filter(active_scope_condition(scope))
        .filter(file::Column::FolderId.is_in(folder_ids.iter().copied()))
        .order_by_asc(file::Column::Id)
        .limit(limit);
    if let Some(after_id) = after_id {
        query = query.filter(file::Column::Id.gt(after_id));
    }
    query
        .into_tuple::<FileIdSize>()
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// 批量查询多个文件夹下的文件（含已删除）
pub async fn find_all_in_folders<C: ConnectionTrait>(
    db: &C,
    folder_ids: &[i64],
) -> Result<Vec<file::Model>> {
    if folder_ids.is_empty() {
        return Ok(vec![]);
    }
    File::find()
        .filter(file::Column::FolderId.is_in(folder_ids.iter().copied()))
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// 查询文件夹下的文件（排除已删除）
pub async fn find_by_folder<C: ConnectionTrait>(
    db: &C,
    user_id: i64,
    folder_id: Option<i64>,
) -> Result<Vec<file::Model>> {
    find_by_folder_in_scope(db, FileScope::Personal { user_id }, folder_id).await
}

/// 团队空间版本的 [`find_by_folder`]：查询团队文件夹下的文件（排除已删除）。
pub async fn find_by_team_folder<C: ConnectionTrait>(
    db: &C,
    team_id: i64,
    folder_id: Option<i64>,
) -> Result<Vec<file::Model>> {
    find_by_folder_in_scope(db, FileScope::Team { team_id }, folder_id).await
}

/// WebDAV directory enumeration keyset page ordered by immutable file id.
async fn find_by_folder_after_id_in_scope<C: ConnectionTrait>(
    db: &C,
    scope: FileScope,
    folder_id: Option<i64>,
    after_id: Option<i64>,
    limit: u64,
) -> Result<Vec<file::Model>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let mut query = File::find().filter(apply_folder_condition(
        active_scope_condition(scope),
        folder_id,
    ));
    if let Some(after_id) = after_id {
        query = query.filter(file::Column::Id.gt(after_id));
    }
    query
        .order_by_asc(file::Column::Id)
        .limit(limit)
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// 个人空间目录枚举的 keyset 分页：按不可变的文件 id 升序返回 `after_id` 之后的最多
/// `limit` 条（排除已删除）。
pub async fn find_by_folder_after_id<C: ConnectionTrait>(
    db: &C,
    user_id: i64,
    folder_id: Option<i64>,
    after_id: Option<i64>,
    limit: u64,
) -> Result<Vec<file::Model>> {
    find_by_folder_after_id_in_scope(
        db,
        FileScope::Personal { user_id },
        folder_id,
        after_id,
        limit,
    )
    .await
}

/// 团队空间版本的 [`find_by_folder_after_id`]。
pub async fn find_by_team_folder_after_id<C: ConnectionTrait>(
    db: &C,
    team_id: i64,
    folder_id: Option<i64>,
    after_id: Option<i64>,
    limit: u64,
) -> Result<Vec<file::Model>> {
    find_by_folder_after_id_in_scope(db, FileScope::Team { team_id }, folder_id, after_id, limit)
        .await
}

pub(super) async fn find_by_folders_after_id_in_scope<C: ConnectionTrait>(
    db: &C,
    scope: FileScope,
    folder_ids: &[i64],
    after_id: Option<i64>,
    limit: u64,
) -> Result<Vec<file::Model>> {
    if folder_ids.is_empty() || limit == 0 {
        return Ok(Vec::new());
    }
    let mut query = File::find()
        .filter(active_scope_condition(scope))
        .filter(file::Column::FolderId.is_in(folder_ids.iter().copied()));
    if let Some(after_id) = after_id {
        query = query.filter(file::Column::Id.gt(after_id));
    }
    query
        .order_by_asc(file::Column::Id)
        .limit(limit)
        .all(db)
        .await
        .map_err(AsterError::from)
}

pub(crate) async fn find_all_by_folders_after_id_in_scope<C: ConnectionTrait>(
    db: &C,
    scope: FileScope,
    folder_ids: &[i64],
    after_id: Option<i64>,
    limit: u64,
) -> Result<Vec<file::Model>> {
    if folder_ids.is_empty() || limit == 0 {
        return Ok(Vec::new());
    }
    let mut query = File::find()
        .filter(scope_condition(scope))
        .filter(file::Column::FolderId.is_in(folder_ids.iter().copied()));
    if let Some(after_id) = after_id {
        query = query.filter(file::Column::Id.gt(after_id));
    }
    query
        .order_by_asc(file::Column::Id)
        .limit(limit)
        .all(db)
        .await
        .map_err(AsterError::from)
}

pub(crate) async fn find_ids_by_folder_after_id_in_scope<C: ConnectionTrait>(
    db: &C,
    scope: FileScope,
    folder_id: i64,
    after_id: Option<i64>,
    include_deleted: bool,
    limit: u64,
) -> Result<Vec<i64>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let mut query = File::find()
        .select_only()
        .column(file::Column::Id)
        .filter(if include_deleted {
            scope_condition(scope)
        } else {
            active_scope_condition(scope)
        })
        .filter(file::Column::FolderId.eq(folder_id));
    if let Some(after_id) = after_id {
        query = query.filter(file::Column::Id.gt(after_id));
    }
    query
        .order_by_asc(file::Column::Id)
        .limit(limit)
        .into_tuple::<i64>()
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// 个人空间下跨多个文件夹的 keyset 分页：按文件 id 升序返回 `after_id` 之后的最多
/// `limit` 条（排除已删除）。
pub async fn find_by_folders_after_id<C: ConnectionTrait>(
    db: &C,
    user_id: i64,
    folder_ids: &[i64],
    after_id: Option<i64>,
    limit: u64,
) -> Result<Vec<file::Model>> {
    find_by_folders_after_id_in_scope(
        db,
        FileScope::Personal { user_id },
        folder_ids,
        after_id,
        limit,
    )
    .await
}

/// 团队空间版本的 [`find_by_folders_after_id`]。
pub async fn find_by_team_folders_after_id<C: ConnectionTrait>(
    db: &C,
    team_id: i64,
    folder_ids: &[i64],
    after_id: Option<i64>,
    limit: u64,
) -> Result<Vec<file::Model>> {
    find_by_folders_after_id_in_scope(db, FileScope::Team { team_id }, folder_ids, after_id, limit)
        .await
}

pub(super) async fn find_by_folders_in_scope<C: ConnectionTrait>(
    db: &C,
    scope: FileScope,
    folder_ids: &[i64],
) -> Result<Vec<file::Model>> {
    if folder_ids.is_empty() {
        return Ok(vec![]);
    }
    File::find()
        .filter(active_scope_condition(scope))
        .filter(file::Column::FolderId.is_in(folder_ids.iter().copied()))
        .all(db)
        .await
        .map_err(AsterError::from)
}

pub(super) async fn find_by_folder_in_scope<C: ConnectionTrait>(
    db: &C,
    scope: FileScope,
    folder_id: Option<i64>,
) -> Result<Vec<file::Model>> {
    File::find()
        .filter(apply_folder_condition(
            active_scope_condition(scope),
            folder_id,
        ))
        .order_by_asc(file::Column::Name)
        .all(db)
        .await
        .map_err(AsterError::from)
}
