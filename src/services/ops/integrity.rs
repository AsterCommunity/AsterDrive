//! 跨数据库 / 跨存储的一致性审计。
//!
//! 这些检查都不是在线请求路径上的业务逻辑，而是偏运维的“全局事实核对”：
//! 例如配额计数漂移、blob 引用计数漂移、对象存储孤儿文件和目录树损坏。

use std::collections::{HashMap, HashSet};

use async_trait::async_trait;
use chrono::Utc;
use futures::{StreamExt as _, stream};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseConnection, EntityTrait, ExprTrait, JoinType,
    PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, RelationTrait, sea_query::Expr,
};
use serde::Serialize;

use crate::db::repository::{file_repo, revision_repo, team_repo};
use crate::errors::{AsterError, MapAsterErr, Result};
use crate::services::media::processing;
use crate::storage::DriverRegistry;
use aster_drive_model::entities::{
    account_profile::{self, Entity as AccountProfile},
    file::{self, Entity as File},
    file_blob::{self, Entity as FileBlob},
    file_revision::{self, Entity as FileRevision},
    file_revision_history::{self},
    folder::{self, Entity as Folder},
    team::{self, Entity as Team},
    upload_session::{self, Entity as UploadSession},
};
use aster_drive_storage::{StoragePathVisitControl, StoragePathVisitor};

// 审计走全表扫描，但必须控制单批内存占用；因此统一按主键顺序分批拉取。
const INTEGRITY_BATCH_SIZE: u64 = 1_000;

/// Workspace kind a storage usage ledger entry belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StorageOwnerKind {
    /// A user's personal workspace.
    User,
    /// A team workspace.
    Team,
}

/// One owner whose recorded storage usage no longer matches the derived total.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StorageUsageDrift {
    /// Workspace kind the drifted usage belongs to.
    pub owner_kind: StorageOwnerKind,
    /// User or team ID the drift was found on, per `owner_kind`.
    pub owner_id: i64,
    /// Bytes recorded on the owner row.
    pub recorded_bytes: i64,
    /// Bytes derived from live files plus non-current revisions.
    pub actual_bytes: i64,
    /// `actual_bytes - recorded_bytes`; may be negative.
    pub delta_bytes: i64,
}

/// One blob whose stored reference count disagrees with the derived total.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BlobRefCountDrift {
    /// Blob the drift was found on.
    pub blob_id: i64,
    /// Storage policy the blob belongs to.
    pub policy_id: i64,
    /// Physical storage path, `None` for virtual empty blobs.
    pub storage_path: Option<String>,
    /// Reference count persisted on the blob row.
    pub recorded_ref_count: i32,
    /// Reference count derived from file and revision references.
    pub actual_ref_count: i64,
}

/// One violation of the revision ledger invariants checked by [`audit_revision_ledger`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RevisionLedgerIssue {
    /// File the issue belongs to; `None` when detached history rows are involved.
    pub file_id: Option<i64>,
    /// Revision history row involved; `0` when no history row exists.
    pub history_id: i64,
    /// Revision involved, when the issue is tied to one specific revision.
    pub revision_id: Option<i64>,
    /// Human-readable description of the violated invariant.
    pub detail: String,
}

/// One stored object that diverges from the blob ledger.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BlobObjectIssue {
    /// Storage policy owning the object.
    pub policy_id: i64,
    /// Physical object path in the storage backend.
    pub path: String,
    /// Blob the object belongs to; `None` for untracked objects.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blob_id: Option<i64>,
}

/// One stored thumbnail object no longer covered by any blob's expected cache paths.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ThumbnailIssue {
    /// Storage policy owning the orphan thumbnail.
    pub policy_id: i64,
    /// Physical thumbnail object path in the storage backend.
    pub path: String,
}

/// Kind of folder hierarchy corruption found by the ancestry audit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FolderTreeIssueKind {
    /// The folder references a parent row that no longer exists.
    MissingParent,
    /// The folder's parent belongs to another user or team workspace.
    CrossScopeParent,
    /// The folder's parent chain loops back on itself.
    Cycle,
}

/// One folder hierarchy problem with enough context to locate the offending row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FolderTreeIssue {
    /// Corruption category found.
    pub kind: FolderTreeIssueKind,
    /// Folder the issue was found on.
    pub folder_id: i64,
    /// Parent folder involved, `None` for cycle findings.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<i64>,
    /// Human-readable description including the affected identifiers.
    pub detail: String,
}

/// Aggregate result of a storage object audit, keeping totals exact and
/// samples bounded by the configured finding limit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Default)]
pub struct StorageObjectAudit {
    /// IDs of the storage policies the audit covered, in scan order.
    pub scanned_policy_ids: Vec<i64>,
    /// Policies audited to completion (list-capable driver and all passes done).
    pub completed_policies: usize,
    /// Policies whose scan could not run or stopped early; every other policy
    /// is still scanned.
    pub failed_policies: Vec<StoragePolicyScanFailure>,
    /// Blob rows checked for the existence of their stored objects.
    pub scanned_blob_records: usize,
    /// Physical objects visited by the path scan across all policies.
    pub scanned_objects: usize,
    /// Objects skipped by convention (e.g. staging paths).
    pub ignored_paths: usize,
    /// Largest number of object paths held between database lookups.
    pub peak_path_batch: usize,
    /// Exact number of blobs whose stored objects are missing.
    pub missing_blob_objects_total: usize,
    /// Exact number of stored objects not covered by any blob, session or
    /// derivative cache path.
    pub untracked_objects_total: usize,
    /// Exact number of orphan thumbnails found.
    pub orphan_thumbnails_total: usize,
    /// `true` when any sample list was truncated by the finding limit.
    pub findings_truncated: bool,
    /// Sampled blobs whose stored objects are missing.
    pub missing_blob_objects: Vec<BlobObjectIssue>,
    /// Sampled objects not covered by the blob ledger.
    pub untracked_objects: Vec<BlobObjectIssue>,
    /// Sampled orphan thumbnails.
    pub orphan_thumbnails: Vec<ThumbnailIssue>,
}

/// Why one storage policy could not be scanned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StoragePolicyScanFailureKind {
    /// A connector credential is stored for the policy, but it could not be
    /// loaded or decrypted (for example the master key does not match).
    CredentialUnavailable,
    /// The storage driver could not be built, e.g. the policy needs a
    /// credential and none is stored, or its configuration is invalid.
    DriverUnavailable,
    /// The driver was built, but checking or listing objects failed.
    ScanFailed,
}

/// One storage policy that the audit could not scan to completion. Findings
/// recorded for it before the failure stay in the report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StoragePolicyScanFailure {
    /// Storage policy that failed.
    pub policy_id: i64,
    /// Stage that failed.
    pub kind: StoragePolicyScanFailureKind,
    /// The error, as displayed (error type and message).
    pub message: String,
}

impl StoragePolicyScanFailure {
    fn new(policy_id: i64, kind: StoragePolicyScanFailureKind, error: &AsterError) -> Self {
        Self {
            policy_id,
            kind,
            message: error.to_string(),
        }
    }
}

/// A single storage audit finding, fanned out to the sink before sampling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StorageObjectFinding {
    /// A blob's stored object is missing from the backend.
    MissingBlob(BlobObjectIssue),
    /// A stored object is not covered by any blob, session or derivative path.
    UntrackedObject(BlobObjectIssue),
    /// A stored thumbnail is not an expected cache path of any blob.
    OrphanThumbnail(ThumbnailIssue),
}

/// Receives every storage audit finding as it is detected, in addition to the
/// sampled report; used to stream findings out without keeping them in memory.
pub trait StorageObjectFindingSink: Send {
    /// Records one finding; failing aborts the audit.
    fn record(&mut self, finding: StorageObjectFinding) -> Result<()>;
}

/// Remembers a sink failure, so the audit can abort on it instead of
/// reporting it as a failure of the policy being scanned.
struct AbortingFindingSink<'sink> {
    inner: &'sink mut dyn StorageObjectFindingSink,
    error: Option<AsterError>,
}

impl StorageObjectFindingSink for AbortingFindingSink<'_> {
    fn record(&mut self, finding: StorageObjectFinding) -> Result<()> {
        self.inner
            .record(finding)
            .inspect_err(|error| self.error = Some(error.clone()))
    }
}

struct NoopStorageObjectFindingSink;

impl StorageObjectFindingSink for NoopStorageObjectFindingSink {
    fn record(&mut self, _finding: StorageObjectFinding) -> Result<()> {
        Ok(())
    }
}

/// Exact finding count paired with a bounded list of retained samples.
#[derive(Debug, Clone, Serialize)]
pub struct AuditFindingSummary<T> {
    /// Total findings observed, independent of the sample limit.
    pub total: usize,
    /// First findings retained, at most the configured sample limit.
    pub samples: Vec<T>,
}

impl<T> AuditFindingSummary<T> {
    fn new() -> Self {
        Self {
            total: 0,
            samples: Vec::new(),
        }
    }

    fn record(&mut self, value: T, limit: usize) {
        self.total = self.total.saturating_add(1);
        if self.samples.len() < limit {
            self.samples.push(value);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum StorageOwner {
    User(i64),
    Team(i64),
}

#[derive(Clone, Copy)]
struct FolderNode {
    parent_id: Option<i64>,
    owner_user_id: Option<i64>,
    team_id: Option<i64>,
}

const STORAGE_AUDIT_PATH_BATCH_SIZE: usize = 256;

struct StorageAuditVisitor<'db, 'report, 'sink, C: ConnectionTrait> {
    db: &'db C,
    policy_id: i64,
    thumbnail_max_dimension: u32,
    image_preview_max_dimension: u32,
    finding_limit: Option<usize>,
    report: &'report mut StorageObjectAudit,
    pending_paths: Vec<String>,
    sink: &'sink mut dyn StorageObjectFindingSink,
}

fn record_finding<T>(items: &mut Vec<T>, total: &mut usize, value: T, limit: Option<usize>) {
    *total = (*total).saturating_add(1);
    if limit.is_none_or(|limit| items.len() < limit) {
        items.push(value);
    }
}

impl<'db, 'report, 'sink, C: ConnectionTrait + Sync> StorageAuditVisitor<'db, 'report, 'sink, C> {
    async fn flush(&mut self) -> aster_drive_storage::Result<()> {
        if self.pending_paths.is_empty() {
            return Ok(());
        }
        let paths = std::mem::take(&mut self.pending_paths);
        let tracked_blobs = FileBlob::find()
            .filter(file_blob::Column::PolicyId.eq(self.policy_id))
            .filter(file_blob::Column::StoragePath.is_in(paths.iter().cloned()))
            .all(self.db)
            .await
            .map_aster_err(AsterError::database_operation)
            .map_err(|error| {
                aster_drive_storage::storage_driver_error(
                    aster_drive_storage::StorageErrorKind::Transient,
                    error.to_string(),
                )
            })?
            .into_iter()
            .filter_map(|blob| {
                blob.storage_path.as_ref().map(|path| {
                    (
                        path.clone(),
                        (blob.id, blob.hash.clone(), blob.is_virtual_empty()),
                    )
                })
            })
            .collect::<HashMap<_, _>>();
        let tracked_temp_paths = UploadSession::find()
            .select_only()
            .column(upload_session::Column::ObjectTempKey)
            .filter(upload_session::Column::PolicyId.eq(self.policy_id))
            .filter(upload_session::Column::ObjectTempKey.is_in(paths.iter().cloned()))
            .into_tuple::<Option<String>>()
            .all(self.db)
            .await
            .map_aster_err(AsterError::database_operation)
            .map_err(|error| {
                aster_drive_storage::storage_driver_error(
                    aster_drive_storage::StorageErrorKind::Transient,
                    error.to_string(),
                )
            })?
            .into_iter()
            .flatten()
            .collect::<HashSet<_>>();
        let hashes = paths
            .iter()
            .filter_map(|path| {
                path.rsplit('/')
                    .next()
                    .and_then(|name| name.strip_suffix(".webp"))
                    .filter(|hash| hash.len() >= 4)
                    .map(ToOwned::to_owned)
            })
            .collect::<Vec<_>>();
        let derivative_blobs = if hashes.is_empty() {
            Vec::new()
        } else {
            FileBlob::find()
                .filter(file_blob::Column::PolicyId.eq(self.policy_id))
                .filter(file_blob::Column::Hash.is_in(hashes))
                .all(self.db)
                .await
                .map_aster_err(AsterError::database_operation)
                .map_err(|error| {
                    aster_drive_storage::storage_driver_error(
                        aster_drive_storage::StorageErrorKind::Transient,
                        error.to_string(),
                    )
                })?
        };

        for path in paths {
            if tracked_blobs.contains_key(&path) || tracked_temp_paths.contains(&path) {
                continue;
            }
            let hash = path
                .rsplit('/')
                .next()
                .and_then(|name| name.strip_suffix(".webp"));
            if aster_drive_storage::object_path::is_thumbnail_path(&path) {
                let tracked = hash.is_some_and(|hash| {
                    derivative_blobs.iter().any(|blob| {
                        !blob.is_virtual_empty()
                            && blob.hash == hash
                            && processing::known_thumbnail_cache_paths(
                                hash,
                                self.thumbnail_max_dimension,
                            )
                            .iter()
                            .any(|expected| expected == &path)
                    })
                });
                if tracked {
                    continue;
                }
                let finding = ThumbnailIssue {
                    policy_id: self.policy_id,
                    path,
                };
                self.sink
                    .record(StorageObjectFinding::OrphanThumbnail(finding.clone()))?;
                record_finding(
                    &mut self.report.orphan_thumbnails,
                    &mut self.report.orphan_thumbnails_total,
                    finding,
                    self.finding_limit,
                );
                continue;
            }
            if aster_drive_storage::object_path::is_image_preview_path(&path) {
                let tracked = hash.is_some_and(|hash| {
                    derivative_blobs.iter().any(|blob| {
                        !blob.is_virtual_empty()
                            && blob.hash == hash
                            && processing::known_image_preview_cache_paths(
                                hash,
                                self.image_preview_max_dimension,
                            )
                            .iter()
                            .any(|expected| expected == &path)
                    })
                });
                if tracked {
                    continue;
                }
            }
            let finding = BlobObjectIssue {
                policy_id: self.policy_id,
                path,
                blob_id: None,
            };
            self.sink
                .record(StorageObjectFinding::UntrackedObject(finding.clone()))?;
            record_finding(
                &mut self.report.untracked_objects,
                &mut self.report.untracked_objects_total,
                finding,
                self.finding_limit,
            );
        }
        self.report.findings_truncated = self.report.missing_blob_objects.len()
            < self.report.missing_blob_objects_total
            || self.report.untracked_objects.len() < self.report.untracked_objects_total
            || self.report.orphan_thumbnails.len() < self.report.orphan_thumbnails_total;
        Ok(())
    }
}

#[async_trait]
impl<C: ConnectionTrait + Sync> StoragePathVisitor for StorageAuditVisitor<'_, '_, '_, C> {
    async fn visit_path(
        &mut self,
        path: String,
    ) -> aster_drive_storage::Result<StoragePathVisitControl> {
        self.report.scanned_objects += 1;
        if path.starts_with(".staging/") {
            self.report.ignored_paths += 1;
            return Ok(StoragePathVisitControl::Continue);
        }
        self.pending_paths.push(path);
        self.report.peak_path_batch = self.report.peak_path_batch.max(self.pending_paths.len());
        if self.pending_paths.len() >= STORAGE_AUDIT_PATH_BATCH_SIZE {
            self.flush().await?;
        }
        Ok(StoragePathVisitControl::Continue)
    }
}

fn add_usage(
    total_by_owner: &mut HashMap<StorageOwner, i64>,
    owner: StorageOwner,
    bytes: i64,
) -> Result<()> {
    let entry = total_by_owner.entry(owner).or_insert(0);
    *entry = entry.checked_add(bytes).ok_or_else(|| {
        AsterError::internal_error(format!(
            "storage usage overflow while accumulating owner {:?}",
            owner
        ))
    })?;
    Ok(())
}

async fn load_actual_storage_usage_for_owners<C: ConnectionTrait>(
    db: &C,
    owners: &[StorageOwner],
) -> Result<HashMap<StorageOwner, i64>> {
    let user_ids = owners
        .iter()
        .filter_map(|owner| match owner {
            StorageOwner::User(id) => Some(*id),
            StorageOwner::Team(_) => None,
        })
        .collect::<Vec<_>>();
    let team_ids = owners
        .iter()
        .filter_map(|owner| match owner {
            StorageOwner::User(_) => None,
            StorageOwner::Team(id) => Some(*id),
        })
        .collect::<Vec<_>>();
    let sum_type = match db.get_database_backend() {
        sea_orm::DbBackend::Postgres => "bigint",
        sea_orm::DbBackend::MySql => "signed",
        sea_orm::DbBackend::Sqlite | _ => "integer",
    };
    let mut totals = HashMap::with_capacity(owners.len());

    if !user_ids.is_empty() {
        let rows = File::find()
            .select_only()
            .column(file::Column::OwnerUserId)
            .column_as(
                Expr::col(file::Column::Size).sum().cast_as(sum_type),
                "total",
            )
            .filter(file::Column::OwnerUserId.is_in(user_ids.iter().copied()))
            .filter(file::Column::TeamId.is_null())
            .group_by(file::Column::OwnerUserId)
            .into_tuple::<(Option<i64>, Option<i64>)>()
            .all(db)
            .await
            .map_aster_err(AsterError::database_operation)?;
        for (owner_id, total) in rows {
            if let Some(owner_id) = owner_id {
                totals.insert(StorageOwner::User(owner_id), total.unwrap_or(0));
            }
        }

        let rows = FileRevision::find()
            .join(JoinType::InnerJoin, file_revision::Relation::History.def())
            .join(
                JoinType::InnerJoin,
                file_revision_history::Relation::File.def(),
            )
            .select_only()
            .column(file::Column::OwnerUserId)
            .column_as(
                Expr::col(file_revision::Column::LogicalSize)
                    .sum()
                    .cast_as(sum_type),
                "total",
            )
            .filter(file::Column::OwnerUserId.is_in(user_ids.iter().copied()))
            .filter(file::Column::TeamId.is_null())
            .filter(file_revision::Column::RetiredAt.is_null())
            .filter(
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
            .group_by(file::Column::OwnerUserId)
            .into_tuple::<(Option<i64>, Option<i64>)>()
            .all(db)
            .await
            .map_aster_err(AsterError::database_operation)?;
        for (owner_id, total) in rows {
            if let Some(owner_id) = owner_id {
                add_usage(
                    &mut totals,
                    StorageOwner::User(owner_id),
                    total.unwrap_or(0),
                )?;
            }
        }
    }

    if !team_ids.is_empty() {
        let rows = File::find()
            .select_only()
            .column(file::Column::TeamId)
            .column_as(
                Expr::col(file::Column::Size).sum().cast_as(sum_type),
                "total",
            )
            .filter(file::Column::TeamId.is_in(team_ids.iter().copied()))
            .group_by(file::Column::TeamId)
            .into_tuple::<(Option<i64>, Option<i64>)>()
            .all(db)
            .await
            .map_aster_err(AsterError::database_operation)?;
        for (owner_id, total) in rows {
            if let Some(owner_id) = owner_id {
                totals.insert(StorageOwner::Team(owner_id), total.unwrap_or(0));
            }
        }

        let rows = FileRevision::find()
            .join(JoinType::InnerJoin, file_revision::Relation::History.def())
            .join(
                JoinType::InnerJoin,
                file_revision_history::Relation::File.def(),
            )
            .select_only()
            .column(file::Column::TeamId)
            .column_as(
                Expr::col(file_revision::Column::LogicalSize)
                    .sum()
                    .cast_as(sum_type),
                "total",
            )
            .filter(file::Column::TeamId.is_in(team_ids.iter().copied()))
            .filter(file_revision::Column::RetiredAt.is_null())
            .filter(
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
            .group_by(file::Column::TeamId)
            .into_tuple::<(Option<i64>, Option<i64>)>()
            .all(db)
            .await
            .map_aster_err(AsterError::database_operation)?;
        for (owner_id, total) in rows {
            if let Some(owner_id) = owner_id {
                add_usage(
                    &mut totals,
                    StorageOwner::Team(owner_id),
                    total.unwrap_or(0),
                )?;
            }
        }
    }

    Ok(totals)
}

/// Recomputes user and team storage usage and returns every owner whose
/// recorded total drifted from the derived value.
pub async fn audit_storage_usage<C: ConnectionTrait>(db: &C) -> Result<Vec<StorageUsageDrift>> {
    Ok(audit_storage_usage_with_limit(db, usize::MAX)
        .await?
        .samples)
}

/// Bounded-sample variant of [`audit_storage_usage`]: totals stay exact while
/// at most `sample_limit` drift samples are retained in memory.
pub async fn audit_storage_usage_with_limit<C: ConnectionTrait>(
    db: &C,
    sample_limit: usize,
) -> Result<AuditFindingSummary<StorageUsageDrift>> {
    let mut drifts = AuditFindingSummary::new();

    let mut last_user_id = None;
    loop {
        let mut query = AccountProfile::find()
            .select_only()
            .column(account_profile::Column::Id)
            .column(account_profile::Column::StorageUsed)
            .order_by_asc(account_profile::Column::Id)
            .limit(INTEGRITY_BATCH_SIZE);
        if let Some(id) = last_user_id {
            query = query.filter(account_profile::Column::Id.gt(id));
        }
        let rows = query
            .into_tuple::<(i64, i64)>()
            .all(db)
            .await
            .map_aster_err(AsterError::database_operation)?;
        if rows.is_empty() {
            break;
        }
        last_user_id = rows.last().map(|(id, _)| *id);
        let owners = rows
            .iter()
            .map(|(id, _)| StorageOwner::User(*id))
            .collect::<Vec<_>>();
        let actual_usage = load_actual_storage_usage_for_owners(db, &owners).await?;
        for (id, recorded_bytes) in rows {
            let actual_bytes = actual_usage
                .get(&StorageOwner::User(id))
                .copied()
                .unwrap_or(0);
            if recorded_bytes != actual_bytes {
                drifts.record(
                    StorageUsageDrift {
                        owner_kind: StorageOwnerKind::User,
                        owner_id: id,
                        recorded_bytes,
                        actual_bytes,
                        delta_bytes: actual_bytes.saturating_sub(recorded_bytes),
                    },
                    sample_limit,
                );
            }
        }
    }

    let mut last_team_id = None;
    loop {
        let mut query = Team::find()
            .select_only()
            .column(team::Column::Id)
            .column(team::Column::StorageUsed)
            .order_by_asc(team::Column::Id)
            .limit(INTEGRITY_BATCH_SIZE);
        if let Some(id) = last_team_id {
            query = query.filter(team::Column::Id.gt(id));
        }
        let rows = query
            .into_tuple::<(i64, i64)>()
            .all(db)
            .await
            .map_aster_err(AsterError::database_operation)?;
        if rows.is_empty() {
            break;
        }
        last_team_id = rows.last().map(|(id, _)| *id);
        let owners = rows
            .iter()
            .map(|(id, _)| StorageOwner::Team(*id))
            .collect::<Vec<_>>();
        let actual_usage = load_actual_storage_usage_for_owners(db, &owners).await?;
        for (id, recorded_bytes) in rows {
            let actual_bytes = actual_usage
                .get(&StorageOwner::Team(id))
                .copied()
                .unwrap_or(0);
            if recorded_bytes != actual_bytes {
                drifts.record(
                    StorageUsageDrift {
                        owner_kind: StorageOwnerKind::Team,
                        owner_id: id,
                        recorded_bytes,
                        actual_bytes,
                        delta_bytes: actual_bytes.saturating_sub(recorded_bytes),
                    },
                    sample_limit,
                );
            }
        }
    }

    Ok(drifts)
}

/// Checks the cross-table invariants that database FKs cannot express portably:
/// one live history/head per file, a matching files projection, and local
/// predecessor links.
pub async fn audit_revision_ledger<C: ConnectionTrait>(db: &C) -> Result<Vec<RevisionLedgerIssue>> {
    Ok(audit_revision_ledger_with_limit(db, usize::MAX)
        .await?
        .samples)
}

/// Bounded-sample variant of [`audit_revision_ledger`]: totals stay exact
/// while at most `sample_limit` issue samples are retained in memory.
pub async fn audit_revision_ledger_with_limit<C: ConnectionTrait>(
    db: &C,
    sample_limit: usize,
) -> Result<AuditFindingSummary<RevisionLedgerIssue>> {
    let mut issues = AuditFindingSummary::new();

    let mut after_file_id = None;
    loop {
        let mut query = File::find()
            .order_by_asc(file::Column::Id)
            .limit(INTEGRITY_BATCH_SIZE);
        if let Some(id) = after_file_id {
            query = query.filter(file::Column::Id.gt(id));
        }
        let files = query
            .all(db)
            .await
            .map_aster_err(AsterError::database_operation)?;
        if files.is_empty() {
            break;
        }
        after_file_id = files.last().map(|file| file.id);
        let file_ids = files.iter().map(|file| file.id).collect::<Vec<_>>();
        let histories = file_revision_history::Entity::find()
            .filter(file_revision_history::Column::FileId.is_in(file_ids))
            .all(db)
            .await
            .map_aster_err(AsterError::database_operation)?;
        let mut histories_by_file = HashMap::<i64, Vec<_>>::new();
        for history in histories {
            if let Some(file_id) = history.file_id {
                histories_by_file.entry(file_id).or_default().push(history);
            }
        }
        let current_ids = histories_by_file
            .values()
            .flatten()
            .filter_map(|history| history.current_revision_id)
            .collect::<Vec<_>>();
        let current_revisions = FileRevision::find()
            .filter(file_revision::Column::Id.is_in(current_ids))
            .all(db)
            .await
            .map_aster_err(AsterError::database_operation)?
            .into_iter()
            .map(|revision| (revision.id, revision))
            .collect::<HashMap<_, _>>();

        for file in files {
            let Some(matching_histories) = histories_by_file.get(&file.id) else {
                issues.record(
                    RevisionLedgerIssue {
                        file_id: Some(file.id),
                        history_id: 0,
                        revision_id: None,
                        detail: "live file has no revision history".to_string(),
                    },
                    sample_limit,
                );
                continue;
            };
            let Some(history) = matching_histories.first() else {
                continue;
            };
            if matching_histories.len() != 1 {
                issues.record(
                    RevisionLedgerIssue {
                        file_id: Some(file.id),
                        history_id: history.id,
                        revision_id: None,
                        detail: format!(
                            "live file has {} revision histories",
                            matching_histories.len()
                        ),
                    },
                    sample_limit,
                );
                continue;
            }
            let Some(current_id) = history.current_revision_id else {
                issues.record(
                    RevisionLedgerIssue {
                        file_id: Some(file.id),
                        history_id: history.id,
                        revision_id: None,
                        detail: "live history has no current revision".to_string(),
                    },
                    sample_limit,
                );
                continue;
            };
            let Some(current) = current_revisions.get(&current_id) else {
                issues.record(
                    RevisionLedgerIssue {
                        file_id: Some(file.id),
                        history_id: history.id,
                        revision_id: Some(current_id),
                        detail: "history current pointer is dangling".to_string(),
                    },
                    sample_limit,
                );
                continue;
            };
            if current.history_id != history.id || current.retired_at.is_some() {
                issues.record(
                    RevisionLedgerIssue {
                        file_id: Some(file.id),
                        history_id: history.id,
                        revision_id: Some(current.id),
                        detail:
                            "history current pointer targets another history or retired revision"
                                .to_string(),
                    },
                    sample_limit,
                );
            }
            if current.blob_id != Some(file.blob_id)
                || file.size != current.logical_size
                || current.mime_type.as_deref() != Some(file.mime_type.as_str())
            {
                issues.record(
                    RevisionLedgerIssue {
                        file_id: Some(file.id),
                        history_id: history.id,
                        revision_id: Some(current.id),
                        detail: "files projection does not match current revision".to_string(),
                    },
                    sample_limit,
                );
            }
        }
    }

    let mut after_history_id = None;
    loop {
        let mut query = file_revision_history::Entity::find()
            .filter(file_revision_history::Column::FileId.is_not_null())
            .filter(file_revision_history::Column::RetiredAt.is_null())
            .order_by_asc(file_revision_history::Column::Id)
            .limit(INTEGRITY_BATCH_SIZE);
        if let Some(id) = after_history_id {
            query = query.filter(file_revision_history::Column::Id.gt(id));
        }
        let histories = query
            .all(db)
            .await
            .map_aster_err(AsterError::database_operation)?;
        if histories.is_empty() {
            break;
        }
        after_history_id = histories.last().map(|history| history.id);
        let history_ids = histories
            .iter()
            .map(|history| history.id)
            .collect::<Vec<_>>();
        let histories_by_id = histories
            .into_iter()
            .map(|history| (history.id, history))
            .collect::<HashMap<_, _>>();
        let mut after_revision_id = None;
        loop {
            let mut revision_query = FileRevision::find()
                .filter(file_revision::Column::HistoryId.is_in(history_ids.iter().copied()))
                .filter(file_revision::Column::RetiredAt.is_null())
                .order_by_asc(file_revision::Column::Id)
                .limit(INTEGRITY_BATCH_SIZE);
            if let Some(id) = after_revision_id {
                revision_query = revision_query.filter(file_revision::Column::Id.gt(id));
            }
            let revisions = revision_query
                .all(db)
                .await
                .map_aster_err(AsterError::database_operation)?;
            if revisions.is_empty() {
                break;
            }
            after_revision_id = revisions.last().map(|revision| revision.id);
            let predecessor_ids = revisions
                .iter()
                .filter_map(|revision| revision.predecessor_revision_id)
                .collect::<Vec<_>>();
            let predecessors = FileRevision::find()
                .filter(file_revision::Column::Id.is_in(predecessor_ids))
                .all(db)
                .await
                .map_aster_err(AsterError::database_operation)?
                .into_iter()
                .map(|revision| (revision.id, revision))
                .collect::<HashMap<_, _>>();
            for revision in revisions {
                let Some(history) = histories_by_id.get(&revision.history_id) else {
                    continue;
                };
                if let Some(predecessor_id) = revision.predecessor_revision_id {
                    match predecessors.get(&predecessor_id) {
                        Some(predecessor) if predecessor.history_id == history.id => {}
                        Some(_) => issues.record(
                            RevisionLedgerIssue {
                                file_id: history.file_id,
                                history_id: history.id,
                                revision_id: Some(revision.id),
                                detail: "predecessor points to another history".to_string(),
                            },
                            sample_limit,
                        ),
                        None => issues.record(
                            RevisionLedgerIssue {
                                file_id: history.file_id,
                                history_id: history.id,
                                revision_id: Some(revision.id),
                                detail: "predecessor pointer is dangling".to_string(),
                            },
                            sample_limit,
                        ),
                    }
                }
            }
        }
    }
    Ok(issues)
}

/// Recount one suspected drift after acquiring the same owner row lock used by charges.
async fn reconcile_storage_owner(db: &DatabaseConnection, owner: StorageOwner) -> Result<bool> {
    aster_forge_db::transaction::with_transaction(db, async |txn| {
        let recorded = match owner {
            StorageOwner::User(id) => {
                crate::db::repository::account_profile_repo::lock_storage_used(txn, id).await?
            }
            StorageOwner::Team(id) => team_repo::lock_storage_used(txn, id).await?,
        };
        let Some(recorded) = recorded else {
            return Ok(false);
        };
        let actual = load_actual_storage_usage_for_owners(txn, &[owner])
            .await?
            .get(&owner)
            .copied()
            .unwrap_or(0);
        if recorded == actual {
            return Ok(false);
        }
        match owner {
            StorageOwner::User(id) => {
                crate::db::repository::account_profile_repo::set_storage_used(txn, id, actual)
                    .await?
            }
            StorageOwner::Team(id) => team_repo::set_storage_used(txn, id, actual).await?,
        }
        Ok(true)
    })
    .await
}

/// Reconciles drifted storage usage for every user and team. Each suspected
/// drift is re-counted under the same owner row lock used by charges, so only
/// real drift is written back; returns how many owners were corrected.
pub async fn repair_storage_usage(db: &DatabaseConnection) -> Result<usize> {
    let mut fixed = 0_usize;
    let mut last_user_id = None;
    loop {
        let mut query = AccountProfile::find()
            .select_only()
            .column(account_profile::Column::Id)
            .column(account_profile::Column::StorageUsed)
            .order_by_asc(account_profile::Column::Id)
            .limit(INTEGRITY_BATCH_SIZE);
        if let Some(id) = last_user_id {
            query = query.filter(account_profile::Column::Id.gt(id));
        }
        let rows = query
            .into_tuple::<(i64, i64)>()
            .all(db)
            .await
            .map_aster_err(AsterError::database_operation)?;
        if rows.is_empty() {
            break;
        }
        last_user_id = rows.last().map(|(id, _)| *id);
        let owners = rows
            .iter()
            .map(|(id, _)| StorageOwner::User(*id))
            .collect::<Vec<_>>();
        let actual = load_actual_storage_usage_for_owners(db, &owners).await?;
        for (id, recorded) in rows {
            let actual_bytes = actual.get(&StorageOwner::User(id)).copied().unwrap_or(0);
            if recorded != actual_bytes
                && reconcile_storage_owner(db, StorageOwner::User(id)).await?
            {
                fixed = fixed.saturating_add(1);
            }
        }
    }

    let mut last_team_id = None;
    loop {
        let mut query = Team::find()
            .select_only()
            .column(team::Column::Id)
            .column(team::Column::StorageUsed)
            .order_by_asc(team::Column::Id)
            .limit(INTEGRITY_BATCH_SIZE);
        if let Some(id) = last_team_id {
            query = query.filter(team::Column::Id.gt(id));
        }
        let rows = query
            .into_tuple::<(i64, i64)>()
            .all(db)
            .await
            .map_aster_err(AsterError::database_operation)?;
        if rows.is_empty() {
            break;
        }
        last_team_id = rows.last().map(|(id, _)| *id);
        let owners = rows
            .iter()
            .map(|(id, _)| StorageOwner::Team(*id))
            .collect::<Vec<_>>();
        let actual = load_actual_storage_usage_for_owners(db, &owners).await?;
        for (id, recorded) in rows {
            let actual_bytes = actual.get(&StorageOwner::Team(id)).copied().unwrap_or(0);
            if recorded != actual_bytes
                && reconcile_storage_owner(db, StorageOwner::Team(id)).await?
            {
                fixed = fixed.saturating_add(1);
            }
        }
    }
    Ok(fixed)
}

/// Computes reference counts for one bounded blob page.
///
/// Both `doctor --deep` and the admin blob-maintenance task use this helper so
/// neither path needs to materialize the reference truth for the whole instance.
pub(crate) async fn actual_blob_ref_counts_for_blobs<C: ConnectionTrait>(
    db: &C,
    blob_ids: &[i64],
) -> Result<HashMap<i64, i64>> {
    if blob_ids.is_empty() {
        return Ok(HashMap::new());
    }

    let file_refs = file_repo::count_blob_refs_from_files_for_blobs(db, blob_ids).await?;
    let revision_refs = revision_repo::count_non_current_blob_refs_for_blobs(db, blob_ids).await?;
    let mut actual = HashMap::with_capacity(blob_ids.len());
    for blob_id in blob_ids {
        let file_count = file_refs.get(blob_id).copied().unwrap_or(0);
        let revision_count = revision_refs.get(blob_id).copied().unwrap_or(0);
        let total = file_count.checked_add(revision_count).ok_or_else(|| {
            AsterError::internal_error("blob ref count overflow during integrity audit")
        })?;
        actual.insert(*blob_id, total);
    }
    Ok(actual)
}

/// Compares stored blob reference counts against the derived totals and
/// returns every blob that drifted.
pub async fn audit_blob_ref_counts<C: ConnectionTrait>(
    db: &C,
    policy_id: Option<i64>,
) -> Result<Vec<BlobRefCountDrift>> {
    Ok(audit_blob_ref_counts_with_limit(db, policy_id, usize::MAX)
        .await?
        .samples)
}

/// Bounded-sample variant of [`audit_blob_ref_counts`]: totals stay exact
/// while at most `sample_limit` drift samples are retained in memory.
pub async fn audit_blob_ref_counts_with_limit<C: ConnectionTrait>(
    db: &C,
    policy_id: Option<i64>,
    sample_limit: usize,
) -> Result<AuditFindingSummary<BlobRefCountDrift>> {
    let mut drifts = AuditFindingSummary::new();
    let mut last_blob_id: Option<i64> = None;
    loop {
        let mut query = FileBlob::find()
            .order_by_asc(file_blob::Column::Id)
            .limit(INTEGRITY_BATCH_SIZE);
        if let Some(last_blob_id_value) = last_blob_id {
            query = query.filter(file_blob::Column::Id.gt(last_blob_id_value));
        }
        if let Some(policy_id) = policy_id {
            query = query.filter(file_blob::Column::PolicyId.eq(policy_id));
        }

        let blobs = query
            .all(db)
            .await
            .map_aster_err(AsterError::database_operation)?;
        if blobs.is_empty() {
            break;
        }
        last_blob_id = blobs.last().map(|blob| blob.id);

        let blob_ids = blobs.iter().map(|blob| blob.id).collect::<Vec<_>>();
        let actual_ref_counts = actual_blob_ref_counts_for_blobs(db, &blob_ids).await?;

        for blob in blobs {
            let actual_ref_count = actual_ref_counts.get(&blob.id).copied().unwrap_or(0);
            if i64::from(blob.ref_count) != actual_ref_count {
                drifts.record(
                    BlobRefCountDrift {
                        blob_id: blob.id,
                        policy_id: blob.policy_id,
                        storage_path: blob.storage_path,
                        recorded_ref_count: blob.ref_count,
                        actual_ref_count,
                    },
                    sample_limit,
                );
            }
        }
    }

    Ok(drifts)
}

/// Reconciles one blob against reference truth while excluding concurrent adoption and cleanup.
#[derive(Clone, Copy)]
pub(crate) enum BlobReconcileIntent {
    /// Rewrite a drifted count; claimed rows are left alone.
    Repair,
    /// Acquire the right to delete the generation: claim an unreferenced row
    /// (`0 -> -1`) or renew a stale claim, both only after the locked recount
    /// finds no live reference. Returns `Some` only when this call holds the
    /// claim; a live reference repairs the count and returns `None`.
    Cleanup,
}

const BLOB_CLEANUP_RETRY_AFTER_SECS: i64 = 10 * 60;

pub(crate) struct ReconciledBlob {
    pub blob: file_blob::Model,
    pub actual_refs: i32,
    pub ref_count_fixed: bool,
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
pub(crate) async fn reconcile_blob_reference_count(
    db: &DatabaseConnection,
    blob_id: i64,
    intent: BlobReconcileIntent,
) -> Result<Option<ReconciledBlob>> {
    aster_forge_db::transaction::with_transaction(db, async |txn| {
        // Lock the blob before recounting so adoption and cleanup serialize on the row;
        // the write transaction reads current committed references under READ COMMITTED.
        let mut blob = match file_repo::lock_blob_by_id(txn, blob_id).await {
            Ok(blob) => blob,
            Err(AsterError::RecordNotFound(_)) => return Ok(None),
            Err(error) => return Err(error),
        };
        let retry_claimed = match (blob.ref_count, intent) {
            (file_repo::BLOB_CLEANUP_CLAIMED_REF_COUNT, BlobReconcileIntent::Repair) => {
                return Ok(None);
            }
            (file_repo::BLOB_CLEANUP_CLAIMED_REF_COUNT, BlobReconcileIntent::Cleanup) => {
                if Utc::now()
                    .signed_duration_since(blob.updated_at)
                    .num_seconds()
                    < BLOB_CLEANUP_RETRY_AFTER_SECS
                {
                    return Ok(None);
                }
                true
            }
            _ => false,
        };
        let count = actual_blob_ref_counts_for_blobs(txn, &[blob_id])
            .await?
            .get(&blob_id)
            .copied()
            .unwrap_or(0);
        let actual_refs = i32::try_from(count).map_err(|_| {
            AsterError::internal_error(format!("actual ref count overflow for blob {blob_id}"))
        })?;
        // A stale cleanup may be retried, but never released for adoption of
        // its old physical generation while an earlier delete can still finish.
        if retry_claimed {
            return match actual_refs {
                0 if file_repo::renew_blob_cleanup_attempt(txn, &blob).await? => {
                    blob = file_repo::find_blob_by_id(txn, blob.id).await?;
                    Ok(Some(ReconciledBlob {
                        blob,
                        actual_refs,
                        ref_count_fixed: false,
                    }))
                }
                _ => Ok(None),
            };
        }
        let ref_count_fixed = blob.ref_count != actual_refs;
        if ref_count_fixed {
            file_repo::set_blob_ref_count(txn, blob_id, actual_refs).await?;
            blob = file_repo::find_blob_by_id(txn, blob_id).await?;
        }
        if let BlobReconcileIntent::Cleanup = intent {
            // Claim on the locked row, from the recount rather than the stored
            // count: a drifted zero with a live reference must not delete it.
            if actual_refs != 0 || !file_repo::claim_blob_cleanup(txn, blob_id).await? {
                return Ok(None);
            }
            blob = file_repo::find_blob_by_id(txn, blob_id).await?;
        }
        Ok(Some(ReconciledBlob {
            blob,
            actual_refs,
            ref_count_fixed,
        }))
    })
    .await
}

/// Repairs drifted blob reference counts. Healthy pages stay batched; only
/// suspected drifts enter a short writer transaction that re-counts and writes
/// authoritatively. Returns how many blobs were corrected.
pub async fn repair_blob_ref_counts(
    db: &DatabaseConnection,
    policy_id: Option<i64>,
) -> Result<usize> {
    let mut fixed = 0_usize;
    let mut last_blob_id = None;
    loop {
        let mut query = FileBlob::find()
            .order_by_asc(file_blob::Column::Id)
            .limit(INTEGRITY_BATCH_SIZE);
        if let Some(id) = last_blob_id {
            query = query.filter(file_blob::Column::Id.gt(id));
        }
        if let Some(policy_id) = policy_id {
            query = query.filter(file_blob::Column::PolicyId.eq(policy_id));
        }
        let blobs = query
            .all(db)
            .await
            .map_aster_err(AsterError::database_operation)?;
        if blobs.is_empty() {
            break;
        }
        last_blob_id = blobs.last().map(|blob| blob.id);
        let ids = blobs.iter().map(|blob| blob.id).collect::<Vec<_>>();
        let observed = actual_blob_ref_counts_for_blobs(db, &ids).await?;
        for blob in blobs {
            // Healthy pages remain batched. Only suspected drifts enter a short
            // writer transaction and re-count before making an authoritative write.
            match blob.ref_count {
                file_repo::BLOB_CLEANUP_CLAIMED_REF_COUNT => continue,
                count if i64::from(count) == observed.get(&blob.id).copied().unwrap_or(0) => {
                    continue;
                }
                _ => {}
            }

            if reconcile_blob_reference_count(db, blob.id, BlobReconcileIntent::Repair)
                .await?
                .is_some_and(|result| result.ref_count_fixed)
            {
                fixed = fixed.saturating_add(1);
            }
        }
    }
    Ok(fixed)
}

#[derive(Debug, Clone, Copy)]
enum FolderAuditScope {
    User(i64),
    Team(i64),
    Unowned,
}

fn folder_in_scope(scope: FolderAuditScope, node: &FolderNode) -> bool {
    match scope {
        FolderAuditScope::User(user_id) => {
            node.owner_user_id == Some(user_id) && node.team_id.is_none()
        }
        FolderAuditScope::Team(team_id) => node.team_id == Some(team_id),
        FolderAuditScope::Unowned => node.owner_user_id.is_none() && node.team_id.is_none(),
    }
}

async fn load_folder_node<C: ConnectionTrait>(db: &C, id: i64) -> Result<Option<FolderNode>> {
    Folder::find_by_id(id)
        .select_only()
        .column(folder::Column::ParentId)
        .column(folder::Column::OwnerUserId)
        .column(folder::Column::TeamId)
        .into_tuple::<(Option<i64>, Option<i64>, Option<i64>)>()
        .one(db)
        .await
        .map_aster_err(AsterError::database_operation)
        .map(|node| {
            node.map(|(parent_id, owner_user_id, team_id)| FolderNode {
                parent_id,
                owner_user_id,
                team_id,
            })
        })
}

const FOLDER_PARENT_CACHE_LIMIT: usize = 4096;

struct FolderParentCache {
    nodes: HashMap<i64, Option<FolderNode>>,
    outcomes: HashMap<i64, Option<i64>>,
    remaining_work: u64,
}

impl FolderParentCache {
    fn new(folder_count: u64) -> Self {
        Self {
            remaining_work: folder_count
                .saturating_mul(8)
                .saturating_add(FOLDER_PARENT_CACHE_LIMIT as u64),
            nodes: HashMap::with_capacity(FOLDER_PARENT_CACHE_LIMIT),
            outcomes: HashMap::with_capacity(FOLDER_PARENT_CACHE_LIMIT),
        }
    }

    fn consume_work(&mut self) -> Result<()> {
        self.remaining_work = self.remaining_work.checked_sub(1).ok_or_else(|| {
            AsterError::operation_resource_limit_exceeded(
                "folder ancestry audit exceeded its linear work budget; inspect the hierarchy before retrying",
            )
        })?;
        Ok(())
    }

    fn insert(&mut self, id: i64, node: Option<FolderNode>) {
        if self.nodes.len() >= FOLDER_PARENT_CACHE_LIMIT
            && !self.nodes.contains_key(&id)
            && let Some(key) = self.nodes.keys().next().copied()
        {
            self.nodes.remove(&key);
        }
        self.nodes.insert(id, node);
    }

    fn record_outcome(&mut self, id: i64, outcome: Option<i64>) {
        if self.outcomes.len() >= FOLDER_PARENT_CACHE_LIMIT
            && !self.outcomes.contains_key(&id)
            && let Some(key) = self.outcomes.keys().next().copied()
        {
            self.outcomes.remove(&key);
        }
        self.outcomes.insert(id, outcome);
    }
}

async fn next_folder_parent_cached<C: ConnectionTrait>(
    db: &C,
    id: i64,
    scope: FolderAuditScope,
    cache: &mut FolderParentCache,
) -> Result<Option<i64>> {
    let node = if let Some(node) = cache.nodes.get(&id).copied() {
        node
    } else {
        let node = load_folder_node(db, id).await?;
        cache.insert(id, node);
        node
    };
    Ok(node
        .filter(|node| folder_in_scope(scope, node))
        .and_then(|node| node.parent_id))
}

async fn find_folder_cycle_representative<C: ConnectionTrait>(
    db: &C,
    start: i64,
    scope: FolderAuditScope,
    cache: &mut FolderParentCache,
) -> Result<Option<i64>> {
    let mut path = Vec::new();
    let mut index = HashMap::new();
    let mut current = Some(start);
    while let Some(id) = current {
        // Eviction may forget an already resolved suffix. Bound total work for
        // the partition so repeated misses cannot restore quadratic database work.
        cache.consume_work()?;
        if let Some(outcome) = cache.outcomes.get(&id).copied() {
            // Propagate a cached suffix result to the prefix just traversed.
            // Otherwise every descendant walks the same prefix again.
            for path_id in path {
                cache.record_outcome(path_id, outcome);
            }
            return Ok(outcome);
        }
        if let Some(&cycle_start) = index.get(&id) {
            let Some(representative) = path
                .get(cycle_start..)
                .and_then(|slice| slice.iter().copied().min())
            else {
                return Ok(None);
            };
            for path_id in path {
                cache.record_outcome(path_id, Some(representative));
            }
            return Ok(Some(representative));
        }
        if path.len() >= FOLDER_PARENT_CACHE_LIMIT {
            return Err(AsterError::operation_resource_limit_exceeded(
                "folder ancestry audit path exceeds its bounded working set",
            ));
        }
        index.insert(id, path.len());
        path.push(id);
        current = next_folder_parent_cached(db, id, scope, cache).await?;
    }
    for path_id in path {
        cache.record_outcome(path_id, None);
    }
    Ok(None)
}

async fn audit_folder_tree_partition_bounded<C: ConnectionTrait>(
    db: &C,
    scope: FolderAuditScope,
    sample_limit: usize,
) -> Result<AuditFindingSummary<FolderTreeIssue>> {
    let mut issues = AuditFindingSummary::new();
    let mut reported_cycles = HashSet::<i64>::new();
    let count_query = match scope {
        FolderAuditScope::User(user_id) => Folder::find()
            .filter(folder::Column::OwnerUserId.eq(user_id))
            .filter(folder::Column::TeamId.is_null()),
        FolderAuditScope::Team(team_id) => {
            Folder::find().filter(folder::Column::TeamId.eq(team_id))
        }
        FolderAuditScope::Unowned => Folder::find()
            .filter(folder::Column::OwnerUserId.is_null())
            .filter(folder::Column::TeamId.is_null()),
    };
    let folder_count = count_query
        .count(db)
        .await
        .map_aster_err(AsterError::database_operation)?;
    let mut parent_cache = FolderParentCache::new(folder_count);
    let mut last_folder_id = None;
    loop {
        let mut query = Folder::find()
            .select_only()
            .column(folder::Column::Id)
            .column(folder::Column::ParentId)
            .column(folder::Column::OwnerUserId)
            .column(folder::Column::TeamId)
            .order_by_asc(folder::Column::Id)
            .limit(INTEGRITY_BATCH_SIZE);
        if let Some(id) = last_folder_id {
            query = query.filter(folder::Column::Id.gt(id));
        }
        query = match scope {
            FolderAuditScope::User(user_id) => query
                .filter(folder::Column::OwnerUserId.eq(user_id))
                .filter(folder::Column::TeamId.is_null()),
            FolderAuditScope::Team(team_id) => query.filter(folder::Column::TeamId.eq(team_id)),
            FolderAuditScope::Unowned => query
                .filter(folder::Column::OwnerUserId.is_null())
                .filter(folder::Column::TeamId.is_null()),
        };
        let rows = query
            .into_tuple::<(i64, Option<i64>, Option<i64>, Option<i64>)>()
            .all(db)
            .await
            .map_aster_err(AsterError::database_operation)?;
        if rows.is_empty() {
            break;
        }
        last_folder_id = rows.last().map(|(id, _, _, _)| *id);
        for (folder_id, parent_id, owner_user_id, team_id) in rows {
            let Some(parent_id) = parent_id else {
                continue;
            };
            let parent = load_folder_node(db, parent_id).await?;
            match parent {
                None => issues.record(FolderTreeIssue {
                    kind: FolderTreeIssueKind::MissingParent,
                    folder_id,
                    parent_id: Some(parent_id),
                    detail: format!("folder#{} points to missing parent#{}", folder_id, parent_id),
                }, sample_limit),
                Some(parent) if !folder_in_scope(scope, &parent) => issues.record(FolderTreeIssue {
                    kind: FolderTreeIssueKind::CrossScopeParent,
                    folder_id,
                    parent_id: Some(parent_id),
                    detail: format!(
                        "folder#{} points to parent#{} outside its workspace (folder owner/team={:?}/{:?}, parent owner/team={:?}/{:?})",
                        folder_id,
                        parent_id,
                        owner_user_id,
                        team_id,
                        parent.owner_user_id,
                        parent.team_id
                    ),
                }, sample_limit),
                Some(_) => {}
            }
            if let Some(representative) =
                find_folder_cycle_representative(db, folder_id, scope, &mut parent_cache).await?
                && reported_cycles.insert(representative)
            {
                issues.record(
                    FolderTreeIssue {
                        kind: FolderTreeIssueKind::Cycle,
                        folder_id: representative,
                        parent_id: next_folder_parent_cached(
                            db,
                            representative,
                            scope,
                            &mut parent_cache,
                        )
                        .await?,
                        detail: format!(
                            "folder cycle detected involving folder#{}",
                            representative
                        ),
                    },
                    sample_limit,
                );
            }
        }
    }
    Ok(issues)
}

/// Audits every workspace's folder hierarchy for missing parents,
/// cross-scope parents and cycles, returning all issues found.
pub async fn audit_folder_tree<C: ConnectionTrait>(db: &C) -> Result<Vec<FolderTreeIssue>> {
    Ok(audit_folder_tree_with_limit(db, usize::MAX).await?.samples)
}

/// Bounded-sample variant of [`audit_folder_tree`]: totals stay exact while
/// at most `sample_limit` issue samples are retained in memory.
pub async fn audit_folder_tree_with_limit<C: ConnectionTrait>(
    db: &C,
    sample_limit: usize,
) -> Result<AuditFindingSummary<FolderTreeIssue>> {
    let mut issues = AuditFindingSummary::new();
    let mut last_user_id = None;
    loop {
        let mut query = Folder::find()
            .select_only()
            .column(folder::Column::OwnerUserId)
            .distinct()
            .order_by_asc(folder::Column::OwnerUserId)
            .limit(INTEGRITY_BATCH_SIZE);
        if let Some(id) = last_user_id {
            query = query.filter(folder::Column::OwnerUserId.gt(id));
        }
        let rows = query
            .filter(folder::Column::OwnerUserId.is_not_null())
            .filter(folder::Column::TeamId.is_null())
            .into_tuple::<Option<i64>>()
            .all(db)
            .await
            .map_aster_err(AsterError::database_operation)?;
        if rows.is_empty() {
            break;
        }
        last_user_id = rows.last().copied().flatten();
        for user_id in rows.into_iter().flatten() {
            let partition = audit_folder_tree_partition_bounded(
                db,
                FolderAuditScope::User(user_id),
                sample_limit,
            )
            .await?;
            issues.total = issues.total.saturating_add(partition.total);
            issues.samples.extend(
                partition
                    .samples
                    .into_iter()
                    .take(sample_limit.saturating_sub(issues.samples.len())),
            );
        }
    }

    let mut last_team_id = None;
    loop {
        let mut query = Folder::find()
            .select_only()
            .column(folder::Column::TeamId)
            .distinct()
            .order_by_asc(folder::Column::TeamId)
            .limit(INTEGRITY_BATCH_SIZE);
        if let Some(id) = last_team_id {
            query = query.filter(folder::Column::TeamId.gt(id));
        }
        let rows = query
            .filter(folder::Column::TeamId.is_not_null())
            .into_tuple::<Option<i64>>()
            .all(db)
            .await
            .map_aster_err(AsterError::database_operation)?;
        if rows.is_empty() {
            break;
        }
        last_team_id = rows.last().copied().flatten();
        for team_id in rows.into_iter().flatten() {
            let partition = audit_folder_tree_partition_bounded(
                db,
                FolderAuditScope::Team(team_id),
                sample_limit,
            )
            .await?;
            issues.total = issues.total.saturating_add(partition.total);
            issues.samples.extend(
                partition
                    .samples
                    .into_iter()
                    .take(sample_limit.saturating_sub(issues.samples.len())),
            );
        }
    }

    let partition =
        audit_folder_tree_partition_bounded(db, FolderAuditScope::Unowned, sample_limit).await?;
    issues.total = issues.total.saturating_add(partition.total);
    issues.samples.extend(
        partition
            .samples
            .into_iter()
            .take(sample_limit.saturating_sub(issues.samples.len())),
    );
    Ok(issues)
}

async fn audit_missing_blob_objects<C: ConnectionTrait>(
    db: &C,
    driver: &dyn aster_drive_storage::StorageDriver,
    policy_id: i64,
    report: &mut StorageObjectAudit,
    finding_limit: Option<usize>,
    sink: &mut dyn StorageObjectFindingSink,
) -> Result<()> {
    let mut last_blob_id = None;
    loop {
        let mut query = FileBlob::find()
            .filter(file_blob::Column::PolicyId.eq(policy_id))
            .order_by_asc(file_blob::Column::Id)
            .limit(INTEGRITY_BATCH_SIZE);
        if let Some(id) = last_blob_id {
            query = query.filter(file_blob::Column::Id.gt(id));
        }
        let blobs = query
            .all(db)
            .await
            .map_aster_err(AsterError::database_operation)?;
        if blobs.is_empty() {
            break;
        }
        last_blob_id = blobs.last().map(|blob| blob.id);
        report.scanned_blob_records = report.scanned_blob_records.saturating_add(blobs.len());
        let missing = stream::iter(blobs.into_iter().filter_map(|blob| {
            blob.storage_path_for_connector()
                .map(|path| (blob.id, path.to_string()))
        }))
        .map(|(blob_id, path)| async move {
            let exists = driver.exists(&path).await.map_err(AsterError::from)?;
            Ok::<_, AsterError>((blob_id, path, exists))
        })
        .buffer_unordered(32)
        .collect::<Vec<_>>()
        .await;
        for result in missing {
            let (blob_id, path, exists) = result?;
            if !exists {
                let finding = BlobObjectIssue {
                    policy_id,
                    path,
                    blob_id: Some(blob_id),
                };
                sink.record(StorageObjectFinding::MissingBlob(finding.clone()))?;
                record_finding(
                    &mut report.missing_blob_objects,
                    &mut report.missing_blob_objects_total,
                    finding,
                    finding_limit,
                );
            }
        }
    }
    Ok(())
}

/// Audits stored objects against the blob ledger for every storage policy
/// (or only `policy_id` when given), retaining unlimited samples per finding kind.
pub async fn audit_storage_objects<C: ConnectionTrait>(
    db: &C,
    driver_registry: &DriverRegistry,
    policy_id: Option<i64>,
    thumbnail_max_dimension: u32,
    image_preview_max_dimension: u32,
) -> Result<StorageObjectAudit> {
    audit_storage_objects_with_finding_limit(
        db,
        driver_registry,
        policy_id,
        thumbnail_max_dimension,
        image_preview_max_dimension,
        None,
    )
    .await
}

/// Audits storage objects while retaining at most `finding_limit` examples of
/// each finding kind in memory. Totals remain exact for paginated/reporting use.
pub async fn audit_storage_objects_with_finding_limit<C: ConnectionTrait>(
    db: &C,
    driver_registry: &DriverRegistry,
    policy_id: Option<i64>,
    thumbnail_max_dimension: u32,
    image_preview_max_dimension: u32,
    finding_limit: Option<usize>,
) -> Result<StorageObjectAudit> {
    let mut sink = NoopStorageObjectFindingSink;
    audit_storage_objects_impl(
        db,
        driver_registry,
        policy_id,
        thumbnail_max_dimension,
        image_preview_max_dimension,
        finding_limit,
        &mut sink,
    )
    .await
}

/// Like [`audit_storage_objects_with_finding_limit`] with a `finding_limit` of
/// zero: every finding goes to `sink` and none are retained in the report.
pub async fn audit_storage_objects_with_sink<C: ConnectionTrait>(
    db: &C,
    driver_registry: &DriverRegistry,
    policy_id: Option<i64>,
    thumbnail_max_dimension: u32,
    image_preview_max_dimension: u32,
    sink: &mut dyn StorageObjectFindingSink,
) -> Result<StorageObjectAudit> {
    audit_storage_objects_impl(
        db,
        driver_registry,
        policy_id,
        thumbnail_max_dimension,
        image_preview_max_dimension,
        Some(0),
        sink,
    )
    .await
}

async fn audit_storage_objects_impl<C: ConnectionTrait>(
    db: &C,
    driver_registry: &DriverRegistry,
    policy_id: Option<i64>,
    thumbnail_max_dimension: u32,
    image_preview_max_dimension: u32,
    finding_limit: Option<usize>,
    sink: &mut dyn StorageObjectFindingSink,
) -> Result<StorageObjectAudit> {
    let mut policies = crate::db::repository::policy_repo::find_all(db).await?;
    if let Some(policy_id) = policy_id {
        policies.retain(|policy| policy.id == policy_id);
    }

    let mut report = StorageObjectAudit {
        scanned_policy_ids: policies.iter().map(|policy| policy.id).collect(),
        ..Default::default()
    };
    let mut sink = AbortingFindingSink {
        inner: sink,
        error: None,
    };

    // Each policy is scanned on its own: one that fails is reported and the
    // rest are still scanned. Only a failing sink aborts the audit.
    for policy in policies {
        match audit_policy_storage_objects(
            db,
            driver_registry,
            &policy,
            thumbnail_max_dimension,
            image_preview_max_dimension,
            finding_limit,
            &mut report,
            &mut sink,
        )
        .await
        {
            Ok(()) => report.completed_policies = report.completed_policies.saturating_add(1),
            Err(failure) => {
                if let Some(error) = sink.error.take() {
                    return Err(error);
                }
                report.failed_policies.push(failure);
            }
        }
    }

    report.findings_truncated = report.missing_blob_objects.len()
        < report.missing_blob_objects_total
        || report.untracked_objects.len() < report.untracked_objects_total
        || report.orphan_thumbnails.len() < report.orphan_thumbnails_total;

    Ok(report)
}

#[expect(
    clippy::too_many_arguments,
    reason = "one policy's scan needs the audit's whole context"
)]
async fn audit_policy_storage_objects<C: ConnectionTrait>(
    db: &C,
    driver_registry: &DriverRegistry,
    policy: &aster_drive_model::entities::storage_policy::Model,
    thumbnail_max_dimension: u32,
    image_preview_max_dimension: u32,
    finding_limit: Option<usize>,
    report: &mut StorageObjectAudit,
    sink: &mut dyn StorageObjectFindingSink,
) -> std::result::Result<(), StoragePolicyScanFailure> {
    use StoragePolicyScanFailureKind::{CredentialUnavailable, DriverUnavailable, ScanFailed};

    let fail = |kind, error: AsterError| StoragePolicyScanFailure::new(policy.id, kind, &error);
    // Checked before building the driver: without its credential the driver
    // would report the credential as missing, not as unreadable.
    if let Some(error) = driver_registry.credential_load_failure(policy.id) {
        return Err(fail(CredentialUnavailable, error));
    }
    let driver = driver_registry
        .get_driver(policy)
        .map_err(|error| fail(DriverUnavailable, error))?;
    audit_missing_blob_objects(db, driver.as_ref(), policy.id, report, finding_limit, sink)
        .await
        .map_err(|error| fail(ScanFailed, error))?;
    let mut visitor = StorageAuditVisitor {
        db,
        policy_id: policy.id,
        thumbnail_max_dimension,
        image_preview_max_dimension,
        finding_limit,
        report,
        pending_paths: Vec::with_capacity(STORAGE_AUDIT_PATH_BATCH_SIZE),
        sink,
    };
    if let Some(list_driver) = driver.extensions().list {
        list_driver
            .scan_paths(None, &mut visitor)
            .await
            .map_err(|error| fail(ScanFailed, error.into()))?;
    }
    visitor
        .flush()
        .await
        .map_err(|error| fail(ScanFailed, error.into()))
}

#[cfg(test)]
mod folder_ancestry_budget_tests {
    use super::*;

    fn cached_chain() -> FolderParentCache {
        let mut cache = FolderParentCache::new(3);
        for (id, parent_id) in [(1, Some(2)), (2, Some(3)), (3, None)] {
            cache.insert(
                id,
                Some(FolderNode {
                    parent_id,
                    owner_user_id: Some(7),
                    team_id: None,
                }),
            );
        }
        cache
    }

    #[tokio::test]
    async fn cached_suffix_propagates_to_every_traversed_prefix_without_database_queries() {
        // No folder table: any database fallback fails this test.
        let db = sea_orm::Database::connect("sqlite::memory:").await.unwrap();
        let mut cache = cached_chain();
        cache.record_outcome(3, None);
        assert_eq!(
            find_folder_cycle_representative(&db, 1, FolderAuditScope::User(7), &mut cache)
                .await
                .unwrap(),
            None
        );
        assert_eq!(cache.outcomes.get(&1), Some(&None));
        assert_eq!(cache.outcomes.get(&2), Some(&None));
        let before = cache.remaining_work;
        find_folder_cycle_representative(&db, 1, FolderAuditScope::User(7), &mut cache)
            .await
            .unwrap();
        assert_eq!(before - cache.remaining_work, 1);
    }

    #[tokio::test]
    async fn overdeep_legacy_paths_stop_before_growing_the_working_set() {
        let db = sea_orm::Database::connect("sqlite::memory:").await.unwrap();
        let mut cache = FolderParentCache::new(FOLDER_PARENT_CACHE_LIMIT as u64 + 1);
        for id in 1..=FOLDER_PARENT_CACHE_LIMIT as i64 {
            cache.insert(
                id,
                Some(FolderNode {
                    parent_id: Some(id + 1),
                    owner_user_id: Some(7),
                    team_id: None,
                }),
            );
        }
        let error = find_folder_cycle_representative(&db, 1, FolderAuditScope::User(7), &mut cache)
            .await
            .unwrap_err();
        assert!(error.message().contains("working set"));
        assert!(cache.nodes.len() <= FOLDER_PARENT_CACHE_LIMIT);
    }

    #[tokio::test]
    async fn evicted_suffixes_cannot_restart_unbounded_ancestry_work() {
        let db = sea_orm::Database::connect("sqlite::memory:").await.unwrap();
        let mut cache = cached_chain();
        cache.remaining_work = 6;
        for _ in 0..2 {
            cache.outcomes.clear();
            find_folder_cycle_representative(&db, 1, FolderAuditScope::User(7), &mut cache)
                .await
                .unwrap();
        }
        cache.outcomes.clear();
        let error = find_folder_cycle_representative(&db, 1, FolderAuditScope::User(7), &mut cache)
            .await
            .unwrap_err();
        assert!(error.message().contains("work budget"));
    }
}
