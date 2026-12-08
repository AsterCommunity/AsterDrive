//! 批量操作服务子模块：`delete`。

use aster_forge_db::transaction;
use std::collections::HashSet;

use crate::db::repository::{file_repo, folder_repo};
use crate::errors::{AsterError, Result};
use crate::runtime::PrimaryAppState;
use crate::services::{
    commit_effects::StorageCommitEffects,
    events::storage_change,
    files::folder,
    workspace::storage::{self, WorkspaceStorageScope},
};

use super::{BatchResult, NormalizedSelection, load_normalized_selection_in_scope};

pub(crate) async fn batch_delete_in_scope(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    file_ids: &[i64],
    folder_ids: &[i64],
    activity: Option<&crate::services::workspace::activity::ActivityContext>,
) -> Result<BatchResult> {
    tracing::debug!(
        scope = ?scope,
        requested_file_count = file_ids.len(),
        requested_folder_count = folder_ids.len(),
        "batch soft deleting workspace entries"
    );
    let mut result = BatchResult::new();
    let NormalizedSelection {
        file_ids: normalized_file_ids,
        folder_ids: normalized_folder_ids,
        file_map,
        folder_map,
    } = load_normalized_selection_in_scope(state, scope, file_ids, folder_ids).await?;

    let mut file_ids_to_delete = HashSet::new();
    let mut root_folder_ids_to_delete = Vec::new();
    let mut queued_root_folders = HashSet::new();

    for &id in &normalized_file_ids {
        let Some(file) = file_map.get(&id) else {
            result.record_failure(
                "file",
                id,
                AsterError::file_not_found(format!("file #{id}")).to_string(),
            );
            continue;
        };
        if let Err(err) = storage::ensure_active_file_scope(file, scope) {
            result.record_failure("file", id, err.to_string());
            continue;
        }
        if let Err(error) = crate::services::files::lock::enforce_file_mutation(
            state.writer_db(),
            file,
            &crate::services::files::lock::SubmittedLockCredentials::none(),
            &state.forge_stores.clock,
        )
        .await
        {
            result.record_failure("file", id, error.to_string());
            continue;
        }
        result.record_success();
        file_ids_to_delete.insert(id);
    }

    for &id in &normalized_folder_ids {
        let Some(folder) = folder_map.get(&id) else {
            result.record_failure(
                "folder",
                id,
                AsterError::record_not_found(format!("folder #{id}")).to_string(),
            );
            continue;
        };
        if let Err(err) = storage::ensure_active_folder_scope(folder, scope) {
            result.record_failure("folder", id, err.to_string());
            continue;
        }
        if let Err(error) = crate::services::files::lock::enforce_folder_mutation(
            state.writer_db(),
            folder,
            aster_drive_model::types::LockDepth::Infinity,
            &crate::services::files::lock::SubmittedLockCredentials::none(),
            &state.forge_stores.clock,
        )
        .await
        {
            result.record_failure("folder", id, error.to_string());
            continue;
        }
        result.record_success();
        if queued_root_folders.insert(id) {
            root_folder_ids_to_delete.push(id);
        }
    }

    let direct_file_ids_deleted: Vec<i64> = file_ids_to_delete.iter().copied().collect();
    let file_parent_ids: Vec<Option<i64>> = direct_file_ids_deleted
        .iter()
        .map(|id| file_map.get(id).map(|file| file.folder_id).unwrap_or(None))
        .collect();
    let folder_parent_ids: Vec<Option<i64>> = root_folder_ids_to_delete
        .iter()
        .map(|id| {
            folder_map
                .get(id)
                .map(|folder| folder.parent_id)
                .unwrap_or(None)
        })
        .collect();
    if !file_ids_to_delete.is_empty() || !root_folder_ids_to_delete.is_empty() {
        let direct_file_count = direct_file_ids_deleted.len();
        let root_folder_count = root_folder_ids_to_delete.len();

        let (total_file_count, total_folder_count) = transaction::with_effects(
            state.writer_db(),
            StorageCommitEffects::new(state),
            async |txn, effects| {
                let workspace = match scope {
                    WorkspaceStorageScope::Personal { user_id } => {
                        crate::services::files::lock::LockWorkspace::Personal { user_id }
                    }
                    WorkspaceStorageScope::Team { team_id, .. } => {
                        crate::services::files::lock::LockWorkspace::Team { team_id }
                    }
                };
                let _namespace = crate::services::files::lock::lock_workspace_for_mutation_on(
                    txn,
                    workspace,
                    &state.forge_stores.clock,
                )
                .await?;
                let _admission = crate::services::files::trash::coordination::admit_mutation_on(
                    txn,
                    scope,
                    &state.forge_stores.clock,
                )
                .await?;

                let mut folder_ids_to_delete = HashSet::new();
                for folder_id in &root_folder_ids_to_delete {
                    let locked = folder::lock_tree_for_deletion_on(
                        txn,
                        scope,
                        *folder_id,
                        None,
                        &crate::services::files::lock::SubmittedLockCredentials::none(),
                        &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
                        &state.forge_stores.clock,
                    )
                    .await?
                    .into_row();
                    file_ids_to_delete.extend(locked.file_ids);
                    folder_ids_to_delete.extend(locked.folder_ids);
                }

                let mut file_ids_to_delete: Vec<i64> = file_ids_to_delete.into_iter().collect();
                let total_file_count = file_ids_to_delete.len();
                file_ids_to_delete.sort_unstable();
                let mut before_files = Vec::with_capacity(file_ids_to_delete.len());
                for file_id in &file_ids_to_delete {
                    let snapshot = file_repo::find_by_id(txn, *file_id).await?;
                    storage::ensure_active_file_scope(&snapshot, scope)?;
                    let current = crate::services::files::lock::enforce_file_mutation_on(
                        txn,
                        &snapshot,
                        &crate::services::files::lock::SubmittedLockCredentials::none(),
                        &state.forge_stores.clock,
                    )
                    .await?;
                    before_files.push(current.into_row());
                }

                let mut folder_ids_to_delete: Vec<i64> = folder_ids_to_delete.into_iter().collect();
                let total_folder_count = folder_ids_to_delete.len();
                folder_ids_to_delete.sort_unstable();
                let mut before_folders = Vec::with_capacity(folder_ids_to_delete.len());
                for folder_id in &folder_ids_to_delete {
                    let snapshot = folder_repo::find_by_id(txn, *folder_id).await?;
                    storage::ensure_active_folder_scope(&snapshot, scope)?;
                    let current = crate::services::files::lock::enforce_folder_mutation_on(
                        txn,
                        &snapshot,
                        aster_drive_model::types::LockDepth::Resource,
                        &crate::services::files::lock::SubmittedLockCredentials::none(),
                        &state.forge_stores.clock,
                    )
                    .await?;
                    before_folders.push(current.into_row());
                }

                let access = crate::services::workspace::scope::authorize_workspace_on(
                    txn,
                    scope,
                    crate::services::workspace::scope::WorkspaceOperation::Delete,
                    &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
                    &state.forge_stores.clock,
                )
                .await?;
                let now = access.now();
                let mut parents: Vec<_> = before_files
                    .iter()
                    .map(|file| file.folder_id)
                    .chain(before_folders.iter().map(|folder| folder.parent_id))
                    .collect();
                parents.sort_unstable();
                parents.dedup();
                for parent in parents {
                    access
                        .collection(
                            parent,
                            &crate::services::files::lock::SubmittedLockCredentials::none(),
                        )
                        .await?;
                }
                let ctx = match activity {
                    Some(context) => context.clone(),
                    None => {
                        crate::services::workspace::activity::ActivityContext::actor(
                            txn,
                            scope.actor_user_id(),
                            crate::services::workspace::activity::ActivitySource::Rest,
                            now,
                        )
                        .await?
                    }
                };
                // Activity projections borrow the locked snapshots; never clone complete tree models.
                for files in before_files.chunks(200) {
                    let mut batch = crate::services::workspace::activity::ActivityBatch::new(&ctx);
                    for before in files {
                        batch.file_lifecycle(
                            before,
                            aster_drive_model::types::AuditAction::FileDelete,
                        )?;
                    }
                    batch.persist(txn).await?;
                }
                for folders in before_folders.chunks(200) {
                    let mut batch = crate::services::workspace::activity::ActivityBatch::new(&ctx);
                    for before in folders {
                        batch.folder_lifecycle(
                            before,
                            aster_drive_model::types::AuditAction::FolderDelete,
                        )?;
                    }
                    batch.persist(txn).await?;
                }
                file_repo::soft_delete_many(txn, &file_ids_to_delete, now).await?;
                folder_repo::soft_delete_many(txn, &folder_ids_to_delete, now).await?;

                if !direct_file_ids_deleted.is_empty() {
                    effects.publish_storage_change(storage_change::StorageChangeEvent::new(
                        storage_change::StorageChangeKind::FileTrashed,
                        scope,
                        direct_file_ids_deleted,
                        vec![],
                        file_parent_ids,
                    ));
                }
                if !root_folder_ids_to_delete.is_empty() {
                    effects.publish_storage_change(storage_change::StorageChangeEvent::new(
                        storage_change::StorageChangeKind::FolderTrashed,
                        scope,
                        vec![],
                        root_folder_ids_to_delete,
                        folder_parent_ids,
                    ));
                }
                Ok::<_, AsterError>((total_file_count, total_folder_count))
            },
        )
        .await?;
        tracing::debug!(
            scope = ?scope,
            direct_file_count,
            root_folder_count,
            total_file_count,
            total_folder_count,
            succeeded = result.succeeded,
            failed = result.failed,
            "batch soft deleted workspace entries"
        );
    } else {
        tracing::debug!(
            scope = ?scope,
            succeeded = result.succeeded,
            failed = result.failed,
            "batch soft delete completed without database changes"
        );
    }

    Ok(result)
}

/// 批量删除（软删除 -> 回收站）
pub async fn batch_delete(
    state: &PrimaryAppState,
    user_id: i64,
    file_ids: &[i64],
    folder_ids: &[i64],
) -> Result<BatchResult> {
    batch_delete_in_scope(
        state,
        WorkspaceStorageScope::Personal { user_id },
        file_ids,
        folder_ids,
        None,
    )
    .await
}

/// 团队空间批量删除（软删除 -> 回收站）
pub async fn batch_delete_team(
    state: &PrimaryAppState,
    team_id: i64,
    user_id: i64,
    file_ids: &[i64],
    folder_ids: &[i64],
) -> Result<BatchResult> {
    batch_delete_in_scope(
        state,
        WorkspaceStorageScope::Team {
            team_id,
            actor_user_id: user_id,
        },
        file_ids,
        folder_ids,
        None,
    )
    .await
}
