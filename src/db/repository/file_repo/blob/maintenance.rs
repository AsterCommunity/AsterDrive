use chrono::Utc;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseConnection, DbBackend, EntityTrait, ExprTrait,
    PaginatorTrait, QueryFilter, QuerySelect, sea_query::Expr,
};
use std::collections::HashMap;

use crate::errors::{AsterError, Result};
use aster_drive_model::entities::file_blob::{self, Entity as FileBlob};

/// All metadata owners of one relative key, including zero-ref/claimed rows.
/// Backed by idx_file_blobs_storage_path; callers resolve provider identity.
pub(crate) async fn find_other_blobs_at_storage_path<C: ConnectionTrait>(
    db: &C,
    storage_path: &str,
    exclude_blob_id: i64,
) -> Result<Vec<file_blob::Model>> {
    FileBlob::find()
        .filter(file_blob::Column::StoragePath.eq(storage_path))
        .filter(file_blob::Column::Id.ne(exclude_blob_id))
        .limit(129)
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// 统计单个 blob 当前被文件记录引用的次数。
pub async fn count_blob_refs_from_files_for_blob<C: ConnectionTrait>(
    db: &C,
    blob_id: i64,
) -> Result<i64> {
    use aster_drive_model::entities::file::{self, Entity as File};
    Ok(File::find()
        .select_only()
        .column_as(Expr::col(file::Column::Id).count(), "ref_count")
        .filter(file::Column::BlobId.eq(blob_id))
        .into_tuple::<i64>()
        .one(db)
        .await
        .map_err(AsterError::from)?
        .unwrap_or(0))
}

/// 统计某个 blob 被所有文件引用的次数。
pub async fn count_blob_refs_from_files<C: ConnectionTrait>(
    db: &C,
) -> Result<std::collections::HashMap<i64, i64>> {
    use aster_drive_model::entities::file::{self, Entity as File};
    let rows = File::find()
        .select_only()
        .column(file::Column::BlobId)
        .column_as(Expr::col(file::Column::Id).count(), "ref_count")
        .group_by(file::Column::BlobId)
        .into_tuple::<(i64, i64)>()
        .all(db)
        .await
        .map_err(AsterError::from)?;
    Ok(rows.into_iter().collect())
}

/// 批量统计指定 blob 当前被文件记录引用的次数。
pub async fn count_blob_refs_from_files_for_blobs<C: ConnectionTrait>(
    db: &C,
    blob_ids: &[i64],
) -> Result<HashMap<i64, i64>> {
    use aster_drive_model::entities::file::{self, Entity as File};
    if blob_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = File::find()
        .select_only()
        .column(file::Column::BlobId)
        .column_as(Expr::col(file::Column::Id).count(), "ref_count")
        .filter(file::Column::BlobId.is_in(blob_ids.iter().copied()))
        .group_by(file::Column::BlobId)
        .into_tuple::<(i64, i64)>()
        .all(db)
        .await
        .map_err(AsterError::from)?;
    Ok(rows.into_iter().collect())
}

/// 查询存储路径在给定候选集中的所有 blob 路径（用于孤儿检测）
pub async fn find_blob_storage_paths_by_storage_paths<C: ConnectionTrait>(
    db: &C,
    candidate_paths: &[String],
) -> Result<std::collections::HashSet<String>> {
    if candidate_paths.is_empty() {
        return Ok(std::collections::HashSet::new());
    }
    let paths = FileBlob::find()
        .select_only()
        .column(file_blob::Column::StoragePath)
        .filter(file_blob::Column::StoragePath.is_in(candidate_paths.iter().cloned()))
        .into_tuple::<String>()
        .all(db)
        .await
        .map_err(AsterError::from)?;
    Ok(paths.into_iter().collect())
}

/// Returns true when any blob under `policy_id` already uses `storage_path`; used to
/// guard against publishing two blob rows onto one connector object key.
pub async fn blob_storage_path_exists_for_policy<C: ConnectionTrait>(
    db: &C,
    policy_id: i64,
    storage_path: &str,
) -> Result<bool> {
    let count = FileBlob::find()
        .filter(file_blob::Column::PolicyId.eq(policy_id))
        .filter(file_blob::Column::StoragePath.eq(storage_path))
        .count(db)
        .await
        .map_err(AsterError::from)?;
    Ok(count > 0)
}

/// Records the generated thumbnail's path, processor, and version on the blob row and
/// refreshes `updated_at`. Returns false when the blob no longer exists.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) and bulk entity update (`sea_orm::EntityTrait::update_many`) predates the AsterForge Clock/KeyOrdered adoption; migrate in the owning flow"
)]
pub async fn set_thumbnail_metadata<C: ConnectionTrait>(
    db: &C,
    id: i64,
    thumbnail_path: &str,
    thumbnail_processor: &str,
    thumbnail_version: &str,
) -> Result<bool> {
    let result = FileBlob::update_many()
        .col_expr(
            file_blob::Column::ThumbnailPath,
            Expr::value(Some(thumbnail_path.to_string())),
        )
        .col_expr(
            file_blob::Column::ThumbnailProcessor,
            Expr::value(Some(thumbnail_processor.to_string())),
        )
        .col_expr(
            file_blob::Column::ThumbnailVersion,
            Expr::value(Some(thumbnail_version.to_string())),
        )
        .col_expr(file_blob::Column::UpdatedAt, Expr::value(Utc::now()))
        .filter(file_blob::Column::Id.eq(id))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(result.rows_affected == 1)
}

/// Clears all three thumbnail fields on the blob row (cache invalidation) and refreshes
/// `updated_at`. Returns false when the blob no longer exists.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) and bulk entity update (`sea_orm::EntityTrait::update_many`) predates the AsterForge Clock/KeyOrdered adoption; migrate in the owning flow"
)]
pub async fn clear_thumbnail_metadata<C: ConnectionTrait>(db: &C, id: i64) -> Result<bool> {
    let result = FileBlob::update_many()
        .col_expr(
            file_blob::Column::ThumbnailPath,
            Expr::value(Option::<String>::None),
        )
        .col_expr(
            file_blob::Column::ThumbnailProcessor,
            Expr::value(Option::<String>::None),
        )
        .col_expr(
            file_blob::Column::ThumbnailVersion,
            Expr::value(Option::<String>::None),
        )
        .col_expr(file_blob::Column::UpdatedAt, Expr::value(Utc::now()))
        .filter(file_blob::Column::Id.eq(id))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(result.rows_affected == 1)
}

/// 统计 blob 总数
pub async fn count_all_blobs(db: &DatabaseConnection) -> Result<u64> {
    FileBlob::find().count(db).await.map_err(AsterError::from)
}

/// 统计所有 blob 的总字节数
pub async fn sum_blob_bytes(db: &DatabaseConnection) -> Result<i64> {
    let type_name = match db.get_database_backend() {
        DbBackend::Postgres => "bigint",
        DbBackend::MySql => "signed",
        DbBackend::Sqlite | _ => "integer",
    };
    Ok(FileBlob::find()
        .select_only()
        .column_as(
            Expr::col(file_blob::Column::Size).sum().cast_as(type_name),
            "sum",
        )
        .into_tuple::<Option<i64>>()
        .one(db)
        .await?
        .flatten()
        .unwrap_or(0))
}

/// Sums the logical byte size of all blobs under one storage policy; returns 0 when the
/// policy has no blobs. The SUM is cast per backend before aggregation.
pub async fn sum_blob_bytes_by_policy<C: ConnectionTrait>(db: &C, policy_id: i64) -> Result<i64> {
    let type_name = match db.get_database_backend() {
        DbBackend::Postgres => "bigint",
        DbBackend::MySql => "signed",
        DbBackend::Sqlite | _ => "integer",
    };
    Ok(FileBlob::find()
        .select_only()
        .column_as(
            Expr::col(file_blob::Column::Size).sum().cast_as(type_name),
            "sum",
        )
        .filter(file_blob::Column::PolicyId.eq(policy_id))
        .into_tuple::<Option<i64>>()
        .one(db)
        .await?
        .flatten()
        .unwrap_or(0))
}

/// Moves a blob row to the target policy only while it still belongs to
/// `source_policy_id`, rewriting its hash and storage path to the object published on
/// the target connector and dropping the now-invalid thumbnail metadata. Returning
/// false means another migration worker already moved the row and this attempt is
/// skipped; the caller must then clean up the object it staged.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) and bulk entity update (`sea_orm::EntityTrait::update_many`) predates the AsterForge Clock/KeyOrdered adoption; migrate in the owning flow"
)]
pub async fn move_blob_policy_if_current<C: ConnectionTrait>(
    db: &C,
    blob_id: i64,
    source_policy_id: i64,
    target_policy_id: i64,
    target_hash: &str,
    target_path: &str,
) -> Result<bool> {
    let result = FileBlob::update_many()
        .col_expr(
            file_blob::Column::Hash,
            Expr::value(target_hash.to_string()),
        )
        .col_expr(file_blob::Column::PolicyId, Expr::value(target_policy_id))
        .col_expr(
            file_blob::Column::StoragePath,
            Expr::value(target_path.to_string()),
        )
        .col_expr(
            file_blob::Column::ThumbnailPath,
            Expr::value(Option::<String>::None),
        )
        .col_expr(
            file_blob::Column::ThumbnailProcessor,
            Expr::value(Option::<String>::None),
        )
        .col_expr(
            file_blob::Column::ThumbnailVersion,
            Expr::value(Option::<String>::None),
        )
        .col_expr(file_blob::Column::UpdatedAt, Expr::value(Utc::now()))
        .filter(file_blob::Column::Id.eq(blob_id))
        .filter(file_blob::Column::PolicyId.eq(source_policy_id))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(result.rows_affected == 1)
}

/// Re-parents a policy's metadata-only empty blob (`VirtualEmpty` backing, no connector
/// object) to the target policy, only while the row still belongs to
/// `source_policy_id`. Returning false means another migration already moved it.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) and bulk entity update (`sea_orm::EntityTrait::update_many`) predates the AsterForge Clock/KeyOrdered adoption; migrate in the owning flow"
)]
pub async fn move_virtual_empty_blob_policy_if_current<C: ConnectionTrait>(
    db: &C,
    blob_id: i64,
    source_policy_id: i64,
    target_policy_id: i64,
) -> Result<bool> {
    let result = FileBlob::update_many()
        .col_expr(file_blob::Column::PolicyId, Expr::value(target_policy_id))
        .col_expr(file_blob::Column::UpdatedAt, Expr::value(Utc::now()))
        .filter(file_blob::Column::Id.eq(blob_id))
        .filter(file_blob::Column::PolicyId.eq(source_policy_id))
        .filter(
            file_blob::Column::Backing
                .eq(aster_drive_model::types::file_blob::FileBlobBacking::VirtualEmpty),
        )
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(result.rows_affected == 1)
}

/// Hard-deletes one blob row by id; returns false when no row matched.
pub async fn delete_blob_by_id<C: ConnectionTrait>(db: &C, blob_id: i64) -> Result<bool> {
    let result = FileBlob::delete_by_id(blob_id)
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(result.rows_affected == 1)
}
