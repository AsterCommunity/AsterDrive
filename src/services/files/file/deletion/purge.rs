use std::collections::{BTreeMap, BTreeSet};

use aster_forge_db::clock::WaitBound;
use aster_forge_db::transaction;

use crate::db::repository::{file_repo, revision_repo, share_repo};
use crate::errors::{AsterError, Result};
use crate::runtime::PrimaryAppState;
use crate::services::{
    commit_effects::StorageCommitEffects,
    events::storage_change,
    workspace::storage::{self, WorkspaceResourceScope, WorkspaceStorageScope},
};
use aster_drive_model::entities::file;
use aster_forge_utils::numbers::{i64_to_i32, usize_to_u32};

use crate::services::files::trash::coordination::PurgeGuard;

/// Whether the workspace owner's storage usage belongs to a live account or
/// to a Forge-deleted account whose profile row the account purge drains.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PurgeUsageAccount {
    /// A live account (or a team workspace).
    Live,
    /// A deleted personal account; only the account purge uses it.
    Deleted,
}

#[derive(Debug, Default)]
pub(crate) struct BatchPurgeSummary {
    pub purged: u32,
    pub file_ids: Vec<i64>,
    pub freed_bytes: i64,
}

pub(crate) async fn purge_in_scope(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    id: i64,
) -> Result<()> {
    crate::services::workspace::scope::authorize_workspace_on(
        state.writer_db(),
        scope,
        crate::services::workspace::scope::WorkspaceOperation::ReadMetadata,
        &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
    )
    .await?;

    let file = file_repo::find_by_id(state.writer_db(), id).await?;
    storage::ensure_file_scope(&file, scope)?;

    batch_purge_in_scope(state, scope, vec![file]).await?;
    Ok(())
}

/// 永久删除文件，处理 blob ref_count、物理文件、缩略图和配额。
pub async fn purge(state: &PrimaryAppState, id: i64, user_id: i64) -> Result<()> {
    purge_in_scope(state, WorkspaceStorageScope::Personal { user_id }, id).await
}

/// 批量永久删除文件：一次事务处理所有 DB 操作，事务后并行清理物理文件
///
/// 比逐个调 `purge()` 快得多——N 个文件只需 ~10 次 DB 查询而非 ~12N 次。
pub(crate) async fn batch_purge_in_scope(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    files: Vec<file::Model>,
) -> Result<u32> {
    batch_purge_in_resource_scope(state, scope.into(), files).await
}

pub(crate) async fn batch_purge_in_resource_scope(
    state: &PrimaryAppState,
    scope: WorkspaceResourceScope,
    files: Vec<file::Model>,
) -> Result<u32> {
    Ok(
        batch_purge_in_resource_scope_internal(state, scope, files, true, PurgeGuard::Mutation)
            .await?
            .purged,
    )
}

pub(crate) async fn batch_purge_in_resource_scope_silent(
    state: &PrimaryAppState,
    scope: WorkspaceResourceScope,
    files: Vec<file::Model>,
    guard: PurgeGuard,
) -> Result<BatchPurgeSummary> {
    batch_purge_in_resource_scope_internal(state, scope, files, false, guard).await
}

/// Caller owns the workspace lock and admission/fence for this transaction.
///
/// Records the share cache invalidation and the release of every blob whose
/// reference count this purge decremented in `effects`; the blobs are cleaned
/// only after the caller's transaction commits.
pub(crate) async fn purge_files_on<C>(
    txn: &C,
    effects: &mut StorageCommitEffects,
    scope: WorkspaceResourceScope,
    files: Vec<file::Model>,
    usage_account: PurgeUsageAccount,
) -> Result<BatchPurgeSummary>
where
    C: aster_forge_db::transaction::InTransaction,
{
    if files.is_empty() {
        return Ok(BatchPurgeSummary::default());
    }
    for file in &files {
        storage::ensure_file_resource_scope(file, scope)?;
    }
    let trash_ids: BTreeSet<i64> = files
        .iter()
        .filter(|file| file.deleted_at.is_some())
        .map(|file| file.id)
        .collect();
    let requested: Vec<i64> = files.iter().map(|file| file.id).collect();
    // Re-read after serialization: duplicate purge callers must not retire/decrement twice.
    let files: Vec<_> = file_repo::find_by_ids(txn, &requested)
        .await?
        .into_iter()
        .filter(|file| !trash_ids.contains(&file.id) || file.deleted_at.is_some())
        .collect();
    for file in &files {
        storage::ensure_file_resource_scope(file, scope)?;
    }
    let file_ids: Vec<i64> = files.iter().map(|file| file.id).collect();
    let count = usize_to_u32(files.len(), "purged file count")?;
    match (usage_account, scope) {
        (PurgeUsageAccount::Live, scope) => {
            storage::lock_storage_usage_for_resource_scope(txn, scope).await?;
        }
        (PurgeUsageAccount::Deleted, WorkspaceResourceScope::Personal { user_id }) => {
            storage::lock_deleted_account_storage_usage(txn, user_id).await?;
        }
        (PurgeUsageAccount::Deleted, WorkspaceResourceScope::Team { .. }) => {
            return Err(AsterError::internal_error(
                "deleted-account purge only applies to a personal workspace",
            ));
        }
    }

    let now = effects
        .clock()
        .now_unlocked(WaitBound::RowLocksOf("a file purge transaction"))?;
    let revision_refs = revision_repo::retire_histories(txn, &file_ids, now).await?;

    crate::db::repository::property_repo::delete_all_for_entities(
        txn,
        aster_drive_model::types::EntityType::File,
        &file_ids,
    )
    .await?;

    let deleted_shares = share_repo::delete_by_file_ids(txn, &file_ids).await?;
    file_repo::delete_many(txn, &file_ids).await?;

    // Collect count and logical quota together. Scanning every revision again
    // for every distinct blob makes a normal large purge quadratic.
    let mut blob_decrements = BTreeMap::<i64, (i64, i64)>::new();
    for &(blob_id, logical_size) in &revision_refs {
        let (count, bytes) = blob_decrements.entry(blob_id).or_default();
        *count = (*count).saturating_add(1);
        *bytes = bytes.checked_add(logical_size).ok_or_else(|| {
            AsterError::internal_error(format!(
                "freed byte count overflow for blob {blob_id} during batch purge"
            ))
        })?;
    }

    let blob_ids: Vec<i64> = blob_decrements.keys().copied().collect();
    let blobs_by_id = file_repo::find_blobs_by_ids(txn, &blob_ids).await?;
    let mut total_freed_bytes = 0i64;
    let mut ref_count_decrements = Vec::with_capacity(blob_decrements.len());

    for (&blob_id, &(decrement, freed_bytes)) in &blob_decrements {
        if blobs_by_id.contains_key(&blob_id) {
            total_freed_bytes = total_freed_bytes.checked_add(freed_bytes).ok_or_else(|| {
                AsterError::internal_error("total freed byte count overflow during batch purge")
            })?;
            ref_count_decrements.push((
                blob_id,
                i64_to_i32(decrement, "blob decrement during batch purge")?,
            ));
        }
    }
    super::blob_cleanup::report_claimed_blob_decrements(
        &file_repo::decrement_blob_ref_counts_by(txn, &ref_count_decrements, now).await?,
        "file purge",
    );
    effects.cleanup_blobs_after_commit(blob_ids);

    match (usage_account, scope) {
        (PurgeUsageAccount::Live, scope) => {
            storage::update_storage_used_for_resource_scope(
                txn,
                scope,
                total_freed_bytes.saturating_neg(),
            )
            .await?;
        }
        (PurgeUsageAccount::Deleted, WorkspaceResourceScope::Personal { user_id }) => {
            storage::update_deleted_account_storage_used(
                txn,
                user_id,
                total_freed_bytes.saturating_neg(),
            )
            .await?;
        }
        (PurgeUsageAccount::Deleted, WorkspaceResourceScope::Team { .. }) => {
            return Err(AsterError::internal_error(
                "deleted-account purge only applies to a personal workspace",
            ));
        }
    }

    if deleted_shares > 0 {
        effects.shared().invalidate_share_targets(scope);
        effects.shared().invalidate_all_share_tokens();
    }
    Ok(BatchPurgeSummary {
        purged: count,
        file_ids,
        freed_bytes: total_freed_bytes,
    })
}

async fn batch_purge_in_resource_scope_internal(
    state: &PrimaryAppState,
    scope: WorkspaceResourceScope,
    files: Vec<file::Model>,
    emit_storage_event: bool,
    guard: PurgeGuard,
) -> Result<BatchPurgeSummary> {
    if files.is_empty() {
        return Ok(BatchPurgeSummary::default());
    }
    let parent_ids: Vec<Option<i64>> = files.iter().map(|file| file.folder_id).collect();
    transaction::with_transaction_effects(
        state.writer_db(),
        StorageCommitEffects::new(state),
        async |txn, effects| {
            guard.enforce_on(txn, scope, state.task_queue()).await?;
            let summary =
                purge_files_on(txn, effects, scope, files, PurgeUsageAccount::Live).await?;
            if emit_storage_event && summary.purged > 0 {
                effects.publish_storage_change(
                    storage_change::StorageChangeEvent::new_for_resource_scope(
                        storage_change::StorageChangeKind::FilePurged,
                        scope,
                        summary.file_ids.clone(),
                        vec![],
                        parent_ids,
                    )
                    .with_storage_delta(summary.freed_bytes.saturating_neg()),
                );
            }
            Ok::<_, AsterError>(summary)
        },
    )
    .await
}

/// Permanently purges files from the given user's personal workspace.
///
/// The files must already be in trash (`deleted_at` set); purging retires
/// revision histories, deletes share links and file records, and decrements
/// blob reference counts within one transaction. Returns the number of
/// files actually purged.
pub async fn batch_purge(
    state: &PrimaryAppState,
    files: Vec<file::Model>,
    user_id: i64,
) -> Result<u32> {
    batch_purge_in_scope(state, WorkspaceStorageScope::Personal { user_id }, files).await
}
