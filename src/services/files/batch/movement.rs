//! 批量操作服务子模块：`movement`。

use aster_forge_db::transaction;
use aster_forge_validation::name_key::{FoldedName, NameKey};
use std::collections::{BTreeSet, HashMap, HashSet};

use crate::db::repository::{file_repo, folder_repo};
use crate::errors::{AsterError, Result};
use crate::runtime::{PrimaryAppState, SharedRuntimeState};
use crate::services::files::folder::hierarchy::load_active_chain_on;
use crate::services::{
    commit_effects::StorageCommitEffects,
    events::storage_change,
    workspace::storage::{self, WorkspaceStorageScope},
};
use aster_drive_model::entities::folder;

use super::shared::{load_folder_ancestor_ids_in_scope, load_target_folder_in_scope};
use super::{BatchResult, NormalizedSelection, load_normalized_selection_in_scope};

async fn load_target_file_name_map(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    target_folder_id: Option<i64>,
    names: &[String],
) -> Result<HashMap<NameKey, i64>> {
    let files = match scope {
        WorkspaceStorageScope::Personal { user_id } => {
            file_repo::find_by_names_in_folder(state.reader_db(), user_id, target_folder_id, names)
                .await?
        }
        WorkspaceStorageScope::Team { team_id, .. } => {
            file_repo::find_by_names_in_team_folder(
                state.reader_db(),
                team_id,
                target_folder_id,
                names,
            )
            .await?
        }
    };
    Ok(files
        .into_iter()
        .map(|file| (FoldedName::new(&file.name).key(), file.id))
        .collect())
}

async fn load_target_folder_name_map(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    target_folder_id: Option<i64>,
    names: &[String],
) -> Result<HashMap<NameKey, i64>> {
    let folders = match scope {
        WorkspaceStorageScope::Personal { user_id } => {
            folder_repo::find_by_names_in_parent(
                state.reader_db(),
                user_id,
                target_folder_id,
                names,
            )
            .await?
        }
        WorkspaceStorageScope::Team { team_id, .. } => {
            folder_repo::find_by_names_in_team_parent(
                state.reader_db(),
                team_id,
                target_folder_id,
                names,
            )
            .await?
        }
    };
    Ok(folders
        .into_iter()
        .map(|folder| (FoldedName::new(&folder.name).key(), folder.id))
        .collect())
}

pub(crate) async fn batch_move_in_scope(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    file_ids: &[i64],
    folder_ids: &[i64],
    target_folder_id: Option<i64>,
) -> Result<BatchResult> {
    let mut result = BatchResult::new();
    let NormalizedSelection {
        file_ids: normalized_file_ids,
        folder_ids: normalized_folder_ids,
        file_map,
        folder_map,
    } = load_normalized_selection_in_scope(state, scope, file_ids, folder_ids).await?;

    let (target_folder, target_error) =
        match load_target_folder_in_scope(state, scope, target_folder_id).await {
            Ok(folder) => (folder, None),
            Err(error) => (None, Some(error)),
        };

    let mut target_file_names = HashMap::new();
    let mut target_folder_names = HashMap::new();
    let mut target_ancestor_ids = HashSet::new();
    if target_error.is_none() {
        let mut seen_file_lookup_names = HashSet::new();
        let target_file_lookup_names: Vec<String> = normalized_file_ids
            .iter()
            .flat_map(|id| file_map.get(id))
            .map(|file| file.name.clone())
            .filter(|name| seen_file_lookup_names.insert(name.clone()))
            .collect();
        let mut seen_folder_lookup_names = HashSet::new();
        let target_folder_lookup_names: Vec<String> = normalized_folder_ids
            .iter()
            .flat_map(|id| folder_map.get(id))
            .map(|folder| folder.name.clone())
            .filter(|name| seen_folder_lookup_names.insert(name.clone()))
            .collect();
        target_file_names =
            load_target_file_name_map(state, scope, target_folder_id, &target_file_lookup_names)
                .await?;
        target_folder_names = load_target_folder_name_map(
            state,
            scope,
            target_folder_id,
            &target_folder_lookup_names,
        )
        .await?;
        target_ancestor_ids =
            load_folder_ancestor_ids_in_scope(state, scope, target_folder.as_ref()).await?;
    }

    let mut file_ids_to_move = HashSet::new();
    let mut folder_ids_to_move = HashSet::new();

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
            state.clock(),
        )
        .await
        {
            result.record_failure("file", id, error.to_string());
            continue;
        }
        if let Some(error) = target_error.as_ref() {
            result.record_failure("file", id, error.clone());
            continue;
        }
        let name_key = FoldedName::new(&file.name).key();
        if matches!(target_file_names.get(&name_key), Some(existing_id) if *existing_id != file.id)
        {
            result.record_failure(
                "file",
                id,
                AsterError::validation_error(format!(
                    "file '{}' already exists in target folder",
                    file.name
                ))
                .to_string(),
            );
            continue;
        }

        result.record_success();
        if file.folder_id != target_folder_id {
            file_ids_to_move.insert(file.id);
        }
        target_file_names.insert(name_key, file.id);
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
            state.clock(),
        )
        .await
        {
            result.record_failure("folder", id, error.to_string());
            continue;
        }
        if target_folder_id == Some(folder.id) {
            result.record_failure(
                "folder",
                id,
                AsterError::validation_error("cannot move folder into itself").to_string(),
            );
            continue;
        }
        if let Some(error) = target_error.as_ref() {
            result.record_failure("folder", id, error.clone());
            continue;
        }
        if target_ancestor_ids.contains(&folder.id) {
            result.record_failure(
                "folder",
                id,
                AsterError::validation_error("cannot move folder into its own subfolder")
                    .to_string(),
            );
            continue;
        }
        let name_key = FoldedName::new(&folder.name).key();
        if matches!(target_folder_names.get(&name_key), Some(existing_id) if *existing_id != folder.id)
        {
            result.record_failure(
                "folder",
                id,
                AsterError::validation_error(format!(
                    "folder '{}' already exists in target folder",
                    folder.name
                ))
                .to_string(),
            );
            continue;
        }

        if folder.parent_id != target_folder_id
            && let Err(error) =
                crate::services::files::folder::hierarchy::ensure_subtree_placement_on(
                    state.writer_db(),
                    scope,
                    folder.id,
                    target_ancestor_ids.len(),
                )
                .await
        {
            result.record_failure("folder", id, error.to_string());
            continue;
        }
        result.record_success();
        if folder.parent_id != target_folder_id {
            folder_ids_to_move.insert(folder.id);
        }
        target_folder_names.insert(name_key, folder.id);
    }

    if !file_ids_to_move.is_empty() || !folder_ids_to_move.is_empty() {
        let now = state
            .clock()
            .now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
                "a batch move transaction",
            ))?;
        let file_ids_to_move: Vec<i64> = file_ids_to_move.into_iter().collect();
        let folder_ids_to_move: Vec<i64> = folder_ids_to_move.into_iter().collect();
        let file_parent_ids: Vec<Option<i64>> = file_ids_to_move
            .iter()
            .flat_map(|id| file_map.get(id).into_iter())
            .flat_map(|file| [file.folder_id, target_folder_id])
            .collect();
        let folder_parent_ids: Vec<Option<i64>> = folder_ids_to_move
            .iter()
            .flat_map(|id| folder_map.get(id).into_iter())
            .flat_map(|folder| [folder.parent_id, target_folder_id])
            .collect();

        transaction::with_transaction_effects(
            state.writer_db(),
            StorageCommitEffects::new(state),
            async |txn, effects| {
                let access = crate::services::workspace::scope::authorize_workspace_mutation_on(
                    txn,
                    scope,
                    crate::services::workspace::scope::WorkspaceOperation::Move,
                    &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
                )
                .await?;
                if let Some(target_folder_id) = target_folder_id {
                    let target = folder_repo::lock_by_id(txn, target_folder_id).await?;
                    access.folder(&target).await?;
                    storage::ensure_active_folder_scope(&target, scope)?;
                }
                let mut locked_file_ids = file_ids_to_move.clone();
                locked_file_ids.sort_unstable();
                let mut before_files = Vec::with_capacity(locked_file_ids.len());
                for file_id in locked_file_ids {
                    let Some(snapshot) = file_map.get(&file_id) else {
                        return Err(AsterError::record_not_found(format!(
                            "file #{file_id} disappeared during move"
                        )));
                    };
                    let current = crate::services::files::lock::enforce_file_mutation_on(
                        txn,
                        snapshot,
                        &crate::services::files::lock::SubmittedLockCredentials::none(),
                        state.clock(),
                    )
                    .await?;
                    storage::ensure_active_file_scope(&current, scope)?;
                    before_files.push(current);
                }
                let before_folders = revalidate_batch_folder_move(
                    txn,
                    scope,
                    &folder_ids_to_move,
                    target_folder_id,
                    state.clock(),
                )
                .await?;
                // 成员移出集合必须以事务内锁定后的当前 parent 为准。请求前的 file_map
                // 可能已被并发 MOVE 改变，不能让旧 parent 的校验覆盖另一个当前集合。
                let parents: BTreeSet<_> = before_files
                    .iter()
                    .map(|file| file.folder_id)
                    .chain(before_folders.iter().map(|folder| folder.parent_id))
                    .chain(std::iter::once(target_folder_id))
                    .collect();
                for parent in parents {
                    access
                        .collection(
                            parent,
                            &crate::services::files::lock::SubmittedLockCredentials::none(),
                        )
                        .await?;
                }
                let activity = crate::services::workspace::activity::ActivityContext::actor(
                    txn,
                    state.account_store(),
                    scope.actor_user_id(),
                    crate::services::workspace::activity::ActivitySource::Rest,
                )
                .await?;
                let mut batch = crate::services::workspace::activity::ActivityBatch::new(&activity);
                for before in &before_files {
                    if before.folder_id != target_folder_id {
                        batch.file_moved(before, target_folder_id)?;
                    }
                }
                for before in &before_folders {
                    if before.parent_id != target_folder_id {
                        batch.folder_moved(before, target_folder_id)?;
                    }
                }
                // Capture source paths before moving selected folders. Every activity remains atomic
                // with both the bulk metadata write and the attribution update.
                batch.persist(txn).await?;
                file_repo::move_many_to_folder(txn, &file_ids_to_move, target_folder_id, now)
                    .await?;
                folder_repo::move_many_to_parent(txn, &folder_ids_to_move, target_folder_id, now)
                    .await?;

                if !file_ids_to_move.is_empty() {
                    effects.publish_storage_change(storage_change::StorageChangeEvent::new(
                        storage_change::StorageChangeKind::FileUpdated,
                        scope,
                        file_ids_to_move,
                        vec![],
                        file_parent_ids,
                    ));
                }
                if !folder_ids_to_move.is_empty() {
                    effects.publish_storage_change(storage_change::StorageChangeEvent::new(
                        storage_change::StorageChangeKind::FolderUpdated,
                        scope,
                        vec![],
                        folder_ids_to_move,
                        folder_parent_ids,
                    ));
                }
                Ok::<_, AsterError>(())
            },
        )
        .await?;
    }

    Ok(result)
}

async fn revalidate_batch_folder_move<C: aster_forge_db::transaction::InTransaction>(
    db: &C,
    scope: WorkspaceStorageScope,
    folder_ids_to_move: &[i64],
    target_folder_id: Option<i64>,
    clock: &aster_forge_db::clock::Clock,
) -> Result<Vec<folder::Model>> {
    let Some(first_folder_id) = folder_ids_to_move.first().copied() else {
        return Ok(Vec::new());
    };
    let workspace_snapshot = folder_repo::find_by_id(db, first_folder_id).await?;
    storage::ensure_active_folder_scope(&workspace_snapshot, scope)?;
    crate::services::files::lock::lock_workspace_for_mutation_on(
        db,
        crate::services::files::lock::LockWorkspace::from_folder(&workspace_snapshot)?,
        clock,
    )
    .await?;
    let initial_target_chain = load_active_chain_on(db, scope, target_folder_id).await?;
    let mut lock_ids: Vec<i64> = folder_ids_to_move.to_vec();
    lock_ids.extend(initial_target_chain.iter().map(|folder| folder.id));
    lock_folder_ids_in_order(db, &lock_ids).await?;

    let target_chain = load_active_chain_on(db, scope, target_folder_id).await?;
    let mut before = Vec::with_capacity(folder_ids_to_move.len());
    for &folder_id in folder_ids_to_move {
        let folder = folder_repo::lock_by_id(db, folder_id).await?;
        storage::ensure_active_folder_scope(&folder, scope)?;
        let current = crate::services::files::lock::enforce_folder_mutation_on(
            db,
            &folder,
            aster_drive_model::types::LockDepth::Infinity,
            &crate::services::files::lock::SubmittedLockCredentials::none(),
            clock,
        )
        .await?;
        if target_chain.iter().any(|ancestor| ancestor.id == folder_id) {
            return Err(AsterError::validation_error(
                "cannot move folder into its own subfolder",
            ));
        }
        if current.parent_id != target_folder_id {
            crate::services::files::folder::hierarchy::ensure_subtree_placement_on(
                db,
                scope,
                folder_id,
                target_chain.len(),
            )
            .await?;
        }
        before.push(current);
    }

    Ok(before)
}

async fn lock_folder_ids_in_order<C: aster_forge_db::transaction::InTransaction>(
    db: &C,
    ids: &[i64],
) -> Result<()> {
    let mut ids: Vec<i64> = ids.to_vec();
    ids.sort_unstable();
    ids.dedup();
    for id in ids {
        folder_repo::lock_by_id(db, id).await?;
    }
    Ok(())
}

/// 批量移动（target_folder_id = None 表示移到根目录）
pub async fn batch_move(
    state: &PrimaryAppState,
    user_id: i64,
    file_ids: &[i64],
    folder_ids: &[i64],
    target_folder_id: Option<i64>,
) -> Result<BatchResult> {
    batch_move_in_scope(
        state,
        WorkspaceStorageScope::Personal { user_id },
        file_ids,
        folder_ids,
        target_folder_id,
    )
    .await
}

/// 团队空间批量移动（target_folder_id = None 表示移到团队根目录）
pub async fn batch_move_team(
    state: &PrimaryAppState,
    team_id: i64,
    user_id: i64,
    file_ids: &[i64],
    folder_ids: &[i64],
    target_folder_id: Option<i64>,
) -> Result<BatchResult> {
    batch_move_in_scope(
        state,
        WorkspaceStorageScope::Team {
            team_id,
            actor_user_id: user_id,
        },
        file_ids,
        folder_ids,
        target_folder_id,
    )
    .await
}
