//! 文件夹服务子模块：`mutation`。
//!
//! 这里负责文件夹的写操作以及详情页的派生信息：
//! - 创建、软删除、更新/移动、锁定状态。
//! - 为个人空间和团队空间共用同一套 scope-aware 实现。
//! - 详情接口额外计算 `storage_used`，但列表接口不走这段递归统计。

use aster_forge_db::transaction;
use std::collections::BTreeSet;

use chrono::Utc;
use sea_orm::{ActiveModelTrait, ConnectionTrait, Set};

use crate::api::api_error_code::ApiErrorCode;
use crate::db::repository::{file_repo, folder_repo, policy_repo, revision_repo};
use crate::errors::{AsterError, Result, auth_forbidden_with_code};
use crate::runtime::{SharedRuntimeState, StorageChangeRuntimeState, TaskRuntimeState};
use crate::services::{
    commit_effects::StorageCommitEffects,
    events::storage_change,
    workspace::models::FolderInfo,
    workspace::scope::{WorkspaceResourceScope, ensure_folder_resource_scope},
    workspace::storage::{self, WorkspaceStorageScope, load_scope_actor_username},
};
use aster_drive_model::entities::{file, folder};
use aster_drive_model::types::EntityType;
use aster_forge_api::NullablePatch;
use aster_forge_utils::numbers::u64_to_usize;

use super::hierarchy::load_active_chain_on;
use super::{collect_folder_tree_in_scope, ensure_folder_model_in_scope};

const STORAGE_USED_VERSION_SUM_CHUNK_SIZE: usize = 500;
const STORAGE_USED_FOLDER_QUERY_CHUNK_SIZE: usize = 500;
const STORAGE_USED_FILE_PAGE_SIZE: u64 = 500;

/// `storage_used` 是配额口径，不是物理 blob 占用。
///
/// 文件夹统计需要把当前文件大小和历史版本大小都加进去；这里用 checked add，
/// 避免极端脏数据把 i64 加爆后静默回绕。`context` 用闭包是因为正常路径不会溢出，
/// 不该在热循环里为每个文件提前分配错误消息字符串。
fn add_checked<F, D>(total: &mut i64, value: i64, context: F) -> Result<()>
where
    F: FnOnce() -> D,
    D: std::fmt::Display,
{
    *total = total.checked_add(value).ok_or_else(|| {
        AsterError::internal_error(format!("folder storage_used overflow: {}", context()))
    })?;
    Ok(())
}

/// 读取一批文件夹下的活跃文件 id 和当前大小。
///
/// 只查 `(id, size)`，并通过 `after_id` 做 cursor 分页；调用方处理完当前页后
/// 立即释放 file ids，避免大目录详情把整棵树文件记录压进内存。
async fn load_file_id_size_page(
    state: &impl SharedRuntimeState,
    scope: WorkspaceResourceScope,
    folder_ids: &[i64],
    after_id: Option<i64>,
) -> Result<Vec<file_repo::FileIdSize>> {
    let file_scope = match scope {
        WorkspaceResourceScope::Personal { user_id } => file_repo::FileScope::Personal { user_id },
        WorkspaceResourceScope::Team { team_id } => file_repo::FileScope::Team { team_id },
    };
    file_repo::find_id_size_by_folders(
        state.reader_db(),
        file_scope,
        folder_ids,
        after_id,
        STORAGE_USED_FILE_PAGE_SIZE,
    )
    .await
}

/// 读取当前 BFS 层的下一层子目录 id。
///
/// 这里同样只拿 id，不加载完整 folder model；详情页只需要继续向下遍历。
async fn load_child_folder_ids(
    state: &impl SharedRuntimeState,
    scope: WorkspaceResourceScope,
    folder_ids: &[i64],
) -> Result<Vec<i64>> {
    let folder_scope = match scope {
        WorkspaceResourceScope::Personal { user_id } => {
            folder_repo::FolderScope::Personal { user_id }
        }
        WorkspaceResourceScope::Team { team_id } => folder_repo::FolderScope::Team { team_id },
    };
    folder_repo::find_child_ids_in_parents(state.reader_db(), folder_scope, folder_ids, false, None)
        .await
}

/// 递归计算文件夹详情页展示的占用空间。
///
/// 算法是分层 BFS：
/// - `frontier` 是当前层文件夹 id，按固定 chunk 查询，避免过大的 `IN (...)`。
/// - 每个 chunk 内的文件按 `files.id` cursor 分页，避免 `Vec<i64>` 随目录规模膨胀。
/// - 当前文件大小即时累加；版本大小按当前页 file ids 分块汇总。
/// - 子目录 id 进入下一层，再重复。
///
/// 这段逻辑刻意不复用 `collect_folder_tree_in_scope()`：那个 helper 会收集完整树，
/// 删除/复制场景可以接受，详情页统计大目录时不该这么做。
async fn compute_folder_storage_used(
    state: &impl SharedRuntimeState,
    scope: WorkspaceResourceScope,
    folder_id: i64,
) -> Result<i64> {
    let mut total = 0i64;
    let mut frontier = vec![folder_id];
    let mut seen = BTreeSet::new();
    let mut depth = 0;
    let file_page_size = u64_to_usize(
        STORAGE_USED_FILE_PAGE_SIZE,
        "folder storage_used file page size",
    )?;

    while !frontier.is_empty() {
        frontier.sort_unstable();
        frontier.dedup();
        super::hierarchy::ensure_result_depth(depth, 1)?;
        depth += 1;
        if frontier.iter().any(|id| !seen.insert(*id)) {
            return Err(AsterError::validation_error(
                "folder hierarchy contains a cycle",
            ));
        }
        let mut next_frontier = Vec::new();

        for folder_chunk in frontier.chunks(STORAGE_USED_FOLDER_QUERY_CHUNK_SIZE) {
            let mut after_file_id = None;
            loop {
                let files =
                    load_file_id_size_page(state, scope, folder_chunk, after_file_id).await?;
                if files.is_empty() {
                    break;
                }

                let mut file_ids = Vec::with_capacity(files.len());
                for (file_id, size) in &files {
                    add_checked(&mut total, *size, || {
                        format!("current file bytes for file #{file_id}")
                    })?;
                    file_ids.push(*file_id);
                }
                after_file_id = files.last().map(|(file_id, _)| *file_id);

                for file_id_chunk in file_ids.chunks(STORAGE_USED_VERSION_SUM_CHUNK_SIZE) {
                    let mut version_bytes = 0_i64;
                    let historical_sizes = revision_repo::sum_non_current_sizes_by_file_ids(
                        state.reader_db(),
                        file_id_chunk,
                    )
                    .await?;
                    for file_id in file_id_chunk {
                        let bytes = historical_sizes.get(file_id).copied().unwrap_or(0);
                        add_checked(&mut version_bytes, bytes, || {
                            format!("historical revision bytes for file #{file_id}")
                        })?;
                    }
                    add_checked(&mut total, version_bytes, || {
                        format!("historical revision bytes for folder #{folder_id}")
                    })?;
                }

                if files.len() < file_page_size {
                    break;
                }
            }

            let child_ids = load_child_folder_ids(state, scope, folder_chunk).await?;
            next_frontier.extend(child_ids);
        }

        frontier = next_frontier;
    }

    Ok(total)
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
pub(crate) async fn create_in_scope(
    state: &impl StorageChangeRuntimeState,
    scope: WorkspaceStorageScope,
    name: &str,
    parent_id: Option<i64>,
    lock_credentials: crate::services::files::lock::LockMutationCredentials,
    source: crate::services::workspace::activity::ActivitySource,
    access_constraints: &crate::services::workspace::scope::WorkspaceAccessConstraints,
) -> Result<folder::Model> {
    tracing::debug!(
        scope = ?scope,
        parent_id,
        name = %name,
        "creating folder"
    );
    if let WorkspaceStorageScope::Team {
        team_id,
        actor_user_id,
    } = scope
    {
        crate::services::workspace::scope::authorize_workspace_on(
            state.writer_db(),
            crate::services::workspace::scope::WorkspaceStorageScope::Team {
                team_id,
                actor_user_id,
            },
            crate::services::workspace::scope::WorkspaceOperation::ReadMetadata,
            access_constraints,
        )
        .await?;
    }

    let name = aster_forge_validation::filename::normalize_validate_name(name)?;
    let created_by_username =
        load_scope_actor_username(state.writer_db(), state.account_store(), scope).await?;
    if let Some(parent_id) = parent_id {
        let parent = folder_repo::find_by_id(state.writer_db(), parent_id).await?;
        ensure_folder_model_in_scope(&parent, scope)?;
    }

    let now = Utc::now();
    let created = transaction::with_transaction_effects(
        state.writer_db(),
        StorageCommitEffects::new(state),
        async |txn, effects| {
            let result: Result<folder::Model> = async {
                let access = crate::services::workspace::scope::authorize_workspace_mutation_on(
                    txn,
                    scope,
                    crate::services::workspace::scope::WorkspaceOperation::CreateFolder,
                    access_constraints,
                )
                .await?;
                access
                    .collection(parent_id, &lock_credentials.submitted())
                    .await?;
                let workspace = match scope {
                    WorkspaceStorageScope::Personal { user_id } => {
                        crate::services::files::lock::LockWorkspace::Personal { user_id }
                    }
                    WorkspaceStorageScope::Team { team_id, .. } => {
                        crate::services::files::lock::LockWorkspace::Team { team_id }
                    }
                };
                let submitted = lock_credentials.submitted();
                crate::services::files::lock::enforce_collection_membership_mutation_on(
                    txn, workspace, parent_id, &submitted,
                )
                .await?;
                if let Some(pid) = parent_id {
                    let parent = folder_repo::lock_by_id(txn, pid).await?;
                    ensure_folder_model_in_scope(&parent, scope)?;
                }

                super::hierarchy::ensure_insertion_depth_on(txn, scope, parent_id, 1).await?;

                if find_folder_by_name_in_scope(txn, scope, parent_id, &name)
                    .await?
                    .is_some()
                {
                    return Err(folder_repo::duplicate_name_error(&name));
                }

                crate::services::workspace::activity::create_folder(
                    txn,
                    folder::ActiveModel {
                        name: Set(name),
                        parent_id: Set(parent_id),
                        team_id: Set(scope.team_id()),
                        owner_user_id: Set(scope.owner_user_id()),
                        created_by_user_id: Set(Some(scope.actor_user_id())),
                        created_by_username: Set(created_by_username),
                        policy_id: Set(None),
                        created_at: Set(now),
                        updated_at: Set(now),
                        ..Default::default()
                    },
                    source,
                )
                .await
            }
            .await;
            let created = result?;
            effects.publish_storage_change(storage_change::StorageChangeEvent::new(
                storage_change::StorageChangeKind::FolderCreated,
                scope,
                vec![],
                vec![created.id],
                vec![created.parent_id],
            ));
            Ok::<_, AsterError>(created)
        },
    )
    .await?;
    tracing::debug!(
        scope = ?scope,
        folder_id = created.id,
        parent_id = created.parent_id,
        name = %created.name,
        "created folder"
    );
    Ok(created)
}

/// Creates a folder in the given user's personal workspace root or a
/// named parent folder.
pub async fn create(
    state: &impl StorageChangeRuntimeState,
    user_id: i64,
    name: &str,
    parent_id: Option<i64>,
) -> Result<FolderInfo> {
    create_in_scope(
        state,
        WorkspaceStorageScope::Personal { user_id },
        name,
        parent_id,
        crate::services::files::lock::LockMutationCredentials::None,
        crate::services::workspace::activity::ActivitySource::Rest,
        &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
    )
    .await
    .map(Into::into)
}

pub(crate) async fn delete_in_scope(
    state: &(impl StorageChangeRuntimeState + TaskRuntimeState),
    scope: WorkspaceStorageScope,
    folder_id: i64,
    traversal_limits: Option<super::FolderTreeTraversalLimits>,
    source: crate::services::workspace::activity::ActivitySource,
    access_constraints: &crate::services::workspace::scope::WorkspaceAccessConstraints,
) -> Result<()> {
    tracing::debug!(scope = ?scope, folder_id, "soft deleting folder tree");
    let FolderTreeDeletion {
        folder,
        file_count,
        folder_count,
    } = transaction::with_transaction_effects(
        state.writer_db(),
        StorageCommitEffects::new(state),
        async |txn, effects| {
            delete_tree_on(
                txn,
                effects,
                state.account_store(),
                scope,
                folder_id,
                traversal_limits,
                source,
                access_constraints,
                state.task_queue(),
            )
            .await
        },
    )
    .await?;
    tracing::debug!(
        scope = ?scope,
        folder_id = folder.id,
        parent_id = folder.parent_id,
        file_count,
        folder_count,
        "soft deleted folder tree"
    );
    Ok(())
}

/// Authoritative result of a folder-tree soft deletion.
pub(crate) struct FolderTreeDeletion {
    pub(crate) folder: folder::Model,
    pub(crate) file_count: usize,
    pub(crate) folder_count: usize,
}

/// Locked folder-tree snapshot used by protocol adapters that must validate another persistence
/// invariant before applying the deletion on the same transaction.
pub(crate) struct LockedFolderTreeDeletion {
    pub(crate) actor_user_id: i64,
    pub(crate) folder: folder::Model,
    pub(crate) file_ids: Vec<i64>,
    pub(crate) folder_ids: Vec<i64>,
}

pub(crate) async fn lock_tree_for_deletion_on<C: aster_forge_db::transaction::InTransaction>(
    db: &C,
    scope: WorkspaceStorageScope,
    folder_id: i64,
    traversal_limits: Option<super::FolderTreeTraversalLimits>,
    credentials: &crate::services::files::lock::SubmittedLockCredentials<'_>,
    access_constraints: &crate::services::workspace::scope::WorkspaceAccessConstraints,
    task_queue: &aster_forge_tasks::TaskQueue,
) -> Result<LockedFolderTreeDeletion> {
    crate::services::files::trash::coordination::admit_mutation_on(db, scope, task_queue).await?;
    let access = crate::services::workspace::scope::authorize_workspace_mutation_on(
        db,
        scope,
        crate::services::workspace::scope::WorkspaceOperation::Delete,
        access_constraints,
    )
    .await?;
    let snapshot = folder_repo::find_by_id(db, folder_id).await?;
    access.folder(&snapshot).await?;
    // Infinity evaluator 同时检查当前实体、祖先和所有已加锁的 canonical 后代。
    let folder = crate::services::files::lock::enforce_folder_mutation_on(
        db,
        &snapshot,
        aster_drive_model::types::LockDepth::Infinity,
        credentials,
    )
    .await?;
    let workspace = crate::services::files::lock::LockWorkspace::from_folder(&folder)?;
    crate::services::files::lock::enforce_collection_membership_mutation_on(
        db,
        workspace,
        folder.parent_id,
        credentials,
    )
    .await?;
    let (files, folder_ids) =
        collect_locked_folder_tree_in_scope(db, scope, folder_id, traversal_limits).await?;
    Ok(LockedFolderTreeDeletion {
        actor_user_id: scope.actor_user_id(),
        folder,
        file_ids: files.into_iter().map(|file| file.id).collect(),
        folder_ids,
    })
}

pub(crate) async fn apply_locked_tree_deletion_on<C: ConnectionTrait>(
    db: &C,
    accounts: &aster_forge_auth::accounts::AccountStore,
    locked: LockedFolderTreeDeletion,
    now: chrono::DateTime<Utc>,
    source: crate::services::workspace::activity::ActivitySource,
) -> Result<FolderTreeDeletion> {
    let file_count = locked.file_ids.len();
    let folder_count = locked.folder_ids.len();
    let ctx = crate::services::workspace::activity::ActivityContext::actor(
        db,
        accounts,
        locked.actor_user_id,
        source,
    )
    .await?;
    for ids in locked.file_ids.chunks(200) {
        let files = file_repo::find_by_ids(db, ids).await?;
        let mut batch = crate::services::workspace::activity::ActivityBatch::new(&ctx);
        for before in &files {
            batch.file_lifecycle(before, aster_drive_model::types::AuditAction::FileDelete)?;
        }
        batch.persist(db).await?;
    }
    for ids in locked.folder_ids.chunks(200) {
        let folders = folder_repo::find_by_ids(db, ids).await?;
        let mut batch = crate::services::workspace::activity::ActivityBatch::new(&ctx);
        for before in &folders {
            batch.folder_lifecycle(before, aster_drive_model::types::AuditAction::FolderDelete)?;
        }
        batch.persist(db).await?;
    }
    file_repo::soft_delete_many(db, &locked.file_ids, now).await?;
    folder_repo::soft_delete_many(db, &locked.folder_ids, now).await?;
    Ok(FolderTreeDeletion {
        folder: locked.folder,
        file_count,
        folder_count,
    })
}

/// Soft-deletes a folder tree on the caller's transaction and records the
/// `FolderTrashed` event and the path chain invalidation in `effects`.
///
/// The tree is locked before it is re-read, so a concurrent move or child
/// creation cannot leave part of the tree outside the deletion.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
#[expect(
    clippy::too_many_arguments,
    reason = "the tree deletion carries the transaction, effects, account store, storage scope, traversal limits, source and access constraints"
)]
pub(crate) async fn delete_tree_on<C>(
    txn: &C,
    effects: &mut StorageCommitEffects,
    accounts: &aster_forge_auth::accounts::AccountStore,
    scope: WorkspaceStorageScope,
    folder_id: i64,
    traversal_limits: Option<super::FolderTreeTraversalLimits>,
    source: crate::services::workspace::activity::ActivitySource,
    access_constraints: &crate::services::workspace::scope::WorkspaceAccessConstraints,
    task_queue: &aster_forge_tasks::TaskQueue,
) -> Result<FolderTreeDeletion>
where
    C: aster_forge_db::transaction::InTransaction,
{
    let locked = lock_tree_for_deletion_on(
        txn,
        scope,
        folder_id,
        traversal_limits,
        &crate::services::files::lock::SubmittedLockCredentials::none(),
        access_constraints,
        task_queue,
    )
    .await?;
    let deletion = apply_locked_tree_deletion_on(txn, accounts, locked, Utc::now(), source).await?;
    effects.publish_storage_change(storage_change::StorageChangeEvent::new(
        storage_change::StorageChangeKind::FolderTrashed,
        scope,
        vec![],
        vec![deletion.folder.id],
        vec![deletion.folder.parent_id],
    ));
    effects
        .shared()
        .invalidate_folder_path_chains(vec![deletion.folder.id]);
    Ok(deletion)
}

/// Soft-deletes a locked folder snapshot on the caller's transaction.
///
/// Submitted credentials are validated against current canonical lock roots in
/// the same transaction. Ordinary product flows use the authoritative lock evaluator.
/// 删除文件夹（软删除 → 回收站，递归标记子项）
pub async fn delete(
    state: &(impl StorageChangeRuntimeState + TaskRuntimeState),
    id: i64,
    user_id: i64,
) -> Result<()> {
    delete_in_scope(
        state,
        WorkspaceStorageScope::Personal { user_id },
        id,
        None,
        crate::services::workspace::activity::ActivitySource::Rest,
        &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
    )
    .await
}

pub(crate) async fn get_info_with_storage_used_in_scope(
    state: &impl SharedRuntimeState,
    scope: WorkspaceStorageScope,
    folder_id: i64,
) -> Result<FolderInfo> {
    // 先走普通详情权限校验；`storage_used` 只在用户确实能读这个文件夹时计算。
    let folder = storage::verify_folder_access_for_read(state, scope, folder_id).await?;
    build_authorized_folder_info(state, scope.into(), folder).await
}

/// Reuse folder details after the caller has authorized a logical workspace resource.
pub(crate) async fn build_authorized_folder_info(
    state: &impl SharedRuntimeState,
    scope: WorkspaceResourceScope,
    folder: folder::Model,
) -> Result<FolderInfo> {
    ensure_folder_resource_scope(&folder, scope)?;
    let storage_used = compute_folder_storage_used(state, scope, folder.id).await?;
    let tags = crate::services::content::tag::load_entity_tag_map(state, scope, &[], &[folder.id])
        .await?
        .remove(&(aster_drive_model::types::EntityType::Folder, folder.id))
        .unwrap_or_default();
    let lock_states = crate::services::files::lock::load_for_scope(
        state,
        scope,
        &[],
        std::slice::from_ref(&folder),
    )
    .await?;
    let lock_state = crate::services::files::lock::state_for(
        &lock_states,
        aster_drive_model::types::EntityType::Folder,
        folder.id,
    );
    let names = crate::services::workspace::activity::display_names(
        state,
        &[folder.created_by_user_id, folder.modified_by_user_id]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>(),
    )
    .await?;
    let mut info = FolderInfo::from_model_with_storage_used(folder, storage_used)
        .with_tags(tags)
        .with_lock_state(lock_state);
    crate::services::workspace::activity::resolve_identity(&mut info.created_by, &names);
    crate::services::workspace::activity::resolve_identity(&mut info.modified_by, &names);
    Ok(info)
}

pub(crate) async fn update_in_scope(
    state: &impl StorageChangeRuntimeState,
    scope: WorkspaceStorageScope,
    id: i64,
    name: Option<String>,
    parent_id: NullablePatch<i64>,
    policy_id: NullablePatch<i64>,
    source: crate::services::workspace::activity::ActivitySource,
) -> Result<folder::Model> {
    let db = state.writer_db();
    tracing::debug!(
        scope = ?scope,
        folder_id = id,
        target_name = name.as_deref().unwrap_or(""),
        parent_patch = ?parent_id,
        policy_patch = ?policy_id,
        "updating folder metadata"
    );
    if let NullablePatch::Value(pid) = parent_id
        && pid == id
    {
        return Err(AsterError::validation_error(
            "cannot move folder into itself",
        ));
    }
    if policy_id.is_present() {
        return Err(auth_forbidden_with_code(
            ApiErrorCode::AuthAdminRequired,
            "omit policy_id from regular folder PATCH requests unless changing storage policy; binding or clearing a folder storage policy requires the admin-only folder storage policy API with an admin token",
        ));
    }

    let name = match name {
        Some(name) => Some(aster_forge_validation::filename::normalize_validate_name(
            &name,
        )?),
        None => None,
    };

    let updated = transaction::with_transaction_effects(
        db,
        StorageCommitEffects::new(state),
        async |txn, effects| {
            update_in_scope_on(
                txn,
                effects,
                state.account_store(),
                scope,
                id,
                name,
                parent_id,
                policy_id,
                source,
            )
            .await
        },
    )
    .await?;
    tracing::debug!(
        scope = ?scope,
        folder_id = updated.id,
        parent_id = updated.parent_id,
        name = %updated.name,
        policy_id = updated.policy_id,
        "updated folder metadata"
    );
    Ok(updated)
}

/// Renames or moves a folder on the caller's transaction and records the
/// `FolderUpdated` event and, for a rename or move, the path chain
/// invalidation of the folder in `effects`.
#[expect(
    clippy::too_many_arguments,
    reason = "mirrors update_in_scope plus the caller's transaction and effects"
)]
pub(crate) async fn update_in_scope_on<C>(
    txn: &C,
    effects: &mut StorageCommitEffects,
    accounts: &aster_forge_auth::accounts::AccountStore,
    scope: WorkspaceStorageScope,
    id: i64,
    name: Option<String>,
    parent_id: NullablePatch<i64>,
    policy_id: NullablePatch<i64>,
    source: crate::services::workspace::activity::ActivitySource,
) -> Result<folder::Model>
where
    C: aster_forge_db::transaction::InTransaction,
{
    let renames_or_moves = name.is_some() || parent_id.is_present();
    let (updated, previous_parent_id) =
        update_folder_row_on(txn, accounts, scope, id, name, parent_id, policy_id, source).await?;
    effects.publish_storage_change(storage_change::StorageChangeEvent::new(
        storage_change::StorageChangeKind::FolderUpdated,
        scope,
        vec![],
        vec![updated.id],
        vec![previous_parent_id, updated.parent_id],
    ));
    if renames_or_moves {
        effects
            .shared()
            .invalidate_folder_path_chains(vec![updated.id]);
    }
    Ok(updated)
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
#[expect(
    clippy::too_many_arguments,
    reason = "the folder update carries the transaction, account store, storage scope, diff fields, source and access constraints"
)]
async fn update_folder_row_on<C: aster_forge_db::transaction::InTransaction>(
    txn: &C,
    accounts: &aster_forge_auth::accounts::AccountStore,
    scope: WorkspaceStorageScope,
    id: i64,
    name: Option<String>,
    parent_id: NullablePatch<i64>,
    policy_id: NullablePatch<i64>,
    source: crate::services::workspace::activity::ActivitySource,
) -> Result<(folder::Model, Option<i64>)> {
    let access = crate::services::workspace::scope::authorize_workspace_mutation_on(
        txn,
        scope,
        crate::services::workspace::scope::WorkspaceOperation::Move,
        &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
    )
    .await?;
    let preview = folder_repo::find_by_id(txn, id).await?;
    ensure_folder_model_in_scope(&preview, scope)?;
    let preview_target_parent = match parent_id {
        NullablePatch::Absent => preview.parent_id,
        NullablePatch::Null => None,
        NullablePatch::Value(pid) => Some(pid),
    };
    access.folder(&preview).await?;
    let initial_target_chain = load_active_chain_on(txn, scope, preview_target_parent).await?;
    // 固定按 id 顺序加锁，降低多个移动操作互相等待时形成死锁的概率。
    let mut lock_ids = vec![id];
    lock_ids.extend(initial_target_chain.iter().map(|folder| folder.id));
    aster_forge_db::pause_point!("folder.move.before_resource_lock");
    lock_folder_ids_in_order(txn, &lock_ids).await?;

    let current = crate::services::files::lock::enforce_folder_mutation_on(
        txn,
        &preview,
        aster_drive_model::types::LockDepth::Infinity,
        &crate::services::files::lock::SubmittedLockCredentials::none(),
    )
    .await?;
    ensure_folder_model_in_scope(&current, scope)?;

    let target_parent = match parent_id {
        NullablePatch::Absent => current.parent_id,
        NullablePatch::Null => None,
        NullablePatch::Value(pid) => Some(pid),
    };
    let target_chain = load_active_chain_on(txn, scope, target_parent).await?;
    match target_parent != current.parent_id
        || name.as_ref().is_some_and(|name| name != &current.name)
    {
        false => {}
        true => {
            let workspace = crate::services::files::lock::LockWorkspace::from_folder(&current)?;
            crate::services::files::lock::enforce_collection_membership_mutation_on(
                txn,
                workspace,
                current.parent_id,
                &crate::services::files::lock::SubmittedLockCredentials::none(),
            )
            .await?;
            crate::services::files::lock::enforce_collection_membership_mutation_on(
                txn,
                workspace,
                target_parent,
                &crate::services::files::lock::SubmittedLockCredentials::none(),
            )
            .await?;
        }
    }
    // 目标父目录链里不能出现自己，否则会制造目录环。
    if target_chain.iter().any(|folder| folder.id == id) {
        return Err(AsterError::validation_error(
            "cannot move folder into its own subfolder",
        ));
    }

    if target_parent != current.parent_id {
        super::hierarchy::ensure_subtree_placement_on(txn, scope, id, target_chain.len()).await?;
    }

    let final_name = name.clone().unwrap_or_else(|| current.name.clone());
    if let Some(existing) =
        find_folder_by_name_in_scope(txn, scope, target_parent, &final_name).await?
        && existing.id != id
    {
        return Err(folder_repo::duplicate_name_error(&final_name));
    }

    if final_name == current.name && target_parent == current.parent_id {
        return Ok((current.clone(), current.parent_id));
    }
    let before = current.clone();
    let previous_parent_id = current.parent_id;
    let mut active: folder::ActiveModel = current.into();
    if let Some(n) = name.clone() {
        active.name = Set(n);
    }
    match parent_id {
        NullablePatch::Absent => {}
        NullablePatch::Null => active.parent_id = Set(None),
        NullablePatch::Value(pid) => active.parent_id = Set(Some(pid)),
    }
    match policy_id {
        NullablePatch::Absent => {}
        NullablePatch::Null => active.policy_id = Set(None),
        NullablePatch::Value(pid) => active.policy_id = Set(Some(pid)),
    }
    active.updated_at = Set(Utc::now());
    let mut updated = active
        .update(txn)
        .await
        .map_err(|err| folder_repo::map_name_db_err(err, &final_name))?;
    let ctx = crate::services::workspace::activity::ActivityContext::actor(
        txn,
        accounts,
        scope.actor_user_id(),
        source,
    )
    .await?;
    let action = if before.parent_id != updated.parent_id {
        aster_drive_model::types::AuditAction::FolderMove
    } else {
        aster_drive_model::types::AuditAction::FolderRename
    };
    crate::services::workspace::activity::folder_changed(txn, &ctx, &before, &mut updated, action)
        .await?;
    Ok((updated, previous_parent_id))
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
pub(crate) async fn set_icon_in_scope(
    state: &impl StorageChangeRuntimeState,
    scope: WorkspaceStorageScope,
    folder_id: i64,
    icon: super::FolderIcon,
    audit_context: Option<&crate::services::ops::audit::AuditContext>,
) -> Result<(folder::Model, folder::Model)> {
    let (icon_kind, icon_value) = icon.normalize()?;
    let (previous, updated) = transaction::with_transaction_effects(
        state.writer_db(),
        StorageCommitEffects::new(state),
        async |txn, effects| {
            let result: Result<(folder::Model, folder::Model)> = async {
                // 资源归属只说明“这是谁的目录”，不能说明 actor 有权进入该团队。
                // 在实际写入事务内取得授权，并与成员移除/团队归档共享团队行锁。
                let access = crate::services::workspace::scope::authorize_workspace_mutation_on(
                    txn,
                    scope,
                    crate::services::workspace::scope::WorkspaceOperation::UpdateMetadata,
                    &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
                )
                .await?;
                let preview = folder_repo::find_by_id(txn, folder_id).await?;
                access.folder(&preview).await?;
                let current = crate::services::files::lock::enforce_folder_mutation_on(
                    txn,
                    &preview,
                    aster_drive_model::types::LockDepth::Resource,
                    &crate::services::files::lock::SubmittedLockCredentials::none(),
                )
                .await?;
                ensure_folder_model_in_scope(&current, scope)?;
                if current.deleted_at.is_some() {
                    return Err(AsterError::folder_not_found(format!(
                        "folder #{folder_id} is in trash"
                    )));
                }

                let previous = current.clone();
                if current.icon_kind == icon_kind && current.icon_value == icon_value {
                    return Ok((previous, current));
                }
                let mut updated =
                    folder_repo::update_icon(txn, current, icon_kind, icon_value, Utc::now())
                        .await?;
                let _ = audit_context; // Request metadata stays in the security audit boundary.
                let ctx = crate::services::workspace::activity::ActivityContext::actor(
                    txn,
                    state.account_store(),
                    scope.actor_user_id(),
                    crate::services::workspace::activity::ActivitySource::Rest,
                )
                .await?;
                crate::services::workspace::activity::folder_changed(
                    txn,
                    &ctx,
                    &previous,
                    &mut updated,
                    aster_drive_model::types::AuditAction::FolderIconChange,
                )
                .await?;
                Ok((previous, updated))
            }
            .await;
            let (previous, updated) = result?;
            effects.publish_storage_change(storage_change::StorageChangeEvent::new(
                storage_change::StorageChangeKind::FolderUpdated,
                scope,
                vec![],
                vec![updated.id],
                vec![updated.parent_id],
            ));
            Ok::<_, AsterError>((previous, updated))
        },
    )
    .await?;
    Ok((previous, updated))
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
pub(crate) async fn admin_set_policy(
    state: &impl StorageChangeRuntimeState,
    folder_id: i64,
    policy_id: Option<i64>,
) -> Result<(folder::Model, Option<i64>)> {
    let db = state.writer_db();
    tracing::debug!(
        folder_id,
        policy_id,
        "admin updating folder storage policy binding"
    );

    let (updated, previous_policy_id) = transaction::with_transaction_effects(
        db,
        StorageCommitEffects::new(state),
        async |txn, effects| {
            let result: Result<(folder::Model, Option<i64>)> = async {
                let snapshot = folder_repo::find_by_id(txn, folder_id).await?;
                let current = crate::services::files::lock::enforce_folder_mutation_on(
                    txn,
                    &snapshot,
                    aster_drive_model::types::LockDepth::Resource,
                    &crate::services::files::lock::SubmittedLockCredentials::none(),
                )
                .await?;
                if current.deleted_at.is_some() {
                    return Err(AsterError::file_not_found(format!(
                        "folder #{} is in trash",
                        current.id
                    )));
                }
                if let Some(policy_id) = policy_id {
                    let policy = policy_repo::find_by_id(txn, policy_id).await?;
                    storage::ensure_policy_available_for_folder_binding(state, &policy)?;
                }

                let previous_policy_id = current.policy_id;
                let mut active: folder::ActiveModel = current.into();
                active.policy_id = Set(policy_id);
                active.updated_at = Set(Utc::now());
                let updated = active.update(txn).await.map_err(AsterError::from)?;
                Ok((updated, previous_policy_id))
            }
            .await;
            let (updated, previous_policy_id) = result?;
            effects.publish_storage_change(
                storage_change::StorageChangeEvent::new_for_resource_scope(
                    storage_change::StorageChangeKind::FolderUpdated,
                    storage::WorkspaceResourceScope::from_folder_model(&updated)?,
                    vec![],
                    vec![updated.id],
                    vec![updated.parent_id],
                ),
            );
            Ok::<_, AsterError>((updated, previous_policy_id))
        },
    )
    .await?;
    tracing::info!(
        folder_id = updated.id,
        policy_id = updated.policy_id,
        "admin updated folder storage policy binding"
    );
    Ok((updated, previous_policy_id))
}

async fn find_folder_by_name_in_scope<C: ConnectionTrait>(
    db: &C,
    scope: WorkspaceStorageScope,
    parent_id: Option<i64>,
    name: &str,
) -> Result<Option<folder::Model>> {
    match scope {
        WorkspaceStorageScope::Personal { user_id } => {
            folder_repo::find_by_name_in_parent(db, user_id, parent_id, name).await
        }
        WorkspaceStorageScope::Team { team_id, .. } => {
            folder_repo::find_by_name_in_team_parent(db, team_id, parent_id, name).await
        }
    }
}

async fn collect_locked_folder_tree_in_scope<C: aster_forge_db::transaction::InTransaction>(
    db: &C,
    scope: WorkspaceStorageScope,
    folder_id: i64,
    traversal_limits: Option<super::FolderTreeTraversalLimits>,
) -> Result<(Vec<file::Model>, Vec<i64>)> {
    const MAX_STABILIZATION_ATTEMPTS: usize = 8;

    // 第一次遍历拿候选树，锁住目录后再遍历确认；如果目录树在加锁前后变了，
    // 重新来一轮。这样软删除不会漏掉并发插入/移动进来的子目录。
    for _ in 0..MAX_STABILIZATION_ATTEMPTS {
        let (_files, folder_ids) =
            collect_folder_tree_in_scope(db, scope, folder_id, false, traversal_limits).await?;
        lock_folder_ids_in_order(db, &folder_ids).await?;

        let (confirmed_files, confirmed_folder_ids) =
            collect_folder_tree_in_scope(db, scope, folder_id, false, traversal_limits).await?;
        let locked_ids: BTreeSet<i64> = folder_ids.iter().copied().collect();
        let confirmed_ids: BTreeSet<i64> = confirmed_folder_ids.iter().copied().collect();
        if locked_ids == confirmed_ids {
            return Ok((confirmed_files, confirmed_folder_ids));
        }
    }

    Err(AsterError::internal_error(
        "folder tree did not stabilize while acquiring delete locks",
    ))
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

/// Updates a folder in the given user's personal workspace.
///
/// `name` renames when `Some`. `parent_id` and `policy_id` are tri-state
/// patches: absent leaves the field untouched, `Some(None)` clears it
/// (root / inherit team policy), `Some(Some(value))` sets it.
pub async fn update(
    state: &impl StorageChangeRuntimeState,
    id: i64,
    user_id: i64,
    name: Option<String>,
    parent_id: NullablePatch<i64>,
    policy_id: NullablePatch<i64>,
) -> Result<FolderInfo> {
    update_in_scope(
        state,
        WorkspaceStorageScope::Personal { user_id },
        id,
        name,
        parent_id,
        policy_id,
        crate::services::workspace::activity::ActivitySource::Rest,
    )
    .await
    .map(Into::into)
}

/// 移动文件夹到指定父文件夹（None = 根目录）
///
/// 与 `update()` 的区别：`update()` 用 `NullablePatch<i64>` 区分
/// “未传字段”和“显式传 null”，而本函数的 `target_parent_id: None`
/// 明确表示“移到根目录”。
pub async fn move_folder(
    state: &impl StorageChangeRuntimeState,
    id: i64,
    user_id: i64,
    target_parent_id: Option<i64>,
) -> Result<FolderInfo> {
    update_in_scope(
        state,
        WorkspaceStorageScope::Personal { user_id },
        id,
        None,
        match target_parent_id {
            Some(parent_id) => NullablePatch::Value(parent_id),
            None => NullablePatch::Null,
        },
        NullablePatch::Absent,
        crate::services::workspace::activity::ActivitySource::Rest,
    )
    .await
    .map(Into::into)
}

pub(crate) async fn set_lock_in_scope(
    state: &impl StorageChangeRuntimeState,
    scope: WorkspaceStorageScope,
    folder_id: i64,
    locked: bool,
) -> Result<folder::Model> {
    use crate::services::files::lock;
    tracing::debug!(
        scope = ?scope,
        folder_id,
        locked,
        "setting folder lock state"
    );
    storage::verify_folder_access(state, scope, folder_id).await?;

    if locked {
        lock::lock(
            state,
            EntityType::Folder,
            folder_id,
            Some(scope.actor_user_id()),
            None,
            None,
        )
        .await?;
    } else {
        lock::unlock(state, EntityType::Folder, folder_id, scope.actor_user_id()).await?;
    }

    let folder = storage::verify_folder_access(state, scope, folder_id).await?;
    publish_folder_lock_change(state, scope, &folder, locked);
    tracing::debug!(
        scope = ?scope,
        folder_id = folder.id,
        locked,
        "updated folder lock state"
    );
    Ok(folder)
}

/// 设置/解除文件夹锁，返回更新后的文件夹信息
pub async fn set_lock(
    state: &impl StorageChangeRuntimeState,
    folder_id: i64,
    user_id: i64,
    locked: bool,
) -> Result<FolderInfo> {
    let scope = WorkspaceStorageScope::Personal { user_id };
    let folder = set_lock_in_scope(state, scope, folder_id, locked).await?;
    let lock_states = crate::services::files::lock::load_for_scope(
        state,
        scope.into(),
        &[],
        std::slice::from_ref(&folder),
    )
    .await?;
    Ok(
        FolderInfo::from(folder).with_lock_state(crate::services::files::lock::state_for(
            &lock_states,
            EntityType::Folder,
            folder_id,
        )),
    )
}

fn publish_folder_lock_change(
    state: &impl StorageChangeRuntimeState,
    scope: WorkspaceStorageScope,
    folder: &folder::Model,
    locked: bool,
) {
    crate::services::events::storage_change::publish(
        state,
        crate::services::events::storage_change::StorageChangeEvent::new(
            if locked {
                crate::services::events::storage_change::StorageChangeKind::LockCreated
            } else {
                crate::services::events::storage_change::StorageChangeKind::LockDeleted
            },
            scope,
            vec![],
            vec![folder.id],
            vec![folder.parent_id],
        ),
    );
}
