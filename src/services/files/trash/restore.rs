//! 回收站服务子模块：`restore`。

use aster_forge_db::transaction;
use sea_orm::{ActiveModelTrait, Set};

use crate::db::repository::{file_repo, folder_repo};
use crate::errors::{AsterError, Result};
use crate::runtime::PrimaryAppState;
use crate::runtime::StorageChangeRuntimeState;
use crate::services::files::folder::FolderTreeMutationDispatch;
use crate::services::task::types::FolderTreeMutationOperation;
use crate::services::{
    commit_effects::StorageCommitEffects,
    events::storage_change,
    files::folder as folder_ops,
    workspace::storage::{self, WorkspaceStorageScope},
};
use aster_drive_model::entities::{file, folder};

use super::common::parent_restore_target_unavailable;

async fn restore_file_in_scope(
    state: &impl StorageChangeRuntimeState,
    scope: WorkspaceStorageScope,
    id: i64,
) -> Result<()> {
    tracing::debug!(scope = ?scope, file_id = id, "restoring file from trash");
    crate::services::workspace::scope::authorize_workspace_on(
        state.writer_db(),
        scope,
        crate::services::workspace::scope::WorkspaceOperation::ReadMetadata,
        &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
        &state.forge_stores().clock,
    )
    .await?;
    let restored = transaction::with_effects(
        state.writer_db(),
        StorageCommitEffects::new(state),
        async |txn, effects| {
            let result: Result<Option<Option<i64>>> = async {
                let _admission =
                    super::coordination::admit_mutation_on(txn, scope, &state.forge_stores().clock)
                        .await?;
                let access = crate::services::workspace::scope::authorize_workspace_on(
                    txn,
                    scope,
                    crate::services::workspace::scope::WorkspaceOperation::Restore,
                    &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
                    &state.forge_stores().clock,
                )
                .await?;
                let file = file_repo::find_by_id(txn, id).await?;
                storage::ensure_file_scope(&file, scope)?;
                if file.deleted_at.is_none() {
                    return Err(AsterError::validation_error("file is not in trash"));
                }
                let mut restored_parent_id = file.folder_id;
                let mut restore_to_root = false;

                if let Some(folder_id) = file.folder_id {
                    let parent = folder_repo::find_by_id(txn, folder_id).await;
                    if parent_restore_target_unavailable(&parent, scope)? {
                        restored_parent_id = None;
                        restore_to_root = true;
                    }
                }

                access
                    .collection(
                        restored_parent_id,
                        &crate::services::files::lock::SubmittedLockCredentials::none(),
                    )
                    .await?;
                let current = file_repo::lock_by_id(txn, id).await?;
                storage::ensure_file_scope(&current, scope)?;
                if current.deleted_at.is_none() {
                    return Ok(None);
                }
                let before = current.clone();
                let file_name = current.name.clone();
                let mut active: file::ActiveModel = current.into_row().into();
                if restore_to_root {
                    active.folder_id = Set(None);
                }
                active.deleted_at = Set(None);
                let mut after = active
                    .update(txn)
                    .await
                    .map_err(|e| file_repo::map_name_db_err(e, &file_name))?;
                let ctx = crate::services::workspace::activity::ActivityContext::actor(
                    txn,
                    scope.actor_user_id(),
                    crate::services::workspace::activity::ActivitySource::Rest,
                    access.now(),
                )
                .await?;
                crate::services::workspace::activity::file_changed(
                    txn,
                    &ctx,
                    &before,
                    &mut after,
                    aster_drive_model::types::AuditAction::FileRestore,
                )
                .await?;
                Ok(Some(restored_parent_id))
            }
            .await;
            let restored = result?;
            if let Some(restored_parent_id) = restored {
                effects.publish_storage_change(storage_change::StorageChangeEvent::new(
                    storage_change::StorageChangeKind::FileRestoredFromTrash,
                    scope,
                    vec![id],
                    vec![],
                    vec![restored_parent_id],
                ));
            }
            Ok::<_, AsterError>(restored)
        },
    )
    .await?;
    let Some(restored_parent_id) = restored else {
        return Ok(());
    };
    tracing::debug!(
        scope = ?scope,
        file_id = id,
        restored_parent_id,
        restored_to_root = restored_parent_id.is_none(),
        "restored file from trash"
    );
    Ok(())
}

async fn restore_folder_in_scope(
    state: &impl StorageChangeRuntimeState,
    scope: WorkspaceStorageScope,
    id: i64,
    traversal_limits: Option<folder_ops::FolderTreeTraversalLimits>,
) -> Result<()> {
    tracing::debug!(scope = ?scope, folder_id = id, "restoring folder from trash");
    crate::services::workspace::scope::authorize_workspace_on(
        state.writer_db(),
        scope,
        crate::services::workspace::scope::WorkspaceOperation::ReadMetadata,
        &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
        &state.forge_stores().clock,
    )
    .await?;
    let restored_parent_id = transaction::with_effects(
        state.writer_db(),
        StorageCommitEffects::new(state),
        async |txn, effects| {
            let result: Result<Option<i64>> = async {
                let _admission =
                    super::coordination::admit_mutation_on(txn, scope, &state.forge_stores().clock)
                        .await?;
                let access = crate::services::workspace::scope::authorize_workspace_on(
                    txn,
                    scope,
                    crate::services::workspace::scope::WorkspaceOperation::Restore,
                    &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
                    &state.forge_stores().clock,
                )
                .await?;
                let folder = folder_repo::find_by_id(txn, id).await?;
                storage::ensure_folder_scope(&folder, scope)?;
                if folder.deleted_at.is_none() {
                    return Err(AsterError::validation_error("folder is not in trash"));
                }
                let mut restored_parent_id = folder.parent_id;
                let mut restore_to_root = false;
                let (files, folder_ids) = folder_ops::collect_folder_tree_in_scope(
                    txn,
                    scope,
                    id,
                    true,
                    traversal_limits,
                )
                .await?;
                let child_folder_ids: Vec<i64> =
                    folder_ids.into_iter().filter(|&fid| fid != id).collect();

                if let Some(parent_id) = folder.parent_id {
                    let parent = folder_repo::find_by_id(txn, parent_id).await;
                    if parent_restore_target_unavailable(&parent, scope)? {
                        restore_to_root = true;
                        restored_parent_id = None;
                    }
                }

                access
                    .collection(
                        restored_parent_id,
                        &crate::services::files::lock::SubmittedLockCredentials::none(),
                    )
                    .await?;
                let workspace = crate::services::files::lock::LockWorkspace::from_folder(&folder)?;
                let children = folder_repo::find_by_ids(txn, &child_folder_ids).await?;
                let mut restored_collections: Vec<_> = files
                    .iter()
                    .map(|file| file.folder_id)
                    .chain(children.iter().map(|child| child.parent_id))
                    .collect();
                restored_collections.sort_unstable();
                restored_collections.dedup();
                // 内部父目录可能正在同一事务恢复；其 deleted 状态不是拒绝恢复的理由，
                // 但仍须检查活跃的集合锁。外部最终父集合已经通过上面的范围/生命周期校验。
                for parent in restored_collections {
                    crate::services::files::lock::enforce_collection_membership_mutation_on(
                        txn,
                        workspace,
                        parent,
                        &crate::services::files::lock::SubmittedLockCredentials::none(),
                        &state.forge_stores().clock,
                    )
                    .await?;
                }
                let parent_chain = crate::services::files::folder::hierarchy::load_active_chain_on(
                    txn,
                    scope,
                    restored_parent_id,
                )
                .await?;
                crate::services::files::folder::hierarchy::ensure_subtree_placement_on(
                    txn,
                    scope,
                    id,
                    parent_chain.len(),
                )
                .await?;
                let root_before = folder.clone();
                let mut active: folder::ActiveModel = folder.into();
                let folder_name = active.name.clone().take().unwrap_or_default();
                if restore_to_root {
                    active.parent_id = Set(None);
                }
                active.deleted_at = Set(None);
                let mut restored_root = active
                    .update(txn)
                    .await
                    .map_err(|err| folder_repo::map_name_db_err(err, &folder_name))?;
                let ctx = crate::services::workspace::activity::ActivityContext::actor(
                    txn,
                    scope.actor_user_id(),
                    crate::services::workspace::activity::ActivitySource::Rest,
                    access.now(),
                )
                .await?;
                crate::services::workspace::activity::folder_changed(
                    txn,
                    &ctx,
                    &root_before,
                    &mut restored_root,
                    aster_drive_model::types::AuditAction::FolderRestore,
                )
                .await?;
                let mut file_activities =
                    crate::services::workspace::activity::ActivityBatch::new(&ctx);
                for before in &files {
                    if before.deleted_at.is_some() {
                        file_activities.file_lifecycle(
                            before,
                            aster_drive_model::types::AuditAction::FileRestore,
                        )?;
                    }
                }
                file_activities.persist(txn).await?;
                let mut folder_activities =
                    crate::services::workspace::activity::ActivityBatch::new(&ctx);
                let child_folders = folder_repo::find_by_ids(txn, &child_folder_ids).await?;
                for before in child_folders {
                    if before.deleted_at.is_some() {
                        folder_activities.folder_lifecycle(
                            &before,
                            aster_drive_model::types::AuditAction::FolderRestore,
                        )?;
                    }
                }
                folder_activities.persist(txn).await?;
                let file_ids: Vec<i64> = files.iter().map(|file| file.id).collect();
                file_repo::restore_many(txn, &file_ids).await?;
                folder_repo::restore_many(txn, &child_folder_ids).await?;
                Ok(restored_parent_id)
            }
            .await;
            let restored_parent_id = result?;
            effects.publish_storage_change(storage_change::StorageChangeEvent::new(
                storage_change::StorageChangeKind::FolderRestoredFromTrash,
                scope,
                vec![],
                vec![id],
                vec![restored_parent_id],
            ));
            Ok::<_, AsterError>(restored_parent_id)
        },
    )
    .await?;
    tracing::debug!(
        scope = ?scope,
        folder_id = id,
        restored_parent_id,
        restored_to_root = restored_parent_id.is_none(),
        "restored folder from trash"
    );
    Ok(())
}

/// 恢复文件
pub async fn restore_file(
    state: &impl StorageChangeRuntimeState,
    id: i64,
    user_id: i64,
) -> Result<()> {
    restore_file_in_scope(state, WorkspaceStorageScope::Personal { user_id }, id).await
}

/// 恢复团队回收站中的文件到原位置；原父目录已删除或移出团队时落到根目录。
pub async fn restore_team_file(
    state: &impl StorageChangeRuntimeState,
    team_id: i64,
    id: i64,
    user_id: i64,
) -> Result<()> {
    restore_file_in_scope(
        state,
        WorkspaceStorageScope::Team {
            team_id,
            actor_user_id: user_id,
        },
        id,
    )
    .await
}

pub(crate) async fn restore_folder_in_scope_with_dispatch(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    id: i64,
) -> Result<FolderTreeMutationDispatch> {
    match restore_folder_in_scope(state, scope, id, Some(folder_ops::REST_FOLDER_TREE_LIMITS)).await
    {
        Ok(()) => Ok(FolderTreeMutationDispatch::Completed),
        Err(crate::errors::AsterError::OperationResourceLimitExceeded(_)) => {
            Ok(FolderTreeMutationDispatch::Queued(Box::new(
                crate::services::task::folder_tree::create_folder_tree_mutation_task_in_scope(
                    state,
                    scope,
                    id,
                    FolderTreeMutationOperation::Restore,
                )
                .await?,
            )))
        }
        Err(error) => Err(error),
    }
}
