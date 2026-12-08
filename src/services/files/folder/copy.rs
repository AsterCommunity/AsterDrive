//! 文件夹服务子模块：`copy`。

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
};

use sea_orm::Set;

use crate::db::repository::folder_repo;
use crate::errors::{AsterError, Result};
use crate::runtime::PrimaryAppState;
use crate::services::{
    events::storage_change,
    workspace::models::FolderInfo,
    workspace::storage::{self, WorkspaceStorageScope, load_scope_actor_username},
};
use aster_drive_model::entities::{file, folder};

use super::{
    FolderTreeTraversalLimits, collect_folder_tree_in_scope, ensure_folder_model_in_scope,
};

const MAX_COPY_NAME_RETRIES: usize = 32;

#[derive(Clone, Copy)]
struct FrontierFolderCopy {
    src_folder_id: i64,
    dest_folder_id: i64,
}

struct PlannedChildFolderCopy {
    src_folder_id: i64,
    dest_parent_id: i64,
    dest_name: String,
    policy_id: Option<i64>,
    icon_kind: aster_drive_model::types::FolderIconKind,
    icon_value: Option<String>,
}

struct FolderTreeCopySnapshot {
    files_by_parent: HashMap<i64, Vec<file::Model>>,
    folders_by_parent: HashMap<i64, Vec<folder::Model>>,
}

impl FolderTreeCopySnapshot {
    fn height(&self, root_id: i64) -> Result<usize> {
        let mut frontier = vec![root_id];
        let mut seen = HashSet::new();
        let mut height = 0;
        while !frontier.is_empty() {
            super::hierarchy::ensure_result_depth(height, 1)?;
            height += 1;
            let mut next = Vec::new();
            for id in frontier {
                if !seen.insert(id) {
                    return Err(AsterError::validation_error(
                        "folder copy snapshot contains a cycle",
                    ));
                }
                next.extend(
                    self.folders_by_parent
                        .get(&id)
                        .into_iter()
                        .flatten()
                        .map(|folder| folder.id),
                );
            }
            frontier = next;
        }
        let expected = self.folders_by_parent.values().map(Vec::len).sum::<usize>() + 1;
        if seen.len() != expected {
            return Err(AsterError::validation_error(
                "folder tree changed while preparing copy snapshot",
            ));
        }
        Ok(height)
    }
}

struct FolderTreeCopyOptions {
    traversal_limits: Option<FolderTreeTraversalLimits>,
    copy_user_properties: bool,
    activity: Option<crate::services::workspace::activity::ActivityContext>,
}

async fn copy_frontier_files_between_scopes(
    state: &PrimaryAppState,
    dest_scope: WorkspaceStorageScope,
    frontier: &[FrontierFolderCopy],
    snapshot: &FolderTreeCopySnapshot,
    copy_user_properties: bool,
    activity: &crate::services::workspace::activity::ActivityContext,
) -> Result<i64> {
    if frontier.is_empty() {
        return Ok(0);
    }

    let src_folder_ids: Vec<i64> = frontier.iter().map(|item| item.src_folder_id).collect();
    let dest_by_src: HashMap<i64, i64> = frontier
        .iter()
        .map(|item| (item.src_folder_id, item.dest_folder_id))
        .collect();

    let files: Vec<_> = src_folder_ids
        .iter()
        .flat_map(|id| {
            snapshot
                .files_by_parent
                .get(id)
                .into_iter()
                .flatten()
                .cloned()
        })
        .collect();
    let copy_specs: Vec<crate::services::files::file::BatchDuplicateFileRecordTargetSpec<'_>> =
        files
            .iter()
            .map(|file| {
                let src_folder_id = file.folder_id.ok_or_else(|| {
                    AsterError::internal_error(format!(
                        "folder copy encountered root file #{} in batched frontier load",
                        file.id
                    ))
                })?;
                let dest_folder_id = dest_by_src.get(&src_folder_id).copied().ok_or_else(|| {
                    AsterError::internal_error(format!(
                        "missing destination folder mapping for source folder #{src_folder_id}"
                    ))
                })?;
                Ok(
                    crate::services::files::file::BatchDuplicateFileRecordTargetSpec {
                        dest_name: Cow::Borrowed(file.name.as_str()),
                        src: file,
                        dest_folder_id,
                    },
                )
            })
            .collect::<Result<_>>()?;

    crate::services::files::file::batch_duplicate_file_records_to_mixed_folders_in_scope(
        state,
        dest_scope,
        &copy_specs,
        if copy_user_properties {
            crate::services::files::file::CopiedFilePropertyMode::CopyUserProperties
        } else {
            crate::services::files::file::CopiedFilePropertyMode::None
        },
        activity,
    )
    .await
}

async fn load_frontier_child_plans_between_scopes(
    preserve_policy_id: bool,
    frontier: &[FrontierFolderCopy],
    snapshot: &FolderTreeCopySnapshot,
) -> Result<Vec<PlannedChildFolderCopy>> {
    if frontier.is_empty() {
        return Ok(vec![]);
    }

    let src_folder_ids: Vec<i64> = frontier.iter().map(|item| item.src_folder_id).collect();
    let dest_by_src: HashMap<i64, i64> = frontier
        .iter()
        .map(|item| (item.src_folder_id, item.dest_folder_id))
        .collect();

    let children: Vec<_> = src_folder_ids
        .iter()
        .flat_map(|id| {
            snapshot
                .folders_by_parent
                .get(id)
                .into_iter()
                .flatten()
                .cloned()
        })
        .collect();
    if children.is_empty() {
        return Ok(vec![]);
    }

    children
        .iter()
        .map(|child| {
            let src_parent_id = child.parent_id.ok_or_else(|| {
                AsterError::internal_error(format!(
                    "child folder #{} has no parent during frontier copy",
                    child.id
                ))
            })?;
            let dest_parent_id = dest_by_src.get(&src_parent_id).copied().ok_or_else(|| {
                AsterError::internal_error(format!(
                    "missing destination parent mapping for source folder #{src_parent_id}"
                ))
            })?;
            Ok(PlannedChildFolderCopy {
                src_folder_id: child.id,
                dest_parent_id,
                dest_name: child.name.clone(),
                policy_id: preserve_policy_id.then_some(child.policy_id).flatten(),
                icon_kind: child.icon_kind,
                icon_value: child.icon_value.clone(),
            })
        })
        .collect()
}

async fn create_frontier_children_from_plans_in_scope(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    child_plans: Vec<PlannedChildFolderCopy>,
    activity: &crate::services::workspace::activity::ActivityContext,
) -> Result<Vec<FrontierFolderCopy>> {
    if child_plans.is_empty() {
        return Ok(vec![]);
    }

    let db = state.writer_db();
    let mut dest_parent_ids: Vec<i64> =
        child_plans.iter().map(|plan| plan.dest_parent_id).collect();
    dest_parent_ids.sort_unstable();
    dest_parent_ids.dedup();

    let now =
        state
            .forge_stores
            .clock
            .now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
                "a workspace mutation transaction",
            ))?;
    let created_by_username = load_scope_actor_username(db, scope).await?;
    let models: Vec<folder::ActiveModel> = child_plans
        .iter()
        .map(|plan| folder::ActiveModel {
            name: Set(plan.dest_name.clone()),
            parent_id: Set(Some(plan.dest_parent_id)),
            team_id: Set(scope.team_id()),
            owner_user_id: Set(scope.owner_user_id()),
            created_by_user_id: Set(Some(scope.actor_user_id())),
            created_by_username: Set(created_by_username.clone()),
            policy_id: Set(plan.policy_id),
            icon_kind: Set(plan.icon_kind),
            icon_value: Set(plan.icon_value.clone()),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        })
        .collect();
    let txn = aster_forge_db::transaction::begin(db).await?;
    let access = crate::services::workspace::scope::authorize_workspace_on(
        &txn,
        scope,
        crate::services::workspace::scope::WorkspaceOperation::Copy,
        &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
        &state.forge_stores.clock,
    )
    .await?;
    for parent_id in &dest_parent_ids {
        access
            .collection(
                Some(*parent_id),
                &crate::services::files::lock::SubmittedLockCredentials::none(),
            )
            .await?;
    }
    for parent_id in &dest_parent_ids {
        super::hierarchy::ensure_insertion_depth_on(&txn, scope, Some(*parent_id), 1).await?;
    }
    folder_repo::create_many(&txn, models).await?;

    let created_children = match scope {
        WorkspaceStorageScope::Personal { user_id } => {
            folder_repo::find_children_in_parents(&txn, user_id, &dest_parent_ids).await?
        }
        WorkspaceStorageScope::Team { team_id, .. } => {
            folder_repo::find_team_children_in_parents(&txn, team_id, &dest_parent_ids).await?
        }
    };
    let source_ids = child_plans
        .iter()
        .map(|plan| plan.src_folder_id)
        .collect::<Vec<_>>();
    let sources = folder_repo::find_by_ids(&txn, &source_ids)
        .await?
        .into_iter()
        .map(|folder| (folder.id, folder))
        .collect::<HashMap<_, _>>();
    let expected = child_plans
        .iter()
        .map(|plan| {
            (
                (Some(plan.dest_parent_id), plan.dest_name.as_str()),
                plan.src_folder_id,
            )
        })
        .collect::<HashMap<_, _>>();
    let mut activities = crate::services::workspace::activity::ActivityBatch::new(activity);
    for child in &created_children {
        if let Some(source_id) = expected.get(&(child.parent_id, child.name.as_str())) {
            let source = sources
                .get(source_id)
                .ok_or_else(|| AsterError::internal_error("copied folder source missing"))?;
            activities.folder_copied(source, child);
        }
    }
    activities.persist(&txn).await?;
    aster_forge_db::transaction::commit(txn).await?;
    let created_by_parent_and_name: HashMap<(i64, String), i64> = created_children
        .into_iter()
        .filter_map(|child| {
            child
                .parent_id
                .map(|parent_id| ((parent_id, child.name), child.id))
        })
        .collect();

    child_plans
        .into_iter()
        .map(|plan| {
            let key = (plan.dest_parent_id, plan.dest_name);
            let dest_folder_id =
                created_by_parent_and_name
                    .get(&key)
                    .copied()
                    .ok_or_else(|| {
                        AsterError::internal_error(format!(
                            "failed to reload copied folder '{}' under parent #{}",
                            key.1, key.0
                        ))
                    })?;
            Ok(FrontierFolderCopy {
                src_folder_id: plan.src_folder_id,
                dest_folder_id,
            })
        })
        .collect()
}

pub(crate) async fn copy_folder_tree_in_scope_with_user_properties(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    src_folder_id: i64,
    dest_parent_id: Option<i64>,
    dest_name: &str,
    traversal_limits: Option<FolderTreeTraversalLimits>,
) -> Result<(folder::Model, i64)> {
    copy_folder_tree_between_scopes(
        state,
        scope,
        scope,
        src_folder_id,
        dest_parent_id,
        dest_name,
        FolderTreeCopyOptions {
            traversal_limits,
            copy_user_properties: true,
            // Deliberately the operation's start time, read before any lock: the tree is copied
            // in several transactions whose records share one time, and no single lock covers
            // them all.
            activity: Some(
                crate::services::workspace::activity::ActivityContext::actor(
                    state.writer_db(),
                    scope.actor_user_id(),
                    crate::services::workspace::activity::ActivitySource::Webdav,
                    state.forge_stores.clock.now_unlocked(
                        aster_forge_db::clock::WaitBound::RowLocksOf(
                            "a workspace mutation transaction",
                        ),
                    )?,
                )
                .await?,
            ),
        },
    )
    .await
}

#[cfg(test)]
pub(crate) async fn copy_folder_tree_in_scope(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    src_folder_id: i64,
    dest_parent_id: Option<i64>,
    dest_name: &str,
    traversal_limits: Option<FolderTreeTraversalLimits>,
) -> Result<(folder::Model, i64)> {
    copy_folder_tree_between_scopes(
        state,
        scope,
        scope,
        src_folder_id,
        dest_parent_id,
        dest_name,
        FolderTreeCopyOptions {
            traversal_limits,
            copy_user_properties: false,
            activity: None,
        },
    )
    .await
}

async fn copy_folder_tree_between_scopes(
    state: &PrimaryAppState,
    source_scope: WorkspaceStorageScope,
    dest_scope: WorkspaceStorageScope,
    src_folder_id: i64,
    dest_parent_id: Option<i64>,
    dest_name: &str,
    options: FolderTreeCopyOptions,
) -> Result<(folder::Model, i64)> {
    let db = state.writer_db();
    let src_folder = folder_repo::find_by_id(db, src_folder_id).await?;
    ensure_folder_model_in_scope(&src_folder, source_scope)?;
    // Freeze a bounded source inventory before publishing any output. A live
    // traversal could rediscover output moved into the source during the copy.
    let limits = options
        .traversal_limits
        .unwrap_or(super::REST_FOLDER_TREE_LIMITS);
    let snapshot = {
        let (files, folder_ids) =
            collect_folder_tree_in_scope(db, source_scope, src_folder_id, false, Some(limits))
                .await?;
        let folders = folder_repo::find_by_ids(db, &folder_ids).await?;
        if folders.len() != folder_ids.len() {
            return Err(AsterError::internal_error(
                "folder tree changed while preparing bounded copy snapshot",
            ));
        }
        let mut files_by_parent = HashMap::<i64, Vec<file::Model>>::new();
        for file in files {
            let parent_id = file.folder_id.ok_or_else(|| {
                AsterError::internal_error(
                    "bounded folder copy snapshot contains a root-level file",
                )
            })?;
            files_by_parent.entry(parent_id).or_default().push(file);
        }
        let mut folders_by_parent = HashMap::<i64, Vec<folder::Model>>::new();
        for folder in folders {
            if folder.id == src_folder_id {
                continue;
            }
            let parent_id = folder.parent_id.ok_or_else(|| {
                AsterError::internal_error(
                    "bounded folder copy snapshot contains a detached child folder",
                )
            })?;
            folders_by_parent.entry(parent_id).or_default().push(folder);
        }
        FolderTreeCopySnapshot {
            files_by_parent,
            folders_by_parent,
        }
    };
    let created_by_username = load_scope_actor_username(db, dest_scope).await?;
    let preserve_policy_id = same_workspace_resource(source_scope, dest_scope);

    let creation_txn = aster_forge_db::transaction::begin(db).await?;
    let access = crate::services::workspace::scope::authorize_workspace_on(
        &creation_txn,
        dest_scope,
        crate::services::workspace::scope::WorkspaceOperation::Copy,
        &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
        &state.forge_stores.clock,
    )
    .await?;
    let now = access.now();
    access
        .collection(
            dest_parent_id,
            &crate::services::files::lock::SubmittedLockCredentials::none(),
        )
        .await?;
    super::hierarchy::ensure_insertion_depth_on(
        &creation_txn,
        dest_scope,
        dest_parent_id,
        snapshot.height(src_folder_id)?,
    )
    .await?;
    let activity = match options.activity {
        Some(ref context) => context.clone(),
        None => {
            crate::services::workspace::activity::ActivityContext::actor(
                &creation_txn,
                dest_scope.actor_user_id(),
                crate::services::workspace::activity::ActivitySource::Rest,
                now,
            )
            .await?
        }
    };
    let new_folder = folder_repo::create(
        &creation_txn,
        folder::ActiveModel {
            name: Set(dest_name.to_string()),
            parent_id: Set(dest_parent_id),
            team_id: Set(dest_scope.team_id()),
            owner_user_id: Set(dest_scope.owner_user_id()),
            created_by_user_id: Set(Some(dest_scope.actor_user_id())),
            created_by_username: Set(created_by_username),
            policy_id: Set(preserve_policy_id.then_some(src_folder.policy_id).flatten()),
            icon_kind: Set(src_folder.icon_kind),
            icon_value: Set(src_folder.icon_value.clone()),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        },
    )
    .await?;
    crate::services::workspace::activity::folder_copied(
        &creation_txn,
        &activity,
        &src_folder,
        &new_folder,
    )
    .await?;

    aster_forge_db::transaction::commit(creation_txn).await?;
    let mut frontier = vec![FrontierFolderCopy {
        src_folder_id,
        dest_folder_id: new_folder.id,
    }];
    let mut storage_delta = 0i64;
    while !frontier.is_empty() {
        // 先并发完成当前层的“文件批量复制”和“下一层子目录读取”，
        // 但把子目录真正写库放在文件复制成功之后，避免扩大失败时的半成品范围。
        let (frontier_storage_delta, child_plans) = tokio::try_join!(
            copy_frontier_files_between_scopes(
                state,
                dest_scope,
                &frontier,
                &snapshot,
                options.copy_user_properties,
                &activity
            ),
            load_frontier_child_plans_between_scopes(preserve_policy_id, &frontier, &snapshot,),
        )?;
        storage_delta = storage_delta
            .checked_add(frontier_storage_delta)
            .ok_or_else(|| AsterError::internal_error("folder copy storage delta overflow"))?;
        frontier =
            create_frontier_children_from_plans_in_scope(state, dest_scope, child_plans, &activity)
                .await?;
    }

    Ok((new_folder, storage_delta))
}

pub(crate) async fn copy_folder_in_scope(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    src_id: i64,
    dest_parent_id: Option<i64>,
) -> Result<folder::Model> {
    copy_folder_between_scopes(state, scope, scope, src_id, dest_parent_id, None).await
}

pub(crate) async fn copy_folder_between_scopes(
    state: &PrimaryAppState,
    source_scope: WorkspaceStorageScope,
    dest_scope: WorkspaceStorageScope,
    src_id: i64,
    dest_parent_id: Option<i64>,
    activity: Option<&crate::services::workspace::activity::ActivityContext>,
) -> Result<folder::Model> {
    let db = state.writer_db();
    tracing::debug!(
        source_scope = ?source_scope,
        dest_scope = ?dest_scope,
        src_folder_id = src_id,
        dest_parent_id,
        "copying folder tree"
    );
    let src = storage::verify_folder_access(state, source_scope, src_id).await?;

    if let Some(parent_id) = dest_parent_id {
        storage::verify_folder_access(state, dest_scope, parent_id).await?;

        if same_workspace_resource(source_scope, dest_scope) {
            let chain =
                super::hierarchy::load_active_chain_on(db, dest_scope, Some(parent_id)).await?;
            if chain.iter().any(|folder| folder.id == src_id) {
                return Err(AsterError::validation_error(
                    "cannot copy folder into its own subfolder",
                ));
            }
        }
    }

    let mut dest_name = src.name.clone();
    for _ in 0..MAX_COPY_NAME_RETRIES {
        let exists = match dest_scope {
            WorkspaceStorageScope::Personal { user_id } => {
                folder_repo::find_by_name_in_parent(db, user_id, dest_parent_id, &dest_name)
                    .await?
                    .is_some()
            }
            WorkspaceStorageScope::Team { team_id, .. } => {
                folder_repo::find_by_name_in_team_parent(db, team_id, dest_parent_id, &dest_name)
                    .await?
                    .is_some()
            }
        };

        if exists {
            dest_name = aster_forge_validation::filename::next_copy_name(&dest_name);
            continue;
        }

        match copy_folder_tree_between_scopes(
            state,
            source_scope,
            dest_scope,
            src_id,
            dest_parent_id,
            &dest_name,
            FolderTreeCopyOptions {
                traversal_limits: None,
                copy_user_properties: false,
                activity: activity.cloned(),
            },
        )
        .await
        {
            Ok((copied, storage_delta)) => {
                storage_change::publish(
                    state,
                    storage_change::StorageChangeEvent::new(
                        storage_change::StorageChangeKind::FolderCreated,
                        dest_scope,
                        vec![],
                        vec![copied.id],
                        vec![copied.parent_id],
                    )
                    .with_storage_delta(storage_delta),
                );
                tracing::debug!(
                    source_scope = ?source_scope,
                    dest_scope = ?dest_scope,
                    src_folder_id = src_id,
                    copied_folder_id = copied.id,
                    parent_id = copied.parent_id,
                    name = %copied.name,
                    "copied folder tree"
                );
                return Ok(copied);
            }
            Err(err) if folder_repo::is_duplicate_name_error(&err, &dest_name) => {
                dest_name = aster_forge_validation::filename::next_copy_name(&dest_name);
            }
            Err(err) => return Err(err),
        }
    }

    Err(AsterError::validation_error(format!(
        "failed to allocate a unique copy name for '{}'",
        src.name
    )))
}

fn same_workspace_resource(left: WorkspaceStorageScope, right: WorkspaceStorageScope) -> bool {
    match (left, right) {
        (
            WorkspaceStorageScope::Personal { user_id: left_id },
            WorkspaceStorageScope::Personal { user_id: right_id },
        ) => left_id == right_id,
        (
            WorkspaceStorageScope::Team {
                team_id: left_id, ..
            },
            WorkspaceStorageScope::Team {
                team_id: right_id, ..
            },
        ) => left_id == right_id,
        _ => false,
    }
}

/// 复制文件夹（递归复制所有文件和子文件夹）
///
/// `dest_parent_id = None` 表示复制到根目录。
pub async fn copy_folder(
    state: &PrimaryAppState,
    src_id: i64,
    user_id: i64,
    dest_parent_id: Option<i64>,
) -> Result<FolderInfo> {
    copy_folder_in_scope(
        state,
        WorkspaceStorageScope::Personal { user_id },
        src_id,
        dest_parent_id,
    )
    .await
    .map(Into::into)
}
