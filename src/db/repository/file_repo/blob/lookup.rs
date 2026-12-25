use aster_forge_db::lock::LockingSelect;
use chrono::Utc;
use sea_orm::{
    ActiveModelTrait, ActiveValue, ColumnTrait, ConnectionTrait, DatabaseConnection, DbBackend,
    EntityTrait, ExprTrait, FromQueryResult, PaginatorTrait, QueryFilter, QueryOrder, QuerySelect,
    Set, TryInsertResult, sea_query::Expr,
};

use crate::api::pagination::AdminFileBlobSortBy;
use crate::db::repository::cursor;
use crate::errors::{AsterError, Result};
use aster_drive_model::entities::file_blob::{self, Entity as FileBlob};
use aster_drive_model::types::file_blob::FileBlobBacking;
use aster_forge_api::{CursorPage, PageLimit, SortOrder, StringIdCursor};
use aster_forge_db::search_query::lower_like_condition;
use aster_forge_db::sort::{order_by_column, order_by_column_with_id};

use super::ref_count::increment_blob_ref_count;

/// Outcome of a deduplicating blob adoption: the blob row now backing the file, and
/// whether this call inserted the row (`true`) or adopted an existing one (`false`).
pub struct FindOrCreateBlobResult {
    /// The blob record after the ref-count increment or insert.
    pub model: file_blob::Model,
    /// True when the blob row was newly inserted, false when an existing row was adopted.
    pub inserted: bool,
}

/// Aggregate count and byte total of blobs matching a storage-policy query.
#[derive(Debug, Clone, FromQueryResult)]
pub struct StoragePolicyBlobSummary {
    /// Number of blob rows in the summarized set.
    pub count: i64,
    /// Sum of the blobs' logical byte sizes.
    pub total_size: i64,
}

/// Blob coverage gap of a source policy relative to a target policy, used to size a
/// storage migration before it runs.
#[derive(Debug, Clone, FromQueryResult)]
pub struct StoragePolicyMissingBlobSummary {
    /// Number of source blobs with no matching blob on the target policy.
    pub count: i64,
    /// Sum of the missing blobs' byte sizes.
    pub total_size: i64,
    /// Largest single missing blob's byte size, for multipart planning.
    pub max_size: i64,
}

/// Split of a policy's blobs by hash-key kind: verifiable content SHA-256 keys versus
/// opaque keys whose contents cannot be deduplicated by digest.
#[derive(Debug, Clone, FromQueryResult)]
pub struct StoragePolicyBlobHashKindSummary {
    /// Blobs whose hash is a 64-hex-character content SHA-256.
    pub content_sha256_count: i64,
    /// Blobs carrying an opaque (non-content-verified) hash.
    pub opaque_count: i64,
}

#[derive(Debug, Clone, FromQueryResult)]
struct CountRow {
    count: i64,
}

/// Filters for the admin blob listing; `None` fields are not applied.
#[derive(Debug, Clone, Copy)]
pub struct AdminFileBlobFilters<'a> {
    /// Restrict to blobs referenced by at least one file created by this user.
    pub uploader_user_id: Option<i64>,
    /// Restrict to blobs matching the admin health class (orphan, mismatch, claimed).
    pub health: Option<crate::api::dto::admin::AdminFileBlobHealth>,
    /// Restrict to content SHA-256 or opaque hash blobs.
    pub hash_kind: Option<crate::api::dto::admin::AdminFileBlobHashKind>,
    /// Case-insensitive substring match on the blob hash.
    pub hash: Option<&'a str>,
    /// Restrict to blobs stored under this policy.
    pub policy_id: Option<i64>,
    /// Case-insensitive substring match on the connector object path.
    pub storage_path: Option<&'a str>,
    /// Inclusive lower bound on the recorded ref count.
    pub ref_count_min: Option<i32>,
    /// Inclusive upper bound on the recorded ref count.
    pub ref_count_max: Option<i32>,
    /// Inclusive lower bound on the blob size in bytes.
    pub size_min: Option<i64>,
    /// Inclusive upper bound on the blob size in bytes.
    pub size_max: Option<i64>,
    /// Column the listing is sorted by.
    pub sort_by: AdminFileBlobSortBy,
    /// Sort direction; blob id is the stable tiebreaker.
    pub sort_order: SortOrder,
}

fn content_sha256_sql_condition(backend: DbBackend, column: &str) -> String {
    match backend {
        DbBackend::Postgres => format!(
            "octet_length({column}) = 64 AND {column} COLLATE \"C\" ~ '^[0-9A-Fa-f]{{64}}$'"
        ),
        DbBackend::MySql => format!(
            "OCTET_LENGTH({column}) = 64 AND CHAR_LENGTH({column}) = 64 AND REGEXP_LIKE({column}, '^[0-9A-Fa-f]{{64}}$', 'c')"
        ),
        DbBackend::Sqlite | _ => {
            format!(
                "length(CAST({column} AS BLOB)) = 64 AND length({column}) = 64 AND {column} NOT GLOB '*[^0-9A-Fa-f]*'"
            )
        }
    }
}

fn i64_cast_sql(backend: DbBackend, expr: &str) -> String {
    let type_name = match backend {
        DbBackend::Postgres => "BIGINT",
        DbBackend::MySql => "SIGNED",
        DbBackend::Sqlite | _ => "INTEGER",
    };
    format!("CAST({expr} AS {type_name})")
}

// Bound retries when another transaction publishes or retires the same blob identity.
const FIND_OR_CREATE_BLOB_MAX_ATTEMPTS: usize = 7;
const FIND_OR_CREATE_BLOB_INITIAL_DELAY_MS: u64 = 5;
const FIND_OR_CREATE_BLOB_MAX_DELAY_MS: u64 = 80;

/// Finds the live stored (content-backed) blob owning the deduplication key of
/// `hash` under `policy_id`; virtual-empty rows are excluded by the backing
/// filter and cleanup-claimed generations by `adoptable`. Returns `None` when no
/// row matches.
pub async fn find_blob_by_hash<C: ConnectionTrait>(
    db: &C,
    hash: &str,
    policy_id: i64,
) -> Result<Option<file_blob::Model>> {
    FileBlob::find()
        .filter(file_blob::Column::Hash.eq(hash))
        .filter(file_blob::Column::PolicyId.eq(policy_id))
        .filter(file_blob::Column::Backing.eq(FileBlobBacking::Stored))
        .filter(file_blob::Column::Adoptable.eq(true))
        .one(db)
        .await
        .map_err(AsterError::from)
}

/// Finds the single metadata-only empty blob (`VirtualEmpty` backing) of a policy,
/// or `None` when the policy has none yet.
pub async fn find_virtual_empty_blob_by_policy<C: ConnectionTrait>(
    db: &C,
    policy_id: i64,
) -> Result<Option<file_blob::Model>> {
    FileBlob::find()
        // `idx_file_blobs_hash_policy_backing_adoptable` starts with hash. The backing CHECK
        // guarantees every virtual-empty row uses this canonical hash, so include it
        // here instead of making storage migration scan the entire blob table.
        .filter(file_blob::Column::Hash.eq(file_blob::Model::EMPTY_SHA256))
        .filter(file_blob::Column::PolicyId.eq(policy_id))
        .filter(file_blob::Column::Backing.eq(FileBlobBacking::VirtualEmpty))
        .filter(file_blob::Column::Adoptable.eq(true))
        .one(db)
        .await
        .map_err(AsterError::from)
}

/// Keyset scan of a policy's blobs across all backing kinds, ordered by ascending id and
/// returning the rows after `after_id` up to `limit`; feeds purge and reconcile workers.
pub async fn find_blobs_by_policy_paginated<C: ConnectionTrait>(
    db: &C,
    policy_id: i64,
    after_id: i64,
    limit: u64,
) -> Result<Vec<file_blob::Model>> {
    FileBlob::find()
        .filter(file_blob::Column::PolicyId.eq(policy_id))
        .filter(file_blob::Column::Id.gt(after_id))
        .order_by_asc(file_blob::Column::Id)
        .limit(limit)
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// Like [`find_blobs_by_policy_paginated`], but restricted to `Stored` (object-backed)
/// blobs; used by storage migration to copy physical objects only.
pub async fn find_stored_blobs_by_policy_paginated<C: ConnectionTrait>(
    db: &C,
    policy_id: i64,
    after_id: i64,
    limit: u64,
) -> Result<Vec<file_blob::Model>> {
    FileBlob::find()
        .filter(file_blob::Column::PolicyId.eq(policy_id))
        .filter(file_blob::Column::Backing.eq(FileBlobBacking::Stored))
        .filter(file_blob::Column::Id.gt(after_id))
        .order_by_asc(file_blob::Column::Id)
        .limit(limit)
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// Returns a small deterministic sample from both ends of a policy's stored-blob ID range.
///
/// The result is ordered by ascending blob ID and contains no duplicate row when the
/// policy has fewer rows than `limit`. Virtual-empty blobs are excluded because they
/// have no connector object to probe.
pub async fn find_stored_blob_probe_sample_by_policy<C: ConnectionTrait>(
    db: &C,
    policy_id: i64,
    limit: u64,
) -> Result<Vec<file_blob::Model>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let first_count = limit.div_ceil(2);
    let last_count = limit / 2;
    let base = || {
        FileBlob::find()
            .filter(file_blob::Column::PolicyId.eq(policy_id))
            .filter(file_blob::Column::Backing.eq(FileBlobBacking::Stored))
    };
    let mut sample = base()
        .order_by_asc(file_blob::Column::Id)
        .limit(first_count)
        .all(db)
        .await
        .map_err(AsterError::from)?;
    if last_count > 0 {
        sample.extend(
            base()
                .order_by_desc(file_blob::Column::Id)
                .limit(last_count)
                .all(db)
                .await
                .map_err(AsterError::from)?,
        );
    }
    sample.sort_unstable_by_key(|blob| blob.id);
    sample.dedup_by_key(|blob| blob.id);
    Ok(sample)
}

/// Summarizes one backing kind within a storage policy using the writer's SQL backend.
pub async fn summarize_blobs_by_policy_and_backing<C: ConnectionTrait>(
    db: &C,
    policy_id: i64,
    backing: FileBlobBacking,
) -> Result<StoragePolicyBlobSummary> {
    let (count, total_size) = FileBlob::find()
        .select_only()
        .column_as(Expr::col(file_blob::Column::Id).count(), "count")
        .column_as(
            sum_blob_size_as_i64_expr(db.get_database_backend()),
            "total_size",
        )
        .filter(file_blob::Column::PolicyId.eq(policy_id))
        .filter(file_blob::Column::Backing.eq(backing))
        .into_tuple::<(i64, Option<i64>)>()
        .one(db)
        .await
        .map_err(AsterError::from)?
        .unwrap_or((0, None));
    Ok(StoragePolicyBlobSummary {
        count,
        total_size: total_size.unwrap_or(0),
    })
}

/// Counts all blobs of a policy across every backing kind and sums their byte sizes.
pub async fn summarize_blobs_by_policy<C: ConnectionTrait>(
    db: &C,
    policy_id: i64,
) -> Result<StoragePolicyBlobSummary> {
    let (count, total_size) = FileBlob::find()
        .select_only()
        .column_as(Expr::col(file_blob::Column::Id).count(), "count")
        .column_as(
            sum_blob_size_as_i64_expr(db.get_database_backend()),
            "total_size",
        )
        .filter(file_blob::Column::PolicyId.eq(policy_id))
        .into_tuple::<(i64, Option<i64>)>()
        .one(db)
        .await
        .map_err(AsterError::from)?
        .unwrap_or((0, None));

    Ok(StoragePolicyBlobSummary {
        count,
        total_size: total_size.unwrap_or(0),
    })
}

/// Splits a policy's blobs into content SHA-256 and opaque hash keys. The hash shape
/// test is raw SQL with per-backend dialects, so it runs correctly on every supported
/// database; the missing row is an internal error because the aggregate always yields one.
pub async fn summarize_blob_hash_kinds_by_policy<C: ConnectionTrait>(
    db: &C,
    policy_id: i64,
) -> Result<StoragePolicyBlobHashKindSummary> {
    let backend = db.get_database_backend();
    let condition = content_sha256_sql_condition(backend, "hash");
    let content_count = i64_cast_sql(
        backend,
        &format!("COALESCE(SUM(CASE WHEN {condition} THEN 1 ELSE 0 END), 0)"),
    );
    let opaque_count = i64_cast_sql(
        backend,
        &format!("COALESCE(SUM(CASE WHEN {condition} THEN 0 ELSE 1 END), 0)"),
    );
    let sql = format!(
        "SELECT \
            {content_count} AS content_sha256_count, \
            {opaque_count} AS opaque_count \
         FROM file_blobs WHERE policy_id = ?"
    );
    let statement = match backend {
        DbBackend::Postgres => sea_orm::Statement::from_sql_and_values(
            backend,
            sql.replace("policy_id = ?", "policy_id = $1"),
            [policy_id.into()],
        ),
        DbBackend::MySql | DbBackend::Sqlite | _ => {
            sea_orm::Statement::from_sql_and_values(backend, sql, [policy_id.into()])
        }
    };
    StoragePolicyBlobHashKindSummary::find_by_statement(statement)
        .one(db)
        .await
        .map_err(AsterError::from)?
        .ok_or_else(|| {
            AsterError::internal_error(
                "storage policy blob hash kind summary query returned no row",
            )
        })
}

/// Counts source-policy blobs with a verifiable content SHA-256 that already exist on
/// the target policy under the same hash, size, and backing; those can be adopted into
/// target rows instead of being physically copied during migration.
pub async fn count_matching_hashes_between_policies<C: ConnectionTrait>(
    db: &C,
    source_policy_id: i64,
    target_policy_id: i64,
) -> Result<i64> {
    let backend = db.get_database_backend();
    let content_hash_condition = content_sha256_sql_condition(backend, "source.hash");
    let sql = match backend {
        DbBackend::Postgres => {
            format!(
                r#"SELECT COUNT(*) AS count
               FROM file_blobs source
               INNER JOIN file_blobs target
                ON target.hash = source.hash
                AND target.size = source.size
                AND target.backing = source.backing
                AND target.policy_id = $2
               WHERE source.policy_id = $1 AND {content_hash_condition}"#
            )
        }
        DbBackend::MySql | DbBackend::Sqlite | _ => {
            format!(
                r#"SELECT COUNT(*) AS count
               FROM file_blobs source
               INNER JOIN file_blobs target
                ON target.hash = source.hash
                AND target.size = source.size
                AND target.backing = source.backing
                AND target.policy_id = ?
               WHERE source.policy_id = ? AND {content_hash_condition}"#
            )
        }
    };
    let statement = match backend {
        DbBackend::Postgres => sea_orm::Statement::from_sql_and_values(
            backend,
            sql,
            [source_policy_id.into(), target_policy_id.into()],
        ),
        DbBackend::MySql | DbBackend::Sqlite | _ => sea_orm::Statement::from_sql_and_values(
            backend,
            sql,
            [target_policy_id.into(), source_policy_id.into()],
        ),
    };
    CountRow::find_by_statement(statement)
        .one(db)
        .await
        .map_err(AsterError::from)?
        .map(|row| row.count)
        .ok_or_else(|| AsterError::internal_error("matching hash count query returned no row"))
}

/// Counts source-policy blobs whose hash is opaque (not content-verified) yet collide
/// with an existing hash on the target policy; such targets cannot be reused safely and
/// the migration must rename these blobs on the target.
pub async fn count_opaque_hash_conflicts_between_policies<C: ConnectionTrait>(
    db: &C,
    source_policy_id: i64,
    target_policy_id: i64,
) -> Result<i64> {
    let backend = db.get_database_backend();
    let content_hash_condition = content_sha256_sql_condition(backend, "source.hash");
    let sql = match backend {
        DbBackend::Postgres => format!(
            r#"SELECT COUNT(*) AS count
               FROM file_blobs source
               WHERE source.policy_id = $1
                 AND NOT ({content_hash_condition})
                 AND EXISTS (
                    SELECT 1 FROM file_blobs target
                    WHERE target.policy_id = $2
                      AND target.hash = source.hash
                      AND target.backing = source.backing
                 )"#
        ),
        DbBackend::MySql | DbBackend::Sqlite | _ => format!(
            r#"SELECT COUNT(*) AS count
               FROM file_blobs source
               WHERE source.policy_id = ?
                 AND NOT ({content_hash_condition})
                 AND EXISTS (
                    SELECT 1 FROM file_blobs target
                    WHERE target.policy_id = ?
                      AND target.hash = source.hash
                      AND target.backing = source.backing
                 )"#
        ),
    };
    CountRow::find_by_statement(sea_orm::Statement::from_sql_and_values(
        backend,
        sql,
        [source_policy_id.into(), target_policy_id.into()],
    ))
    .one(db)
    .await
    .map_err(AsterError::from)?
    .map(|row| row.count)
    .ok_or_else(|| AsterError::internal_error("opaque hash conflict count query returned no row"))
}

/// Summarizes source-policy blobs (content-verified only) that have no equivalent row on
/// the target policy; the totals drive the migration's capacity and multipart planning.
pub async fn summarize_missing_blobs_between_policies<C: ConnectionTrait>(
    db: &C,
    source_policy_id: i64,
    target_policy_id: i64,
) -> Result<StoragePolicyMissingBlobSummary> {
    let backend = db.get_database_backend();
    let content_hash_condition = content_sha256_sql_condition(backend, "source.hash");
    let total_size = i64_cast_sql(backend, "COALESCE(SUM(source.size), 0)");
    let max_size = i64_cast_sql(backend, "COALESCE(MAX(source.size), 0)");
    let sql = match backend {
        DbBackend::Postgres => {
            format!(
                r#"SELECT COUNT(*) AS count, {total_size} AS total_size, {max_size} AS max_size
               FROM file_blobs source
               WHERE source.policy_id = $1
                 AND NOT EXISTS (
                    SELECT 1 FROM file_blobs target
                    WHERE target.policy_id = $2
                      AND target.hash = source.hash
                      AND target.size = source.size
                      AND target.backing = source.backing
                      AND {content_hash_condition}
                 )"#
            )
        }
        DbBackend::MySql | DbBackend::Sqlite | _ => {
            format!(
                r#"SELECT COUNT(*) AS count, {total_size} AS total_size, {max_size} AS max_size
               FROM file_blobs source
               WHERE source.policy_id = ?
                 AND NOT EXISTS (
                    SELECT 1 FROM file_blobs target
                    WHERE target.policy_id = ?
                      AND target.hash = source.hash
                      AND target.size = source.size
                      AND target.backing = source.backing
                      AND {content_hash_condition}
                 )"#
            )
        }
    };
    StoragePolicyMissingBlobSummary::find_by_statement(sea_orm::Statement::from_sql_and_values(
        backend,
        sql,
        [source_policy_id.into(), target_policy_id.into()],
    ))
    .one(db)
    .await
    .map_err(AsterError::from)?
    .ok_or_else(|| AsterError::internal_error("missing blob summary query returned no row"))
}

/// Inserts a blob row after validating its backing invariants (path/size/hash shape per
/// backing kind). A row inserted with a non-positive ref count and no cleanup stamp is
/// marked pending cleanup immediately, so an immediately unreferenced insert cannot
/// linger outside the cleanup pipeline.
pub async fn create_blob<C: ConnectionTrait>(
    db: &C,
    mut model: file_blob::ActiveModel,
) -> Result<file_blob::Model> {
    validate_blob_active_model_backing(&model)?;
    if matches!(&model.ref_count, ActiveValue::Set(value) | ActiveValue::Unchanged(value) if *value <= 0)
        && matches!(
            &model.cleanup_pending_since,
            ActiveValue::NotSet | ActiveValue::Set(None) | ActiveValue::Unchanged(None)
        )
    {
        model.cleanup_pending_since = Set(Some(Utc::now()));
    }
    if matches!(&model.ref_count, ActiveValue::Set(value) | ActiveValue::Unchanged(value) if *value == super::BLOB_CLEANUP_CLAIMED_REF_COUNT)
    {
        model.adoptable = Set(None);
    }
    model.insert(db).await.map_err(AsterError::from)
}

fn active_value<'a, T>(value: &'a ActiveValue<T>, field: &str) -> Result<&'a T>
where
    T: Into<sea_orm::Value>,
{
    match value {
        ActiveValue::Set(value) | ActiveValue::Unchanged(value) => Ok(value),
        ActiveValue::NotSet => Err(AsterError::internal_error(format!(
            "file_blob active model missing {field}"
        ))),
    }
}

/// Re-runs the entity's backing-field invariants for a given (backing, path, size, hash)
/// tuple and reports failures as internal errors; callers use it to validate rows before
/// they reach the database.
pub(super) fn validate_blob_backing(
    backing: FileBlobBacking,
    storage_path: Option<&str>,
    size: i64,
    hash: &str,
) -> Result<()> {
    file_blob::Model::validate_backing_fields(backing, storage_path, size, hash)
        .map_err(AsterError::internal_error)
}

fn validate_blob_active_model_backing(model: &file_blob::ActiveModel) -> Result<()> {
    let backing = match &model.backing {
        ActiveValue::Set(value) | ActiveValue::Unchanged(value) => *value,
        // Existing stored-blob callers rely on the schema default. Treat that
        // default explicitly here so validation remains effective on MySQL
        // versions that parse but do not enforce CHECK constraints.
        ActiveValue::NotSet => FileBlobBacking::Stored,
    };
    validate_blob_backing(
        backing,
        active_value(&model.storage_path, "storage_path")?.as_deref(),
        *active_value(&model.size, "size")?,
        active_value(&model.hash, "hash")?,
    )
}

/// Blob 去重：查找已有 blob 则原子递增 ref_count 并返回，否则新建 ref_count=1。
pub async fn find_or_create_blob<C: ConnectionTrait>(
    db: &C,
    hash: &str,
    size: i64,
    policy_id: i64,
    storage_path: &str,
) -> Result<FindOrCreateBlobResult> {
    validate_blob_backing(FileBlobBacking::Stored, Some(storage_path), size, hash)?;
    for attempt in 0..FIND_OR_CREATE_BLOB_MAX_ATTEMPTS {
        if let Some(existing) =
            find_adoptable_blob(db, hash, policy_id, FileBlobBacking::Stored, attempt).await?
        {
            let blob_id = existing.id;
            existing.ref_count.checked_add(1).ok_or_else(|| {
                AsterError::internal_error(format!(
                    "file_blob #{} ref_count overflow: {}",
                    existing.id, existing.ref_count
                ))
            })?;
            match increment_blob_ref_count(db, blob_id).await {
                Ok(()) => {
                    return Ok(FindOrCreateBlobResult {
                        model: find_blob_by_id(db, blob_id).await?,
                        inserted: false,
                    });
                }
                Err(e) if e.code() == "E006" => {
                    if attempt + 1 == FIND_OR_CREATE_BLOB_MAX_ATTEMPTS {
                        break;
                    }
                    wait_to_retry_blob_publication(db, attempt).await;
                    continue;
                }
                Err(e) => return Err(e),
            }
        }

        let now = Utc::now();
        let inserted = match FileBlob::insert(file_blob::ActiveModel {
            hash: Set(hash.to_string()),
            size: Set(size),
            policy_id: Set(policy_id),
            storage_path: Set(Some(storage_path.to_string())),
            backing: Set(FileBlobBacking::Stored),
            thumbnail_path: Set(None),
            thumbnail_processor: Set(None),
            thumbnail_version: Set(None),
            ref_count: Set(1),
            adoptable: Set(Some(true)),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        })
        .on_conflict_do_nothing_on([
            file_blob::Column::Hash,
            file_blob::Column::PolicyId,
            file_blob::Column::Backing,
            file_blob::Column::Adoptable,
        ])
        .exec(db)
        .await
        .map_err(AsterError::from)?
        {
            TryInsertResult::Inserted(result) => Some(result.last_insert_id),
            TryInsertResult::Conflicted => None,
            TryInsertResult::Empty => {
                return Err(AsterError::internal_error(
                    "find_or_create_blob produced empty insert result",
                ));
            }
        };

        // Reload by the inserted key, never by the dedup key: a MySQL
        // REPEATABLE READ snapshot can still show a generation that cleanup
        // claimed meanwhile as adoptable.
        if let Some(blob_id) = inserted {
            return Ok(FindOrCreateBlobResult {
                model: find_blob_by_id(db, blob_id).await?,
                inserted: true,
            });
        }

        if attempt + 1 == FIND_OR_CREATE_BLOB_MAX_ATTEMPTS {
            break;
        }
        wait_to_retry_blob_publication(db, attempt).await;
    }

    Err(AsterError::internal_error(format!(
        "find_or_create_blob exceeded contention retry budget after {FIND_OR_CREATE_BLOB_MAX_ATTEMPTS} attempts for hash={hash}, policy_id={policy_id}"
    )))
}

/// Returns the one canonical metadata-only empty blob for a storage policy.
///
/// The row has no connector path. `ref_count` is incremented atomically for
/// every file that adopts it, exactly like a content-addressed stored blob.
pub async fn find_or_create_virtual_empty_blob<C: ConnectionTrait>(
    db: &C,
    hash: &str,
    policy_id: i64,
) -> Result<FindOrCreateBlobResult> {
    validate_blob_backing(FileBlobBacking::VirtualEmpty, None, 0, hash)?;
    for attempt in 0..FIND_OR_CREATE_BLOB_MAX_ATTEMPTS {
        if let Some(existing) =
            find_adoptable_blob(db, hash, policy_id, FileBlobBacking::VirtualEmpty, attempt).await?
        {
            existing.ref_count.checked_add(1).ok_or_else(|| {
                AsterError::internal_error(format!(
                    "virtual empty file_blob #{} ref_count overflow: {}",
                    existing.id, existing.ref_count
                ))
            })?;
            match increment_blob_ref_count(db, existing.id).await {
                Ok(()) => {
                    return Ok(FindOrCreateBlobResult {
                        model: find_blob_by_id(db, existing.id).await?,
                        inserted: false,
                    });
                }
                Err(error)
                    if error.code() == "E006" && attempt + 1 < FIND_OR_CREATE_BLOB_MAX_ATTEMPTS =>
                {
                    wait_to_retry_blob_publication(db, attempt).await;
                }
                Err(error) => return Err(error),
            }
        } else {
            let now = Utc::now();
            let inserted = FileBlob::insert(file_blob::ActiveModel {
                hash: Set(hash.to_string()),
                size: Set(0),
                policy_id: Set(policy_id),
                storage_path: Set(None),
                backing: Set(FileBlobBacking::VirtualEmpty),
                thumbnail_path: Set(None),
                thumbnail_processor: Set(None),
                thumbnail_version: Set(None),
                ref_count: Set(1),
                adoptable: Set(Some(true)),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            })
            .on_conflict_do_nothing_on([
                file_blob::Column::Hash,
                file_blob::Column::PolicyId,
                file_blob::Column::Backing,
                file_blob::Column::Adoptable,
            ])
            .exec(db)
            .await
            .map_err(AsterError::from)?;
            if let TryInsertResult::Inserted(result) = inserted {
                return Ok(FindOrCreateBlobResult {
                    model: find_blob_by_id(db, result.last_insert_id).await?,
                    inserted: true,
                });
            }
            if attempt + 1 == FIND_OR_CREATE_BLOB_MAX_ATTEMPTS {
                break;
            }
            wait_to_retry_blob_publication(db, attempt).await;
        }
    }
    Err(AsterError::internal_error(format!(
        "find_or_create_virtual_empty_blob exceeded contention retry budget for policy_id={policy_id}"
    )))
}

async fn find_adoptable_blob<C: ConnectionTrait>(
    db: &C,
    hash: &str,
    policy_id: i64,
    backing: FileBlobBacking,
    attempt: usize,
) -> Result<Option<file_blob::Model>> {
    let query = FileBlob::find()
        .filter(file_blob::Column::Hash.eq(hash))
        .filter(file_blob::Column::PolicyId.eq(policy_id))
        .filter(file_blob::Column::Backing.eq(backing))
        .filter(file_blob::Column::Adoptable.eq(true));
    // The initial MySQL lookup must not gap-lock a missing key before insertion.
    // After a conflict, a locking read sees the winner outside the transaction's
    // repeatable-read snapshot. Sleeping and repeating a plain SELECT cannot.
    let query = match (attempt, db.get_database_backend()) {
        (1.., DbBackend::MySql) => query.for_update_on(DbBackend::MySql),
        _ => query,
    };
    query.one(db).await.map_err(AsterError::from)
}

async fn wait_to_retry_blob_publication<C: ConnectionTrait>(db: &C, attempt: usize) {
    // In MySQL the first locking read, rather than elapsed time, refreshes
    // what the transaction sees after a conflict.
    if attempt != 0 || db.get_database_backend() != DbBackend::MySql {
        tokio::time::sleep(find_or_create_blob_retry_delay(attempt)).await;
    }
}

pub(super) fn find_or_create_blob_retry_delay(attempt: usize) -> std::time::Duration {
    let backoff_ms = FIND_OR_CREATE_BLOB_INITIAL_DELAY_MS.saturating_mul(1_u64 << attempt.min(4));
    std::time::Duration::from_millis(std::cmp::min(backoff_ms, FIND_OR_CREATE_BLOB_MAX_DELAY_MS))
}

/// Loads one blob by id; the error is record-not-found when the row is missing.
pub async fn find_blob_by_id<C: ConnectionTrait>(db: &C, id: i64) -> Result<file_blob::Model> {
    FileBlob::find_by_id(id)
        .one(db)
        .await
        .map_err(AsterError::from)?
        .ok_or_else(|| AsterError::record_not_found(format!("file_blob #{id}")))
}

/// Admin blob listing: applies [`AdminFileBlobFilters`] (including the health classes,
/// which compare the recorded ref count against live files plus non-retired revisions via
/// SQL subqueries), returns the matching page and its total count.
pub async fn find_admin_blobs_paginated(
    db: &DatabaseConnection,
    limit: PageLimit,
    after: Option<(String, i64)>,
    filters: AdminFileBlobFilters<'_>,
) -> Result<CursorPage<file_blob::Model, StringIdCursor>> {
    let mut query = FileBlob::find();
    if let Some(hash) = filters.hash {
        query = query.filter(lower_like_condition(file_blob::Column::Hash, hash));
    }
    if let Some(policy_id) = filters.policy_id {
        query = query.filter(file_blob::Column::PolicyId.eq(policy_id));
    }
    if let Some(storage_path) = filters.storage_path {
        query = query.filter(lower_like_condition(
            file_blob::Column::StoragePath,
            storage_path,
        ));
    }
    if let Some(ref_count_min) = filters.ref_count_min {
        query = query.filter(file_blob::Column::RefCount.gte(ref_count_min));
    }
    if let Some(ref_count_max) = filters.ref_count_max {
        query = query.filter(file_blob::Column::RefCount.lte(ref_count_max));
    }
    if let Some(size_min) = filters.size_min {
        query = query.filter(file_blob::Column::Size.gte(size_min));
    }
    if let Some(size_max) = filters.size_max {
        query = query.filter(file_blob::Column::Size.lte(size_max));
    }
    use crate::api::dto::admin::{AdminFileBlobHashKind, AdminFileBlobHealth};
    use aster_drive_model::entities::{file, file_revision, file_revision_history};
    use sea_orm::sea_query::{Query, SimpleExpr};

    if let Some(user_id) = filters.uploader_user_id {
        query = query.filter(Expr::exists(
            Query::select()
                .expr(Expr::val(1))
                .from(file::Entity)
                .and_where(
                    Expr::col((file::Entity, file::Column::BlobId))
                        .equals((file_blob::Entity, file_blob::Column::Id)),
                )
                .and_where(Expr::col((file::Entity, file::Column::CreatedByUserId)).eq(user_id))
                .to_owned(),
        ));
    }
    if let Some(kind) = filters.hash_kind {
        let content = Expr::cust(content_sha256_sql_condition(
            db.get_database_backend(),
            "file_blobs.hash",
        ));
        query = query.filter(match kind {
            AdminFileBlobHashKind::ContentSha256 => content,
            AdminFileBlobHashKind::Opaque => content.not(),
        });
    }
    if let Some(health) = filters.health {
        let files = Query::select()
            .expr(Expr::col((file::Entity, file::Column::Id)).count())
            .from(file::Entity)
            .and_where(
                Expr::col((file::Entity, file::Column::BlobId))
                    .equals((file_blob::Entity, file_blob::Column::Id)),
            )
            .to_owned();
        let versions = Query::select()
            .expr(Expr::col((file_revision::Entity, file_revision::Column::Id)).count())
            .from(file_revision::Entity)
            .inner_join(
                file_revision_history::Entity,
                Expr::col((file_revision::Entity, file_revision::Column::HistoryId)).equals((
                    file_revision_history::Entity,
                    file_revision_history::Column::Id,
                )),
            )
            .and_where(
                Expr::col((file_revision::Entity, file_revision::Column::BlobId))
                    .equals((file_blob::Entity, file_blob::Column::Id)),
            )
            .and_where(
                Expr::col((file_revision::Entity, file_revision::Column::RetiredAt)).is_null(),
            )
            .and_where(
                Expr::col((
                    file_revision_history::Entity,
                    file_revision_history::Column::CurrentRevisionId,
                ))
                .is_null()
                .or(
                    Expr::col((file_revision::Entity, file_revision::Column::Id)).ne(Expr::col((
                        file_revision_history::Entity,
                        file_revision_history::Column::CurrentRevisionId,
                    ))),
                ),
            )
            .to_owned();
        let actual: SimpleExpr = Expr::SubQuery(
            None,
            Box::new(sea_orm::sea_query::SubQueryStatement::SelectStatement(
                files,
            )),
        )
        .add(Expr::SubQuery(
            None,
            Box::new(sea_orm::sea_query::SubQueryStatement::SelectStatement(
                versions,
            )),
        ));
        let recorded = Expr::col((file_blob::Entity, file_blob::Column::RefCount));
        let not_claimed = recorded
            .clone()
            .ne(super::cleanup::BLOB_CLEANUP_CLAIMED_REF_COUNT);
        let condition = match health {
            AdminFileBlobHealth::CleanupClaimed => sea_orm::Condition::all()
                .add(recorded.eq(super::cleanup::BLOB_CLEANUP_CLAIMED_REF_COUNT)),
            AdminFileBlobHealth::RefCountMismatch => sea_orm::Condition::all()
                .add(not_claimed)
                .add(recorded.ne(actual)),
            AdminFileBlobHealth::Orphan => sea_orm::Condition::all()
                .add(recorded.eq(0))
                .add(actual.eq(0)),
            AdminFileBlobHealth::Healthy => sea_orm::Condition::all()
                .add(not_claimed)
                .add(recorded.clone().eq(actual))
                .add(recorded.ne(0)),
        };
        query = query.filter(condition);
    }
    let query = apply_admin_blob_order(query, filters.sort_by, filters.sort_order);

    let total = query.clone().count(db).await.map_err(AsterError::from)?;
    let query = apply_admin_blob_cursor(query, filters.sort_by, filters.sort_order, after.as_ref())?;
    let items = query
        .limit(limit.overfetch())
        .all(db)
        .await
        .map_err(AsterError::from)?;
    let sort_by = filters.sort_by;
    Ok(CursorPage::from_overfetch(
        items,
        total,
        limit,
        move |blob| StringIdCursor {
            value: admin_blob_cursor_value(blob, sort_by),
            id: blob.id,
        },
    ))
}

fn admin_blob_cursor_value(blob: &file_blob::Model, sort_by: AdminFileBlobSortBy) -> String {
    match sort_by {
        AdminFileBlobSortBy::Id => cursor::encode_cursor_value(&blob.id),
        AdminFileBlobSortBy::Hash => cursor::encode_cursor_value(&blob.hash),
        AdminFileBlobSortBy::Size => cursor::encode_cursor_value(&blob.size),
        AdminFileBlobSortBy::PolicyId => cursor::encode_cursor_value(&blob.policy_id),
        AdminFileBlobSortBy::StoragePath => cursor::encode_cursor_value(&blob.storage_path),
        AdminFileBlobSortBy::RefCount => cursor::encode_cursor_value(&blob.ref_count),
        AdminFileBlobSortBy::CreatedAt => cursor::encode_cursor_value(&blob.created_at),
        AdminFileBlobSortBy::UpdatedAt => cursor::encode_cursor_value(&blob.updated_at),
    }
}

fn apply_admin_blob_cursor(
    query: sea_orm::Select<FileBlob>,
    sort_by: AdminFileBlobSortBy,
    sort_order: SortOrder,
    after: Option<&(String, i64)>,
) -> Result<sea_orm::Select<FileBlob>> {
    let Some((raw, id)) = after else {
        return Ok(query);
    };
    let id = *id;
    let query = match sort_by {
        AdminFileBlobSortBy::Id => {
            let _: i64 = cursor::decode_cursor_value(raw, "admin file blob")?;
            query.filter(cursor::after_id(file_blob::Column::Id, id, sort_order))
        }
        AdminFileBlobSortBy::Hash => {
            let value = cursor::decode_cursor_value::<String>(raw, "admin file blob")?;
            query.filter(cursor::after_value(
                file_blob::Column::Hash,
                file_blob::Column::Id,
                value,
                id,
                sort_order,
            ))
        }
        AdminFileBlobSortBy::Size => {
            let value = cursor::decode_cursor_value::<i64>(raw, "admin file blob")?;
            query.filter(cursor::after_value(
                file_blob::Column::Size,
                file_blob::Column::Id,
                value,
                id,
                sort_order,
            ))
        }
        AdminFileBlobSortBy::PolicyId => {
            let value = cursor::decode_cursor_value::<i64>(raw, "admin file blob")?;
            query.filter(cursor::after_value(
                file_blob::Column::PolicyId,
                file_blob::Column::Id,
                value,
                id,
                sort_order,
            ))
        }
        AdminFileBlobSortBy::StoragePath => {
            let value = cursor::decode_cursor_value::<Option<String>>(raw, "admin file blob")?;
            query.filter(cursor::after_optional_value(
                file_blob::Column::StoragePath,
                file_blob::Column::Id,
                value,
                id,
                sort_order,
            ))
        }
        AdminFileBlobSortBy::RefCount => {
            let value = cursor::decode_cursor_value::<i32>(raw, "admin file blob")?;
            query.filter(cursor::after_value(
                file_blob::Column::RefCount,
                file_blob::Column::Id,
                value,
                id,
                sort_order,
            ))
        }
        AdminFileBlobSortBy::CreatedAt => {
            let value =
                cursor::decode_cursor_value::<chrono::DateTime<Utc>>(raw, "admin file blob")?;
            query.filter(cursor::after_value(
                file_blob::Column::CreatedAt,
                file_blob::Column::Id,
                value,
                id,
                sort_order,
            ))
        }
        AdminFileBlobSortBy::UpdatedAt => {
            let value =
                cursor::decode_cursor_value::<chrono::DateTime<Utc>>(raw, "admin file blob")?;
            query.filter(cursor::after_value(
                file_blob::Column::UpdatedAt,
                file_blob::Column::Id,
                value,
                id,
                sort_order,
            ))
        }
    };
    Ok(query)
}

/// Loads one blob by id under an exclusive row lock so ref-count decisions serialize
/// across workers: `SELECT ... FOR UPDATE` on PostgreSQL/MySQL, a no-op UPDATE on SQLite
/// to take the writer lock before the authoritative read. Fails with record-not-found
/// when the row is missing.
pub async fn lock_blob_by_id<C: ConnectionTrait>(db: &C, id: i64) -> Result<file_blob::Model> {
    if db.get_database_backend() == DbBackend::Sqlite {
        // SQLite has no SELECT FOR UPDATE. Acquire its write lock before
        // reading reference truth, rather than upgrading a stale read snapshot.
        FileBlob::update_many()
            .col_expr(
                file_blob::Column::RefCount,
                Expr::col(file_blob::Column::RefCount),
            )
            .filter(file_blob::Column::Id.eq(id))
            .exec(db)
            .await
            .map_err(AsterError::from)?;
    }
    FileBlob::find_by_id(id)
        .one_for_update(db)
        .await
        .map_err(AsterError::from)?
        .ok_or_else(|| AsterError::record_not_found(format!("file_blob #{id}")))
}

/// 批量查询 blob，返回 id → Model 的映射
pub async fn find_blobs_by_ids<C: ConnectionTrait>(
    db: &C,
    ids: &[i64],
) -> Result<std::collections::HashMap<i64, file_blob::Model>> {
    if ids.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let blobs = FileBlob::find()
        .filter(file_blob::Column::Id.is_in(ids.iter().copied()))
        .all(db)
        .await
        .map_err(AsterError::from)?;
    Ok(blobs.into_iter().map(|b| (b.id, b)).collect())
}

/// 批量扫描 blobs（cursor 分页，id 升序），用于 reconcile 任务
pub async fn find_blobs_paginated<C: ConnectionTrait>(
    db: &C,
    after_id: Option<i64>,
    max_id: Option<i64>,
    limit: u64,
) -> Result<Vec<file_blob::Model>> {
    let mut query = FileBlob::find()
        .order_by_asc(file_blob::Column::Id)
        .limit(limit);
    if let Some(last_id) = after_id {
        query = query.filter(file_blob::Column::Id.gt(last_id));
    }
    if let Some(max_id) = max_id {
        query = query.filter(file_blob::Column::Id.lte(max_id));
    }
    query.all(db).await.map_err(AsterError::from)
}

fn apply_admin_blob_order(
    query: sea_orm::Select<FileBlob>,
    sort_by: AdminFileBlobSortBy,
    sort_order: SortOrder,
) -> sea_orm::Select<FileBlob> {
    match sort_by {
        AdminFileBlobSortBy::Id => order_by_column(query, file_blob::Column::Id, sort_order),
        AdminFileBlobSortBy::Hash => order_by_column_with_id(
            query,
            file_blob::Column::Hash,
            sort_order,
            file_blob::Column::Id,
        ),
        AdminFileBlobSortBy::Size => order_by_column_with_id(
            query,
            file_blob::Column::Size,
            sort_order,
            file_blob::Column::Id,
        ),
        AdminFileBlobSortBy::PolicyId => order_by_column_with_id(
            query,
            file_blob::Column::PolicyId,
            sort_order,
            file_blob::Column::Id,
        ),
        AdminFileBlobSortBy::StoragePath => cursor::order_by_optional_value(
            query,
            file_blob::Column::StoragePath,
            sort_order,
            file_blob::Column::Id,
        ),
        AdminFileBlobSortBy::RefCount => order_by_column_with_id(
            query,
            file_blob::Column::RefCount,
            sort_order,
            file_blob::Column::Id,
        ),
        AdminFileBlobSortBy::CreatedAt => order_by_column_with_id(
            query,
            file_blob::Column::CreatedAt,
            sort_order,
            file_blob::Column::Id,
        ),
        AdminFileBlobSortBy::UpdatedAt => order_by_column_with_id(
            query,
            file_blob::Column::UpdatedAt,
            sort_order,
            file_blob::Column::Id,
        ),
    }
}

pub(super) fn sum_blob_size_as_i64_expr(backend: DbBackend) -> sea_orm::sea_query::SimpleExpr {
    let type_name = match backend {
        DbBackend::Postgres => "bigint",
        DbBackend::MySql => "signed",
        _ => "integer",
    };
    Expr::col(file_blob::Column::Size).sum().cast_as(type_name)
}
