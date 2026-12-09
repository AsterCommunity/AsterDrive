//! Bounded, resumable folder-tree delete/restore tasks.

use aster_forge_db::clock::WaitBound;
use aster_forge_db::transaction;
use aster_forge_tasks::{
    TaskExecutionContext, TaskLeaseGuard, TaskStepInfo, set_task_step_active,
    set_task_step_succeeded,
};
use sea_orm::{ActiveModelTrait, Set};

use crate::db::repository::{
    background_task_repo, file_repo, folder_repo, folder_tree_operation_repo, lock_namespace_repo,
    lock_repo,
};
use crate::errors::{AsterError, Result};
use crate::runtime::{PrimaryAppState, TaskRuntimeState};
use crate::services::commit_effects::StorageCommitEffects;
use crate::services::events::storage_change;
use crate::services::files::lock::{self, LockMutationCredentials};
use crate::services::task::spec::{self, FolderTreeMutationTask, decode_payload_as};
use crate::services::task::steps::{
    TASK_STEP_FOLDER_TREE, TASK_STEP_WAITING, parse_task_steps_json, serialize_task_steps,
};
use crate::services::task::types::{
    FolderTreeMutationOperation, FolderTreeMutationTaskPayload, FolderTreeMutationTaskResult,
    TaskInfo,
};
use crate::services::workspace::storage::WorkspaceStorageScope;
use aster_drive_model::entities::{background_task, folder as folder_entity, resource_lock};
use aster_drive_model::types::{EntityType, LockDepth, LockMode, LockOrigin};

use super::{TypedTaskCreate, insert_typed_task_record, mark_task_progress, task_scope};

mod lock_token;
pub(crate) use lock_token::TaskLockToken;

const PAGE_SIZE: u64 = 512;
const MAX_BACKGROUND_DEPTH: usize = aster_drive_model::types::folder::MAX_FOLDER_DEPTH - 1;
const LOCK_MARKER_PREFIX: &str = "folder-tree-task:";

#[derive(Debug, Clone)]
struct Frame {
    folder_id: i64,
    next_child_after: Option<i64>,
    child_page: Vec<i64>,
    next_child_index: usize,
    next_file_after: Option<i64>,
    entered: bool,
    files_done: bool,
    depth: usize,
}

#[cfg(test)]
#[derive(Debug, Default)]
struct TraversalWorkingSetObserver {
    current_bytes: usize,
    peak_bytes: usize,
    peak_bytes_by_stack_len: Vec<usize>,
    stop_at_stack_len: Option<usize>,
}

#[cfg(test)]
impl TraversalWorkingSetObserver {
    fn stopping_at_stack_len(stack_len: usize) -> Self {
        Self {
            stop_at_stack_len: Some(stack_len),
            ..Self::default()
        }
    }

    fn observe(&mut self, stack: &[Frame]) -> bool {
        let frame_bytes = stack.len().saturating_mul(std::mem::size_of::<Frame>());
        let cached_child_bytes = stack.iter().fold(0usize, |total, frame| {
            total.saturating_add(
                frame
                    .child_page
                    .capacity()
                    .saturating_mul(std::mem::size_of::<i64>()),
            )
        });
        self.current_bytes = frame_bytes.saturating_add(cached_child_bytes);
        self.peak_bytes = self.peak_bytes.max(self.current_bytes);
        if self.peak_bytes_by_stack_len.len() <= stack.len() {
            self.peak_bytes_by_stack_len
                .resize(stack.len().saturating_add(1), 0);
        }
        self.peak_bytes_by_stack_len[stack.len()] =
            self.peak_bytes_by_stack_len[stack.len()].max(self.current_bytes);
        self.stop_at_stack_len == Some(stack.len())
            && stack.last().is_some_and(|frame| frame.entered)
    }

    fn observe_transient_page(&mut self, capacity: usize) {
        self.peak_bytes = self.peak_bytes.max(
            self.current_bytes
                .saturating_add(capacity.saturating_mul(std::mem::size_of::<i64>())),
        );
    }

    fn peak_at_stack_len(&self, stack_len: usize) -> Option<usize> {
        self.peak_bytes_by_stack_len
            .get(stack_len)
            .copied()
            .filter(|peak| *peak > 0)
    }
}

pub(crate) async fn create_folder_tree_mutation_task_in_scope<S: TaskRuntimeState + Sync>(
    state: &S,
    scope: WorkspaceStorageScope,
    folder_id: i64,
    operation: FolderTreeMutationOperation,
) -> Result<TaskInfo> {
    create_folder_tree_mutation_task_in_scope_with_failed_barrier(
        state,
        scope,
        folder_id,
        operation,
        #[cfg(test)]
        None,
    )
    .await
}

async fn create_folder_tree_mutation_task_in_scope_with_failed_barrier<
    S: TaskRuntimeState + Sync,
>(
    state: &S,
    scope: WorkspaceStorageScope,
    folder_id: i64,
    operation: FolderTreeMutationOperation,
    #[cfg(test)] failed_task_barrier: Option<&tokio::sync::Barrier>,
) -> Result<TaskInfo> {
    crate::services::workspace::scope::authorize_workspace_on(
        state.writer_db(),
        scope,
        crate::services::workspace::scope::WorkspaceOperation::ReadMetadata,
        &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
        &state.forge_stores().clock,
    )
    .await?;
    let txn = transaction::begin(state.writer_db()).await?;
    let admission = crate::services::files::trash::coordination::admit_mutation_on(
        &txn,
        scope,
        &state.forge_stores().clock,
    )
    .await?;
    let root = folder_repo::find_by_id(&txn, folder_id).await?;
    ensure_root_scope(&root, scope)?;
    ensure_operation_state(&root, operation)?;
    let payload = FolderTreeMutationTaskPayload {
        folder_id,
        operation,
    };
    let display_name = match operation {
        FolderTreeMutationOperation::Delete => "Delete folder tree",
        FolderTreeMutationOperation::Restore => "Restore folder tree",
    };
    let dedupe_key = folder_tree_dedupe_key(scope, &root, operation)?;
    // Each request is stamped at a time read under its transaction's scope lock.
    let create_request = |now| {
        TypedTaskCreate::<FolderTreeMutationTask>::new(display_name, payload.clone(), now)
            .in_scope(scope)
            .dedupe_key(dedupe_key.clone())
    };
    // Scope serialization lets us resolve dedupe before INSERT. A uniqueness error would
    // abort a PostgreSQL transaction, making the generic post-error lookup unusable here.
    let mut task = match background_task_repo::find_by_dedupe_key(&txn, dedupe_key.as_str()).await?
    {
        Some(existing) => existing,
        None => {
            let now = state.forge_stores().clock.now(&admission)?;
            insert_typed_task_record(state, &txn, create_request(now)).await?
        }
    };
    transaction::commit(txn).await?;
    if task.status == aster_drive_model::types::BackgroundTaskStatus::Failed {
        #[cfg(test)]
        if let Some(barrier) = failed_task_barrier {
            barrier.wait().await;
        }
        let txn = transaction::begin(state.writer_db()).await?;
        let admission = crate::services::files::trash::coordination::admit_mutation_on(
            &txn,
            scope,
            &state.forge_stores().clock,
        )
        .await?;
        background_task_repo::clear_unsuccessful_dedupe_key(&txn, task.id, dedupe_key.as_str())
            .await?;
        task = match background_task_repo::find_by_dedupe_key(&txn, dedupe_key.as_str()).await? {
            Some(existing) => existing,
            None => {
                let now = state.forge_stores().clock.now(&admission)?;
                insert_typed_task_record(state, &txn, create_request(now)).await?
            }
        };
        transaction::commit(txn).await?;
    }
    tracing::debug!(
        task_id = task.id,
        kind = task.kind.as_str(),
        event = "enqueue_committed",
        "background task enqueue committed"
    );
    state.task_wakeup().notify();
    super::get_task_in_scope(state, scope, task.id).await
}

fn folder_tree_dedupe_key(
    scope: WorkspaceStorageScope,
    root: &folder_entity::Model,
    operation: FolderTreeMutationOperation,
) -> Result<aster_forge_utils::idempotency_key::IdempotencyKey> {
    let scope_key = match scope {
        WorkspaceStorageScope::Personal { user_id } => format!("personal:{user_id}"),
        WorkspaceStorageScope::Team { team_id, .. } => format!("team:{team_id}"),
    };
    let operation_key = match operation {
        FolderTreeMutationOperation::Delete => "delete",
        FolderTreeMutationOperation::Restore => "restore",
    };
    Ok(aster_forge_utils::idempotency_key::IdempotencyKey::parse(
        &format!(
            "folder-tree:{scope_key}:{}:{operation_key}:{}",
            root.id,
            root.updated_at.timestamp_micros()
        ),
    )?)
}

pub(crate) async fn process_folder_tree_mutation_task(
    state: &PrimaryAppState,
    task: &background_task::Model,
    context: TaskExecutionContext,
) -> Result<()> {
    let clock = &state.forge_stores.clock;
    let lease_guard = context.lease_guard().clone();
    let payload = decode_payload_as::<FolderTreeMutationTask>(task)?;
    let scope = task_scope(task)?;
    let root = folder_repo::find_by_id(state.writer_db(), payload.folder_id).await?;
    ensure_root_scope(&root, scope)?;
    ensure_operation_state(&root, payload.operation)?;
    let token = ensure_operation_lock(state, task, &lease_guard, scope, &root).await?;
    let result = async {
        let mut steps = parse_task_steps_json(task.steps_json.as_ref().map(|raw| raw.as_ref()))?;
        set_task_step_succeeded(
            &mut steps,
            TASK_STEP_WAITING,
            Some("Worker claimed task"),
            None,
            clock.now_unlocked(WaitBound::NoLock)?,
        )?;
        set_task_step_active(
            &mut steps,
            TASK_STEP_FOLDER_TREE,
            Some("Scanning folder tree"),
            None,
            clock.now_unlocked(WaitBound::NoLock)?,
        )?;
        mark_task_progress(
            state,
            &lease_guard,
            0,
            0,
            Some("Scanning folder tree"),
            &steps,
        )
        .await?;

        process_staging(
            state,
            task,
            &context,
            &lease_guard,
            scope,
            &payload,
            &token,
            root,
            &mut steps,
            #[cfg(test)]
            None,
        )
        .await?;

        finalize_operation(
            state,
            task,
            &context,
            &lease_guard,
            scope,
            &payload,
            &token,
            &mut steps,
        )
        .await
    }
    .await;
    match result {
        Ok(()) => Ok(()),
        Err(error) => {
            let preserves_resumable_state = should_preserve_resumable_state(task.kind, &error);
            if !preserves_resumable_state {
                cleanup_operation(state, task.id, &token).await;
            }
            Err(error)
        }
    }
}

fn should_preserve_resumable_state(
    kind: aster_drive_model::types::BackgroundTaskKind,
    error: &AsterError,
) -> bool {
    super::is_task_lease_lost(error)
        || super::is_task_lease_renewal_timed_out(error)
        || super::registry::task_retry_class(kind, error).should_auto_retry()
}

#[expect(
    clippy::too_many_arguments,
    reason = "the traversal keeps task, lease, scope, payload, lock, and progress state explicit"
)]
async fn process_staging(
    state: &PrimaryAppState,
    task: &background_task::Model,
    context: &TaskExecutionContext,
    lease_guard: &TaskLeaseGuard,
    scope: WorkspaceStorageScope,
    payload: &FolderTreeMutationTaskPayload,
    token: &str,
    root: folder_entity::Model,
    steps: &mut [TaskStepInfo],
    #[cfg(test)] mut working_set_observer: Option<&mut TraversalWorkingSetObserver>,
) -> Result<()> {
    let lock_credentials = LockMutationCredentials::Task(TaskLockToken::new(token));
    let include_deleted = payload.operation == FolderTreeMutationOperation::Restore;
    let folder_scope = match scope {
        WorkspaceStorageScope::Personal { user_id } => {
            folder_repo::FolderScope::Personal { user_id }
        }
        WorkspaceStorageScope::Team { team_id, .. } => folder_repo::FolderScope::Team { team_id },
    };
    let file_scope = match scope {
        WorkspaceStorageScope::Personal { user_id } => file_repo::FileScope::Personal { user_id },
        WorkspaceStorageScope::Team { team_id, .. } => file_repo::FileScope::Team { team_id },
    };
    let mut stack = vec![Frame {
        folder_id: root.id,
        next_child_after: None,
        child_page: Vec::new(),
        next_child_index: 0,
        next_file_after: None,
        entered: false,
        files_done: false,
        depth: 0,
    }];
    // One authoritative recount supports retries/lease takeover; subsequent
    // bounded batches return only their newly staged membership count.
    let mut staged = folder_tree_operation_repo::count(state.writer_db(), task.id).await?;
    let mut legacy_cleanup = false;

    while !stack.is_empty() {
        #[cfg(test)]
        if let Some(observer) = working_set_observer.as_deref_mut()
            && observer.observe(&stack)
        {
            break;
        }
        let frame_index = stack.len() - 1;
        let frame = &mut stack[frame_index];
        context.ensure_active()?;
        if !legacy_cleanup && frame.depth > MAX_BACKGROUND_DEPTH {
            if payload.operation != FolderTreeMutationOperation::Delete {
                ensure_background_depth(frame.depth)?;
            }
            // Existing over-depth trees must remain deletable. Switch to a
            // parent-link cursor instead of retaining an unbounded DFS stack.
            // Every ancestor has already finished its files before descent;
            // on return, the completed child's ID resumes its ordered page.
            let current = stack
                .pop()
                .ok_or_else(|| AsterError::internal_error("folder traversal frame disappeared"))?;
            stack.clear();
            stack.push(current);
            legacy_cleanup = true;
            continue;
        }
        let frame = stack
            .last_mut()
            .ok_or_else(|| AsterError::internal_error("folder traversal frame disappeared"))?;
        if !frame.entered {
            let folder_id = frame.folder_id;
            let staged_total = transaction::with_transaction(state.writer_db(), async |txn| {
                enforce_task_root_lock(txn, &root, &lock_credentials, &state.forge_stores.clock)
                    .await?;
                folder_tree_operation_repo::stage_ids(
                    txn,
                    task.id,
                    EntityType::Folder,
                    &[folder_id],
                )
                .await
            })
            .await?;
            frame.entered = true;
            staged = staged
                .checked_add(staged_total)
                .ok_or_else(|| AsterError::internal_error("folder staging count overflow"))?;
            update_task_progress(state, lease_guard, staged, "Scanning folder tree", steps).await?;
            continue;
        }
        if !frame.files_done {
            let folder_id = frame.folder_id;
            let after = frame.next_file_after;
            let ids = transaction::with_transaction(state.writer_db(), async |txn| {
                enforce_task_root_lock(txn, &root, &lock_credentials, &state.forge_stores.clock)
                    .await?;
                file_repo::find_ids_by_folder_after_id_in_scope(
                    txn,
                    file_scope,
                    folder_id,
                    after,
                    include_deleted,
                    PAGE_SIZE,
                )
                .await
            })
            .await?;
            if ids.is_empty() {
                frame.files_done = true;
            } else {
                #[cfg(test)]
                if let Some(observer) = working_set_observer.as_deref_mut() {
                    observer.observe_transient_page(ids.capacity());
                }
                let last = ids[ids.len() - 1];
                let staged_total = transaction::with_transaction(state.writer_db(), async |txn| {
                    enforce_task_root_lock(
                        txn,
                        &root,
                        &lock_credentials,
                        &state.forge_stores.clock,
                    )
                    .await?;
                    folder_tree_operation_repo::stage_ids(txn, task.id, EntityType::File, &ids)
                        .await
                })
                .await?;
                frame.next_file_after = Some(last);
                staged = staged
                    .checked_add(staged_total)
                    .ok_or_else(|| AsterError::internal_error("folder staging count overflow"))?;
                update_task_progress(state, lease_guard, staged, "Scanning folder tree", steps)
                    .await?;
            }
            continue;
        }

        if frame.next_child_index >= frame.child_page.len() {
            let parent_id = frame.folder_id;
            let after = frame.next_child_after;
            let mut child_page = transaction::with_transaction(state.writer_db(), async |txn| {
                enforce_task_root_lock(txn, &root, &lock_credentials, &state.forge_stores.clock)
                    .await?;
                folder_repo::find_child_ids_after_id_in_scope(
                    txn,
                    folder_scope,
                    parent_id,
                    after,
                    include_deleted,
                    if legacy_cleanup { 1 } else { PAGE_SIZE },
                )
                .await
            })
            .await?;
            if child_page.is_empty() {
                if legacy_cleanup && frame.folder_id != root.id {
                    let completed_id = frame.folder_id;
                    let completed =
                        folder_repo::find_by_id(state.writer_db(), completed_id).await?;
                    ensure_root_scope(&completed, scope)?;
                    let parent_id = completed.parent_id.ok_or_else(|| {
                        AsterError::internal_error("folder cleanup traversal lost its parent")
                    })?;
                    *frame = Frame {
                        folder_id: parent_id,
                        next_child_after: Some(completed_id),
                        child_page: Vec::new(),
                        next_child_index: 0,
                        next_file_after: None,
                        entered: true,
                        files_done: true,
                        depth: 0,
                    };
                    continue;
                }
                stack.pop();
                continue;
            }
            #[cfg(test)]
            if let Some(observer) = working_set_observer.as_deref_mut() {
                observer.observe_transient_page(child_page.capacity());
            }
            child_page.shrink_to_fit();
            frame.next_child_after = child_page.last().copied();
            frame.child_page = child_page;
            frame.next_child_index = 0;
        }

        let mut child_frame = take_next_child_frame(frame)?;
        if child_frame.folder_id == root.id {
            return Err(AsterError::validation_error(
                "folder cleanup traversal contains a cycle",
            ));
        }
        if legacy_cleanup {
            child_frame.depth = 0;
            stack[0] = child_frame;
        } else {
            stack.push(child_frame);
        }
    }
    Ok(())
}

fn take_next_child_frame(frame: &mut Frame) -> Result<Frame> {
    let Some(child_id) = frame.child_page.get(frame.next_child_index).copied() else {
        return Err(AsterError::internal_error(
            "folder-tree child page index moved past its cached page",
        ));
    };
    let child_depth = frame.depth.saturating_add(1);
    frame.next_child_index = frame.next_child_index.saturating_add(1);
    Ok(Frame {
        folder_id: child_id,
        next_child_after: None,
        child_page: Vec::new(),
        next_child_index: 0,
        next_file_after: None,
        entered: false,
        files_done: false,
        depth: child_depth,
    })
}

fn ensure_background_depth(depth: usize) -> Result<()> {
    if depth > MAX_BACKGROUND_DEPTH {
        return Err(AsterError::operation_resource_limit_exceeded(
            "folder tree background traversal exceeds the configured depth bound",
        ));
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "finalization keeps task, lease, scope, payload, lock, and progress state explicit"
)]
async fn finalize_operation(
    state: &PrimaryAppState,
    task: &background_task::Model,
    context: &TaskExecutionContext,
    lease_guard: &TaskLeaseGuard,
    scope: WorkspaceStorageScope,
    payload: &FolderTreeMutationTaskPayload,
    token: &str,
    steps: &mut [TaskStepInfo],
) -> Result<()> {
    let clock = &state.forge_stores.clock;
    let lock_credentials = LockMutationCredentials::Task(TaskLockToken::new(token));
    context.ensure_active()?;
    let marker = operation_lock_marker(task.id);
    transaction::with_effects(
        state.writer_db(),
        StorageCommitEffects::new(state),
        async |txn, effects| {
            let result: Result<(FolderTreeMutationTaskResult, Option<i64>, Option<i64>)> = async {
                let _admission = crate::services::files::trash::coordination::admit_mutation_on(
                    txn,
                    scope,
                    &state.forge_stores.clock,
                )
                .await?;
                let operation = match payload.operation {
                    FolderTreeMutationOperation::Delete => {
                        crate::services::workspace::scope::WorkspaceOperation::Delete
                    }
                    FolderTreeMutationOperation::Restore => {
                        crate::services::workspace::scope::WorkspaceOperation::Restore
                    }
                };
                let access = crate::services::workspace::scope::authorize_workspace_on(
                    txn,
                    scope,
                    operation,
                    &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
                    &state.forge_stores.clock,
                )
                .await?;
                let now = access.now();
                let root = folder_repo::find_by_id(txn, payload.folder_id).await?;
                ensure_root_scope(&root, scope)?;
                enforce_task_root_lock(txn, &root, &lock_credentials, access.clock()).await?;
                let original_parent_id = root.parent_id;
                let mut restored_parent_id = match payload.operation {
                    FolderTreeMutationOperation::Delete => root.parent_id,
                    FolderTreeMutationOperation::Restore => match root.parent_id {
                        Some(id) => {
                            restore_parent_id(folder_repo::find_by_id(txn, id).await, scope)?
                        }
                        None => None,
                    },
                };
                // task 的深度锁保护整棵树，但不涵盖其外部父集合。删除/恢复的成员变化
                // 必须额外检查该集合；用当前任务 token 满足自己的锁，不绕过别人的锁。
                access
                    .collection(restored_parent_id, &lock_credentials)
                    .await?;
                if payload.operation == FolderTreeMutationOperation::Restore {
                    let parent_chain =
                        crate::services::files::folder::hierarchy::load_active_chain_on(
                            txn,
                            scope,
                            restored_parent_id,
                        )
                        .await?;
                    crate::services::files::folder::hierarchy::ensure_subtree_placement_on(
                        txn,
                        scope,
                        root.id,
                        parent_chain.len(),
                    )
                    .await?;
                }
                let mut activity = crate::services::workspace::activity::ActivityContext::actor(
                    txn,
                    scope.actor_user_id(),
                    crate::services::workspace::activity::ActivitySource::Task,
                    now,
                )
                .await?;
                activity.operation_id = format!("folder-tree:{}", task.id);
                let deleting = matches!(payload.operation, FolderTreeMutationOperation::Delete);
                let mut after_id = 0;
                loop {
                    let files =
                        folder_tree_operation_repo::staged_files(txn, task.id, after_id).await?;
                    if files.is_empty() {
                        break;
                    }
                    let mut batch =
                        crate::services::workspace::activity::ActivityBatch::new(&activity);
                    for before in files {
                        after_id = before.id;
                        if before.deleted_at.is_some() == deleting {
                            continue;
                        }
                        let action = if deleting {
                            aster_drive_model::types::AuditAction::FileDelete
                        } else {
                            aster_drive_model::types::AuditAction::FileRestore
                        };
                        batch.file_lifecycle(&before, action)?;
                    }
                    batch.persist(txn).await?;
                }
                after_id = 0;
                loop {
                    let folders =
                        folder_tree_operation_repo::staged_folders(txn, task.id, after_id).await?;
                    if folders.is_empty() {
                        break;
                    }
                    let mut batch =
                        crate::services::workspace::activity::ActivityBatch::new(&activity);
                    for before in folders {
                        after_id = before.id;
                        if before.deleted_at.is_some() == deleting {
                            continue;
                        }
                        let action = if deleting {
                            aster_drive_model::types::AuditAction::FolderDelete
                        } else {
                            aster_drive_model::types::AuditAction::FolderRestore
                        };
                        batch.folder_lifecycle(&before, action)?;
                    }
                    batch.persist(txn).await?;
                }
                let counts = match payload.operation {
                    FolderTreeMutationOperation::Delete => {
                        let counts =
                            folder_tree_operation_repo::apply_delete(txn, task.id, now).await?;
                        let mut root_active: folder_entity::ActiveModel = root.clone().into();
                        root_active.updated_at = Set(now);
                        root_active.update(txn).await.map_err(AsterError::from)?;
                        counts
                    }
                    FolderTreeMutationOperation::Restore => {
                        let mut root_active: folder_entity::ActiveModel = root.clone().into();
                        restored_parent_id = match root.parent_id {
                            Some(parent_id) => restore_parent_id(
                                folder_repo::find_by_id(txn, parent_id).await,
                                scope,
                            )?,
                            None => None,
                        };
                        if restored_parent_id != root.parent_id {
                            root_active.parent_id = Set(restored_parent_id);
                        }
                        root_active.deleted_at = Set(None);
                        root_active.updated_at = Set(now);
                        root_active
                            .update(txn)
                            .await
                            .map_err(|error| folder_repo::map_name_db_err(error, &root.name))?;
                        // Staged restore changes only trash/update timestamps. It must not overwrite the
                        // root parent selected above, which may have been detached from an unavailable
                        // parent.
                        folder_tree_operation_repo::apply_restore(txn, task.id).await?
                    }
                };
                let (file_count, folder_count) = counts;
                let progress =
                    i64::try_from(file_count.saturating_add(folder_count)).unwrap_or(i64::MAX);
                set_task_step_succeeded(
                    steps,
                    TASK_STEP_FOLDER_TREE,
                    Some("Folder tree mutation finished"),
                    Some((progress, progress)),
                    clock.now_unlocked(WaitBound::NoLock)?,
                )?;
                let task_result = FolderTreeMutationTaskResult {
                    file_count,
                    folder_count,
                };
                let encoded = spec::serialize_result::<FolderTreeMutationTask>(&task_result)?;
                let steps_json = serialize_task_steps(steps)?;

                folder_tree_operation_repo::clear(txn, task.id).await?;
                let operation_lock = lock_repo::find_by_token_for_update(txn, token)
                    .await?
                    .ok_or_else(|| {
                        AsterError::resource_locked("folder-tree task lock disappeared")
                    })?;
                if !operation_lock_matches(&operation_lock, payload.folder_id, &marker)? {
                    return Err(AsterError::resource_locked(
                        "folder-tree task lock no longer matches the operation",
                    ));
                }
                let namespace =
                    lock_namespace_repo::lock_by_id(txn, operation_lock.namespace_id).await?;
                lock_repo::delete_by_id(txn, operation_lock.id).await?;
                lock_namespace_repo::increment_generation(txn, &namespace, clock.now(&namespace)?)
                    .await?;

                let lease = lease_guard.lease();
                if !background_task_repo::mark_succeeded(
                    txn,
                    background_task_repo::TaskSuccessUpdate {
                        id: lease.task_id,
                        processing_token: lease.processing_token,
                        result_json: Some(encoded.as_ref()),
                        steps_json: Some(steps_json.as_ref()),
                        current: progress,
                        total: progress,
                        status_text: Some("Folder tree mutation finished"),
                        finished_at: now,
                        expires_at: super::task_expiration_from(state, now),
                    },
                )
                .await?
                {
                    return Err(lease_guard.mark_lost().into());
                }
                Ok::<(FolderTreeMutationTaskResult, Option<i64>, Option<i64>), AsterError>((
                    task_result,
                    original_parent_id,
                    restored_parent_id,
                ))
            }
            .await;
            let result = result?;
            let (_, original_parent_id, restored_parent_id) = &result;
            let affected_parent_ids = match payload.operation {
                FolderTreeMutationOperation::Delete => vec![*original_parent_id],
                FolderTreeMutationOperation::Restore => vec![*restored_parent_id],
            };
            effects.publish_storage_change(storage_change::StorageChangeEvent::new(
                match payload.operation {
                    FolderTreeMutationOperation::Delete => {
                        storage_change::StorageChangeKind::FolderTrashed
                    }
                    FolderTreeMutationOperation::Restore => {
                        storage_change::StorageChangeKind::FolderRestoredFromTrash
                    }
                },
                scope,
                vec![],
                vec![payload.folder_id],
                affected_parent_ids,
            ));
            effects
                .shared()
                .invalidate_folder_path_chains(vec![payload.folder_id]);
            Ok::<_, AsterError>(result)
        },
    )
    .await?;
    lease_guard.record_renewed();
    Ok(())
}

fn restore_parent_id(
    parent: Result<folder_entity::Model>,
    scope: WorkspaceStorageScope,
) -> Result<Option<i64>> {
    match parent {
        Ok(parent) if parent.deleted_at.is_none() && ensure_root_scope(&parent, scope).is_ok() => {
            Ok(Some(parent.id))
        }
        Ok(_) | Err(AsterError::RecordNotFound(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

async fn ensure_operation_lock(
    state: &PrimaryAppState,
    task: &background_task::Model,
    lease_guard: &TaskLeaseGuard,
    scope: WorkspaceStorageScope,
    root: &folder_entity::Model,
) -> Result<String> {
    let marker = operation_lock_marker(task.id);
    if let Some(raw) = task.runtime_json.as_ref()
        && let Ok(token) = serde_json::from_str::<String>(raw.as_ref())
        && let Some(existing) = lock_repo::find_by_token(state.writer_db(), &token).await?
        && operation_lock_matches(&existing, root.id, &marker)?
    {
        return Ok(token);
    }
    for lock in
        lock_repo::find_all_by_entity(state.writer_db(), EntityType::Folder, root.id).await?
    {
        if operation_lock_matches(&lock, root.id, &marker)? {
            persist_lock_token(state, lease_guard, &lock.token).await?;
            return Ok(lock.token);
        }
    }
    let workspace = match scope {
        WorkspaceStorageScope::Personal { user_id } => lock::LockWorkspace::Personal { user_id },
        WorkspaceStorageScope::Team { team_id, .. } => lock::LockWorkspace::Team { team_id },
    };
    let lock = lock::acquire(
        state,
        lock::LockTarget {
            workspace,
            root: lock::LockRoot::Folder { folder_id: root.id },
            depth: LockDepth::Infinity,
        },
        LockMode::Exclusive,
        LockOrigin::Product,
        None,
        Some(lock::ResourceLockOwnerInfo::Text(lock::TextLockOwnerInfo {
            value: marker,
        })),
        None,
        lock::resolve_entity_path(state.writer_db(), EntityType::Folder, root.id)
            .await
            .map(Some)?,
    )
    .await?;
    persist_lock_token(state, lease_guard, &lock.token).await?;
    Ok(lock.token)
}

fn operation_lock_marker(task_id: i64) -> String {
    format!("{LOCK_MARKER_PREFIX}{task_id}")
}

fn operation_lock_matches(
    model: &resource_lock::Model,
    folder_id: i64,
    marker: &str,
) -> Result<bool> {
    if model.root_folder_id != Some(folder_id)
        || model.root_file_id.is_some()
        || model.depth != LockDepth::Infinity
        || model.mode != LockMode::Exclusive
        || model.origin != LockOrigin::Product
    {
        return Ok(false);
    }
    Ok(matches!(
        lock::deserialize_resource_lock_owner_info(model)?,
        Some(lock::ResourceLockOwnerInfo::Text(lock::TextLockOwnerInfo { value }))
            if value == marker
    ))
}

async fn persist_lock_token(
    state: &PrimaryAppState,
    lease_guard: &TaskLeaseGuard,
    token: &str,
) -> Result<()> {
    let raw = serde_json::Value::String(token.to_string()).to_string();
    super::set_task_runtime_json(state, lease_guard, Some(&raw)).await
}

async fn cleanup_operation(state: &PrimaryAppState, task_id: i64, token: &str) {
    if let Err(error) = folder_tree_operation_repo::clear(state.writer_db(), task_id).await {
        tracing::warn!(task_id, %error, "failed to clear staged folder-tree operation members");
    }
    if let Err(error) =
        lock::unlock_by_token_on(state.writer_db(), &state.forge_stores.clock, token).await
    {
        tracing::warn!(task_id, %error, "failed to release folder-tree operation lock");
    }
}

/// Cleans staging and the product lock for one terminal folder-tree task.
///
/// Callers must provide a transaction-backed connection because lock deletion and namespace
/// generation changes form one atomic cleanup operation.
pub(super) async fn cleanup_terminal_operation_on<C: aster_forge_db::transaction::InTransaction>(
    db: &C,
    task: &background_task::Model,
    clock: &aster_forge_db::clock::Clock,
) -> Result<()> {
    if task.kind != aster_drive_model::types::BackgroundTaskKind::FolderTreeMutation {
        return Ok(());
    }
    let payload = match decode_payload_as::<FolderTreeMutationTask>(task) {
        Ok(payload) => payload,
        Err(error) => {
            tracing::error!(
                task_id = task.id,
                %error,
                "failed to decode folder-tree task payload during terminal cleanup"
            );
            folder_tree_operation_repo::clear(db, task.id).await?;
            return Ok(());
        }
    };
    let marker = operation_lock_marker(task.id);
    folder_tree_operation_repo::clear(db, task.id).await?;
    for operation_lock in
        lock_repo::find_all_by_entity_for_update(db, EntityType::Folder, payload.folder_id).await?
    {
        if !operation_lock_matches(&operation_lock, payload.folder_id, &marker)? {
            continue;
        }
        let namespace = lock_namespace_repo::lock_by_id(db, operation_lock.namespace_id).await?;
        lock_repo::delete_by_id(db, operation_lock.id).await?;
        lock_namespace_repo::increment_generation(db, &namespace, clock.now(&namespace)?).await?;
    }
    Ok(())
}

async fn enforce_task_root_lock<C: aster_forge_db::transaction::InTransaction>(
    db: &C,
    root: &folder_entity::Model,
    credentials: &LockMutationCredentials,
    clock: &aster_forge_db::clock::Clock,
) -> Result<()> {
    lock::enforce_folder_mutation_on(db, root, LockDepth::Infinity, credentials, clock)
        .await
        .map(|_| ())
}

async fn update_task_progress(
    state: &PrimaryAppState,
    lease_guard: &TaskLeaseGuard,
    current: u64,
    status: &str,
    steps: &[TaskStepInfo],
) -> Result<()> {
    mark_task_progress(
        state,
        lease_guard,
        i64::try_from(current).unwrap_or(i64::MAX),
        0,
        Some(status),
        steps,
    )
    .await
}

fn ensure_root_scope(root: &folder_entity::Model, scope: WorkspaceStorageScope) -> Result<()> {
    match scope {
        WorkspaceStorageScope::Personal { user_id }
            if root.team_id.is_none() && root.owner_user_id == Some(user_id) =>
        {
            Ok(())
        }
        WorkspaceStorageScope::Team { team_id, .. } if root.team_id == Some(team_id) => Ok(()),
        _ => Err(AsterError::record_not_found(
            "folder not found in workspace scope",
        )),
    }
}

fn ensure_operation_state(
    root: &folder_entity::Model,
    operation: FolderTreeMutationOperation,
) -> Result<()> {
    match operation {
        FolderTreeMutationOperation::Delete if root.deleted_at.is_none() => Ok(()),
        FolderTreeMutationOperation::Restore if root.deleted_at.is_some() => Ok(()),
        _ => Err(AsterError::record_not_found(
            "folder is not in the requested trash state",
        )),
    }
}

#[cfg(test)]
mod tests {
    use aster_forge_utils::time::{SystemClock, TimeSource as _};
    use std::sync::Arc;

    use aster_forge_tasks::{TaskExecutionContext, TaskLease};
    use chrono::Utc;
    use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter, Set};
    use tokio::sync::Barrier;
    use tokio_util::sync::CancellationToken;

    use super::{
        Frame, MAX_BACKGROUND_DEPTH, TASK_STEP_FOLDER_TREE, TASK_STEP_WAITING,
        ensure_background_depth, should_preserve_resumable_state, take_next_child_frame,
    };
    use crate::db::repository::{background_task_repo, folder_repo, lock_repo};
    use crate::services::task::spec::{self, FolderTreeMutationTask};
    use crate::services::task::types::{
        FolderTreeMutationOperation, FolderTreeMutationTaskPayload, FolderTreeMutationTaskResult,
        TaskPayload, TaskResult,
    };
    use crate::services::workspace::storage::WorkspaceStorageScope;
    use aster_drive_model::entities::{
        background_task, file, file_blob, folder, resource_lock, user,
    };
    use aster_drive_model::types::{
        BackgroundTaskKind, BackgroundTaskStatus, EntityType, LockDepth, LockMode, LockOrigin,
        LockRootKind, StoredLockOwnerInfo, StoredTaskPayload, StoredTaskSteps, UserRole,
        UserStatus,
    };
    use aster_forge_db::DatabaseConfig;
    use aster_forge_file_classification::FileCategory;

    mod fence_clock;

    async fn build_test_state() -> crate::runtime::PrimaryAppState {
        let db = crate::db::connection::open(
            &DatabaseConfig {
                url: "sqlite::memory:".into(),
                pool_size: 1,
                retry_count: 0,
            },
            &aster_drive_metrics::NoopMetrics::arc(),
        )
        .await
        .expect("folder-tree memory test DB should connect")
        .writer()
        .clone();
        let forge_stores = crate::db::connection::migrate(
            &db,
            aster_forge_utils::id::RuntimeId::generate(),
            std::sync::Arc::new(aster_forge_utils::time::SystemClock),
        )
        .await
        .expect("folder-tree memory test migrations should apply");
        crate::db::repository::config_repo::ensure_defaults_with_env(
            &db,
            &forge_stores.system_config,
            &|_| None,
        )
        .await
        .expect("folder-tree memory test config defaults should exist");
        let runtime_config = Arc::new(crate::config::RuntimeConfig::new());
        runtime_config
            .reload(&forge_stores.system_config)
            .await
            .expect("folder-tree memory test runtime config should reload");
        let cache = aster_forge_cache::create_cache(
            &aster_forge_cache::CacheConfig {
                ..Default::default()
            },
            aster_forge_cache::CacheBackendFailurePolicy::ReturnError,
            aster_forge_cache::CacheMetrics::disabled(),
        )
        .await
        .expect("the test cache should build");
        let storage_change_bus = crate::services::events::storage_change::StorageChangeBus::new(
            crate::services::events::storage_change::STORAGE_CHANGE_CHANNEL_CAPACITY,
        );

        crate::runtime::PrimaryAppState {
            audit_writer: crate::runtime::test_support::audit_writer(&forge_stores).await,
            db_handles: aster_forge_db::DbHandles::single(db),
            forge_stores: forge_stores.clone(),
            rate_limiter: crate::runtime::test_support::memory_rate_limiter().await,
            driver_registry: Arc::new(
                crate::storage::DriverRegistry::noop(crate::storage::test_clock())
                    .expect("built-in storage connector registry"),
            ),
            runtime_config,
            policy_snapshot: Arc::new(crate::storage::PolicySnapshot::new()),
            config: Arc::new(crate::config::Config::default()),
            cache,
            config_sync: aster_forge_config::ConfigSyncRuntime::disabled_for_test(
                crate::config::PRODUCT_NAMESPACE,
            ),
            metrics: aster_drive_metrics::NoopMetrics::arc(),
            mail_sender: aster_forge_mail::memory_sender(),
            storage_change_bus,
            storage_event_streams: Default::default(),
            background_task_dispatch_wakeup: aster_forge_tasks::TaskWakeup::default(),
            remote_protocol: crate::runtime::PrimaryAppState::new_remote_protocol(
                forge_stores.clock.clone(),
            ),
        }
    }

    async fn insert_test_user_and_root(
        state: &crate::runtime::PrimaryAppState,
        fixture: &str,
        deleted_at: Option<chrono::DateTime<Utc>>,
    ) -> (user::Model, folder::Model) {
        let now = SystemClock.now();
        let user = user::ActiveModel {
            username: Set(format!("folder-tree-{fixture}")),
            email: Set(format!("folder-tree-{fixture}@example.com")),
            password_hash: Set("not-used".to_string()),
            role: Set(UserRole::User),
            status: Set(UserStatus::Active),
            session_version: Set(0),
            email_verified_at: Set(Some(now)),
            pending_email: Set(None),
            storage_used: Set(0),
            storage_quota: Set(0),
            policy_group_id: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
            config: Set(None),
            ..Default::default()
        }
        .insert(state.writer_db())
        .await
        .expect("folder-tree fixture user should insert");
        let root = folder::ActiveModel {
            name: Set(format!("{fixture}-root")),
            parent_id: Set(None),
            team_id: Set(None),
            owner_user_id: Set(Some(user.id)),
            created_by_user_id: Set(Some(user.id)),
            created_by_username: Set(user.username.clone()),
            policy_id: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
            deleted_at: Set(deleted_at),
            ..Default::default()
        }
        .insert(state.writer_db())
        .await
        .expect("folder-tree fixture root should insert");
        (user, root)
    }

    async fn claim_task_with_context(
        state: &crate::runtime::PrimaryAppState,
        task_id: i64,
    ) -> (background_task::Model, TaskExecutionContext) {
        let claimed_at = SystemClock.now();
        let previous = background_task_repo::find_by_id(state.writer_db(), task_id)
            .await
            .unwrap();
        assert!(
            background_task_repo::try_claim(
                state.writer_db(),
                task_id,
                previous.processing_token,
                claimed_at,
                claimed_at - chrono::Duration::minutes(10),
                previous.processing_token + 1,
                claimed_at + chrono::Duration::minutes(1),
            )
            .await
            .expect("folder-tree task claim should execute")
        );
        let task = background_task_repo::find_by_id(state.writer_db(), task_id)
            .await
            .expect("claimed folder-tree task should load");
        let context = TaskExecutionContext::new(
            TaskLease::new(task.id, task.processing_token),
            std::time::Duration::from_secs(60),
            CancellationToken::new(),
        );
        (task, context)
    }

    #[tokio::test]
    async fn trash_purge_blocks_queued_restore_admission_and_finalization() {
        use crate::api::api_error_code::ApiErrorCode;
        use aster_forge_db::transaction;
        let state = build_test_state().await;
        let (user, root) =
            insert_test_user_and_root(&state, "purge-restore", Some(SystemClock.now())).await;
        let scope = WorkspaceStorageScope::Personal { user_id: user.id };
        let restore = super::create_folder_tree_mutation_task_in_scope(
            &state,
            scope,
            root.id,
            FolderTreeMutationOperation::Restore,
        )
        .await
        .unwrap();
        let (restore_task, context) = claim_task_with_context(&state, restore.id).await;
        let purge =
            crate::services::task::trash::create_trash_purge_all_task_in_scope(&state, scope)
                .await
                .unwrap();
        let rejected = super::create_folder_tree_mutation_task_in_scope(
            &state,
            scope,
            root.id,
            FolderTreeMutationOperation::Restore,
        )
        .await
        .unwrap_err();
        assert_eq!(
            rejected.api_error_code(),
            ApiErrorCode::TrashPurgeInProgress
        );
        let error = super::process_folder_tree_mutation_task(&state, &restore_task, context)
            .await
            .unwrap_err();
        assert_eq!(error.api_error_code(), ApiErrorCode::TrashPurgeInProgress);
        assert!(
            folder_repo::find_by_id(state.writer_db(), root.id)
                .await
                .unwrap()
                .deleted_at
                .is_some()
        );
        let mut terminal: background_task::ActiveModel =
            background_task_repo::find_by_id(state.writer_db(), purge.id)
                .await
                .unwrap()
                .into();
        terminal.status = Set(BackgroundTaskStatus::Canceled);
        terminal.update(state.writer_db()).await.unwrap();
        // A manually retried purge acquires the same admission lock and blocks restores again.
        super::super::retry_task_in_scope(&state, scope, purge.id)
            .await
            .unwrap();
        let txn = transaction::begin(state.writer_db()).await.unwrap();
        let error = crate::services::files::trash::coordination::admit_mutation_on(
            &txn,
            scope,
            &state.forge_stores.clock,
        )
        .await
        .unwrap_err();
        assert_eq!(error.api_error_code(), ApiErrorCode::TrashPurgeInProgress);
        txn.rollback().await.unwrap();
    }

    #[tokio::test]
    async fn trash_purge_blocks_queued_delete_admission_finalization_and_retry() {
        use crate::api::api_error_code::ApiErrorCode;
        let state = build_test_state().await;
        let (user, root) = insert_test_user_and_root(&state, "purge-delete", None).await;
        let scope = WorkspaceStorageScope::Personal { user_id: user.id };
        let delete = super::create_folder_tree_mutation_task_in_scope(
            &state,
            scope,
            root.id,
            FolderTreeMutationOperation::Delete,
        )
        .await
        .unwrap();
        let (delete_task, context) = claim_task_with_context(&state, delete.id).await;
        let purge =
            crate::services::task::trash::create_trash_purge_all_task_in_scope(&state, scope)
                .await
                .unwrap();
        let error = super::create_folder_tree_mutation_task_in_scope(
            &state,
            scope,
            root.id,
            FolderTreeMutationOperation::Delete,
        )
        .await
        .unwrap_err();
        assert_eq!(error.api_error_code(), ApiErrorCode::TrashPurgeInProgress);
        let error = super::process_folder_tree_mutation_task(&state, &delete_task, context)
            .await
            .unwrap_err();
        assert_eq!(error.api_error_code(), ApiErrorCode::TrashPurgeInProgress);
        assert!(
            folder_repo::find_by_id(state.writer_db(), root.id)
                .await
                .unwrap()
                .deleted_at
                .is_none()
        );
        let mut failed: background_task::ActiveModel = delete_task.into();
        failed.status = Set(BackgroundTaskStatus::Failed);
        failed.failure_can_retry = Set(Some(true));
        failed.update(state.writer_db()).await.unwrap();
        let error = super::super::retry_task_in_scope(&state, scope, delete.id)
            .await
            .unwrap_err();
        assert_eq!(error.api_error_code(), ApiErrorCode::TrashPurgeInProgress);
        let mut canceled: background_task::ActiveModel =
            background_task_repo::find_by_id(state.writer_db(), purge.id)
                .await
                .unwrap()
                .into();
        canceled.status = Set(BackgroundTaskStatus::Canceled);
        canceled.update(state.writer_db()).await.unwrap();
        super::super::retry_task_in_scope(&state, scope, delete.id)
            .await
            .unwrap();
        let (task, context) = claim_task_with_context(&state, delete.id).await;
        super::process_folder_tree_mutation_task(&state, &task, context)
            .await
            .unwrap();
        assert!(
            folder_repo::find_by_id(state.writer_db(), root.id)
                .await
                .unwrap()
                .deleted_at
                .is_some()
        );
    }

    #[tokio::test]
    async fn trash_purge_fences_takeover_expiry_cancellation_and_terminal_workers() {
        use crate::api::api_error_code::ApiErrorCode;
        use crate::services::files::trash::coordination::{admit_mutation_on, fence_purge_on};
        use aster_forge_db::transaction;
        let state = build_test_state().await;
        let (user, _) =
            insert_test_user_and_root(&state, "purge-fence", Some(SystemClock.now())).await;
        let (other, _) =
            insert_test_user_and_root(&state, "purge-other", Some(SystemClock.now())).await;
        let now = SystemClock.now();
        let policy = crate::storage::connectors::test_support::insertable_policy(
            crate::storage::connectors::test_support::local_policy(
                "/tmp/trash-fence-unused".to_string(),
            ),
        )
        .insert(state.writer_db())
        .await
        .unwrap();
        let blob = file_blob::ActiveModel {
            hash: Set("trash-fence-blob".into()),
            size: Set(0),
            policy_id: Set(policy.id),
            storage_path: Set(Some("unused".into())),
            ref_count: Set(1),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(state.writer_db())
        .await
        .unwrap();
        let file = file::ActiveModel {
            name: Set("fenced.txt".into()),
            folder_id: Set(None),
            team_id: Set(None),
            blob_id: Set(blob.id),
            size: Set(0),
            owner_user_id: Set(Some(user.id)),
            created_by_user_id: Set(Some(user.id)),
            created_by_username: Set(user.username.clone()),
            mime_type: Set("text/plain".into()),
            extension: Set("txt".into()),
            compound_extension: Set(None),
            file_category: Set(FileCategory::Document),
            created_at: Set(now),
            updated_at: Set(now),
            deleted_at: Set(Some(now)),
            ..Default::default()
        }
        .insert(state.writer_db())
        .await
        .unwrap();

        let scope = WorkspaceStorageScope::Personal { user_id: user.id };
        let task =
            crate::services::task::trash::create_trash_purge_all_task_in_scope(&state, scope)
                .await
                .unwrap();
        let (task, context) = claim_task_with_context(&state, task.id).await;
        let lease = context.lease_guard().lease();
        let txn = transaction::begin(state.writer_db()).await.unwrap();
        fence_purge_on(&txn, scope.into(), lease, &state.forge_stores.clock)
            .await
            .unwrap();
        transaction::commit(txn).await.unwrap();
        // Another personal scope is unaffected even when it shares this database/process.
        let txn = transaction::begin(state.writer_db()).await.unwrap();
        let _admission = admit_mutation_on(
            &txn,
            WorkspaceStorageScope::Personal { user_id: other.id },
            &state.forge_stores.clock,
        )
        .await
        .unwrap();
        transaction::commit(txn).await.unwrap();
        // Lease times relative to the clock the fence reads after its locks.
        let fence_now = state
            .forge_stores
            .clock
            .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)
            .unwrap();
        for (status, token, expires, expected) in [
            (
                BackgroundTaskStatus::Processing,
                lease.processing_token + 1,
                fence_now + chrono::Duration::minutes(1),
                ApiErrorCode::TaskLeaseLost,
            ),
            (
                BackgroundTaskStatus::Processing,
                lease.processing_token,
                fence_now - chrono::Duration::minutes(1),
                ApiErrorCode::TaskLeaseLost,
            ),
            (
                BackgroundTaskStatus::Canceling,
                lease.processing_token,
                fence_now + chrono::Duration::minutes(1),
                ApiErrorCode::TaskCancellationRequested,
            ),
            (
                BackgroundTaskStatus::Succeeded,
                lease.processing_token,
                fence_now + chrono::Duration::minutes(1),
                ApiErrorCode::TaskLeaseLost,
            ),
            (
                BackgroundTaskStatus::Failed,
                lease.processing_token,
                fence_now + chrono::Duration::minutes(1),
                ApiErrorCode::TaskLeaseLost,
            ),
            (
                BackgroundTaskStatus::Canceled,
                lease.processing_token,
                fence_now + chrono::Duration::minutes(1),
                ApiErrorCode::TaskLeaseLost,
            ),
        ] {
            let mut active: background_task::ActiveModel = task.clone().into();
            active.status = Set(status);
            active.processing_token = Set(token);
            active.lease_expires_at = Set(Some(expires));
            active.update(state.writer_db()).await.unwrap();
            let txn = transaction::begin(state.writer_db()).await.unwrap();
            let error = fence_purge_on(&txn, scope.into(), lease, &state.forge_stores.clock)
                .await
                .unwrap_err();
            assert_eq!(error.api_error_code(), expected);
            txn.rollback().await.unwrap();
            // Exercise the real deletion transaction with the old worker's cached file list.
            let error = crate::services::files::file::batch_purge_in_resource_scope_silent(
                &state,
                scope.into(),
                vec![file.clone()],
                crate::services::files::trash::coordination::PurgeGuard::Task(lease),
            )
            .await
            .unwrap_err();
            assert_eq!(error.api_error_code(), expected);
            assert!(
                crate::db::repository::file_repo::find_by_id(state.writer_db(), file.id)
                    .await
                    .is_ok()
            );
            let txn = transaction::begin(state.writer_db()).await.unwrap();
            let admission = admit_mutation_on(&txn, scope, &state.forge_stores.clock).await;
            assert_eq!(admission.is_ok(), status.is_terminal());
            txn.rollback().await.unwrap();
        }
        // A successful restore after cancellation must survive the old worker's cached list.
        crate::services::files::trash::restore_file(&state, file.id, user.id)
            .await
            .unwrap();
        let error = crate::services::files::file::batch_purge_in_resource_scope_silent(
            &state,
            scope.into(),
            vec![file.clone()],
            crate::services::files::trash::coordination::PurgeGuard::Task(lease),
        )
        .await
        .unwrap_err();
        assert_eq!(error.api_error_code(), ApiErrorCode::TaskLeaseLost);
        assert!(
            crate::db::repository::file_repo::find_by_id(state.writer_db(), file.id)
                .await
                .unwrap()
                .deleted_at
                .is_none()
        );
        assert_eq!(
            crate::db::repository::file_repo::find_blobs_by_ids(state.writer_db(), &[blob.id])
                .await
                .unwrap()[&blob.id]
                .ref_count,
            1
        );
    }

    #[test]
    fn background_depth_accepts_exact_limit_and_rejects_limit_plus_one() {
        ensure_background_depth(MAX_BACKGROUND_DEPTH)
            .expect("background traversal should accept the exact depth limit");
        let error = ensure_background_depth(MAX_BACKGROUND_DEPTH + 1)
            .expect_err("background traversal should reject depth limit plus one");
        assert!(matches!(
            error,
            crate::errors::AsterError::OperationResourceLimitExceeded(_)
        ));
    }

    #[test]
    fn transient_retry_preserves_staging_but_manual_rescan_errors_do_not() {
        assert!(should_preserve_resumable_state(
            BackgroundTaskKind::FolderTreeMutation,
            &crate::errors::AsterError::database_connection("transient disconnect"),
        ));
        assert!(!should_preserve_resumable_state(
            BackgroundTaskKind::FolderTreeMutation,
            &crate::errors::AsterError::resource_locked("tree member locked"),
        ));
    }

    #[test]
    fn child_page_out_of_bounds_is_an_error_instead_of_a_stalled_frame() {
        let mut frame = Frame {
            folder_id: 1,
            next_child_after: Some(2),
            child_page: vec![2],
            next_child_index: 1,
            next_file_after: None,
            entered: true,
            files_done: true,
            depth: 0,
        };

        let error = take_next_child_frame(&mut frame)
            .expect_err("an exhausted child page must not leave the traversal frame unchanged");
        assert!(error.message().contains("child page index"));
    }

    #[tokio::test]
    async fn staging_cursor_queries_short_circuit_zero_limits() {
        let state = build_test_state().await;
        let (user, root) = insert_test_user_and_root(&state, "zero-cursor-limit", None).await;

        assert!(
            crate::db::repository::folder_repo::find_child_ids_after_id_in_scope(
                state.writer_db(),
                crate::db::repository::folder_repo::FolderScope::Personal { user_id: user.id },
                root.id,
                None,
                false,
                0,
            )
            .await
            .expect("zero-limit folder cursor should succeed")
            .is_empty()
        );
        assert!(
            crate::db::repository::file_repo::find_ids_by_folder_after_id_in_scope(
                state.writer_db(),
                crate::db::repository::file_repo::FileScope::Personal { user_id: user.id },
                root.id,
                None,
                false,
                0,
            )
            .await
            .expect("zero-limit file cursor should succeed")
            .is_empty()
        );
    }

    #[test]
    fn folder_tree_scope_and_operation_state_reject_mismatches() {
        let now = SystemClock.now();
        let mut root = folder::Model {
            id: 71,
            name: "scope-root".to_string(),
            parent_id: None,
            team_id: None,
            owner_user_id: Some(7),
            created_by_user_id: Some(7),
            created_by_username: "owner".to_string(),
            modified_by_user_id: None,
            modified_by_username: None,
            modified_at: None,
            policy_id: None,
            icon_kind: aster_drive_model::types::FolderIconKind::Default,
            icon_value: None,
            created_at: now,
            updated_at: now,
            deleted_at: None,
        };

        super::ensure_root_scope(&root, WorkspaceStorageScope::Personal { user_id: 7 })
            .expect("matching personal scope should pass");
        assert!(matches!(
            super::ensure_root_scope(&root, WorkspaceStorageScope::Personal { user_id: 8 }),
            Err(crate::errors::AsterError::RecordNotFound(_))
        ));
        assert!(matches!(
            super::ensure_root_scope(
                &root,
                WorkspaceStorageScope::Team {
                    team_id: 9,
                    actor_user_id: 7,
                }
            ),
            Err(crate::errors::AsterError::RecordNotFound(_))
        ));
        super::ensure_operation_state(&root, FolderTreeMutationOperation::Delete)
            .expect("active root should accept delete");
        assert!(
            super::ensure_operation_state(&root, FolderTreeMutationOperation::Restore).is_err()
        );

        root.team_id = Some(9);
        root.owner_user_id = None;
        root.deleted_at = Some(now);
        super::ensure_root_scope(
            &root,
            WorkspaceStorageScope::Team {
                team_id: 9,
                actor_user_id: 7,
            },
        )
        .expect("matching team scope should pass");
        super::ensure_operation_state(&root, FolderTreeMutationOperation::Restore)
            .expect("deleted root should accept restore");
        assert!(super::ensure_operation_state(&root, FolderTreeMutationOperation::Delete).is_err());
    }

    #[test]
    fn restore_parent_resolution_keeps_only_active_parents_in_scope() {
        let now = SystemClock.now();
        let scope = WorkspaceStorageScope::Personal { user_id: 7 };
        let mut parent = folder::Model {
            id: 71,
            name: "parent".to_string(),
            parent_id: None,
            team_id: None,
            owner_user_id: Some(7),
            created_by_user_id: Some(7),
            created_by_username: "owner".to_string(),
            modified_by_user_id: None,
            modified_by_username: None,
            modified_at: None,
            policy_id: None,
            icon_kind: aster_drive_model::types::FolderIconKind::Default,
            icon_value: None,
            created_at: now,
            updated_at: now,
            deleted_at: None,
        };

        assert_eq!(
            super::restore_parent_id(Ok(parent.clone()), scope).unwrap(),
            Some(parent.id)
        );
        parent.deleted_at = Some(now);
        assert_eq!(
            super::restore_parent_id(Ok(parent.clone()), scope).unwrap(),
            None
        );
        parent.deleted_at = None;
        parent.owner_user_id = Some(8);
        assert_eq!(super::restore_parent_id(Ok(parent), scope).unwrap(), None);
        assert_eq!(
            super::restore_parent_id(
                Err(crate::errors::AsterError::record_not_found(
                    "missing parent"
                )),
                scope,
            )
            .unwrap(),
            None
        );
        assert!(matches!(
            super::restore_parent_id(
                Err(crate::errors::AsterError::database_connection(
                    "parent lookup failed",
                )),
                scope,
            ),
            Err(crate::errors::AsterError::DatabaseConnection(_))
        ));
    }

    fn operation_lock_fixture(folder_id: i64, marker: &str) -> resource_lock::Model {
        resource_lock::Model {
            id: 81,
            token: "urn:uuid:folder-tree-operation".to_string(),
            namespace_id: 3,
            root_kind: LockRootKind::Folder,
            root_folder_id: Some(folder_id),
            root_file_id: None,
            depth: LockDepth::Infinity,
            mode: LockMode::Exclusive,
            origin: LockOrigin::Product,
            holder_user_id: None,
            owner_info: Some(StoredLockOwnerInfo(
                serde_json::json!({ "kind": "text", "value": marker }).to_string(),
            )),
            timeout_at: None,
            lockroot_path: Some("/scope-root".to_string()),
            created_at: SystemClock.now(),
        }
    }

    #[test]
    fn operation_lock_match_requires_folder_shape_and_task_marker() {
        let marker = super::operation_lock_marker(91);
        let matching = operation_lock_fixture(71, &marker);
        assert!(super::operation_lock_matches(&matching, 71, &marker).unwrap());

        let mut wrong_shape = matching.clone();
        wrong_shape.depth = LockDepth::Resource;
        assert!(!super::operation_lock_matches(&wrong_shape, 71, &marker).unwrap());
        assert!(!super::operation_lock_matches(&matching, 72, &marker).unwrap());
        assert!(!super::operation_lock_matches(&matching, 71, "other-task").unwrap());

        let mut malformed_owner = matching;
        malformed_owner.owner_info = Some(StoredLockOwnerInfo("{".to_string()));
        assert!(super::operation_lock_matches(&malformed_owner, 71, &marker).is_err());
    }

    #[tokio::test]
    async fn duplicate_queued_delete_and_restore_submissions_reuse_the_same_task() {
        for (fixture, operation, deleted_at) in [
            ("dedupe-delete", FolderTreeMutationOperation::Delete, None),
            (
                "dedupe-restore",
                FolderTreeMutationOperation::Restore,
                Some(SystemClock.now()),
            ),
        ] {
            let state = build_test_state().await;
            let (user, root) = insert_test_user_and_root(&state, fixture, deleted_at).await;
            let scope = WorkspaceStorageScope::Personal { user_id: user.id };

            let first =
                super::create_folder_tree_mutation_task_in_scope(&state, scope, root.id, operation)
                    .await
                    .expect("first folder-tree task should create");
            let duplicate =
                super::create_folder_tree_mutation_task_in_scope(&state, scope, root.id, operation)
                    .await
                    .expect("duplicate folder-tree task should resolve");

            assert_eq!(first.id, duplicate.id);
            assert_eq!(
                background_task::Entity::find()
                    .filter(
                        background_task::Column::Kind.eq(BackgroundTaskKind::FolderTreeMutation)
                    )
                    .count(state.writer_db())
                    .await
                    .expect("folder-tree task count should load"),
                1
            );
        }
    }

    #[tokio::test]
    async fn folder_tree_mutation_persistence_round_trips_delete_and_restore_contracts() {
        for (operation, operation_label) in [
            (FolderTreeMutationOperation::Delete, "delete"),
            (FolderTreeMutationOperation::Restore, "restore"),
        ] {
            let state = build_test_state().await;
            let payload = FolderTreeMutationTaskPayload {
                folder_id: 41,
                operation,
            };
            let result = FolderTreeMutationTaskResult {
                file_count: 17,
                folder_count: 23,
            };
            let stored = super::insert_typed_task_record(
                &state,
                state.writer_db(),
                super::TypedTaskCreate::<FolderTreeMutationTask>::new(
                    format!("{operation_label} folder tree"),
                    payload.clone(),
                    state
                        .forge_stores
                        .clock
                        .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)
                        .unwrap(),
                )
                .status(BackgroundTaskStatus::Succeeded)
                .result(&result)
                .expect("folder-tree result should serialize"),
            )
            .await
            .expect("folder-tree task should persist");
            let restored = background_task_repo::find_by_id(state.writer_db(), stored.id)
                .await
                .expect("folder-tree task should reload from the database");

            assert_eq!(restored.kind, BackgroundTaskKind::FolderTreeMutation);
            assert_eq!(
                serde_json::to_value(restored.kind).unwrap(),
                serde_json::json!("folder_tree_mutation")
            );
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(restored.payload_json.as_ref()).unwrap(),
                serde_json::json!({
                    "folder_id": 41,
                    "operation": operation_label,
                })
            );
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(
                    restored
                        .result_json
                        .as_ref()
                        .expect("folder-tree result should be stored")
                        .as_ref(),
                )
                .unwrap(),
                serde_json::json!({
                    "file_count": 17,
                    "folder_count": 23,
                })
            );
            assert_eq!(
                spec::decode_payload_as::<FolderTreeMutationTask>(&restored)
                    .expect("typed folder-tree payload should decode"),
                payload
            );
            assert_eq!(
                spec::decode_result_as::<FolderTreeMutationTask>(&restored)
                    .expect("typed folder-tree result should decode"),
                Some(result)
            );

            let payload_envelope = crate::services::task::registry::decode_task_payload(&restored)
                .expect("registry payload should decode");
            let result_envelope = crate::services::task::registry::decode_task_result(&restored)
                .expect("registry result should decode")
                .expect("registry result should exist");
            assert!(matches!(
                &payload_envelope,
                TaskPayload::FolderTreeMutation(_)
            ));
            assert!(matches!(
                &result_envelope,
                TaskResult::FolderTreeMutation(_)
            ));
            assert_eq!(
                serde_json::to_value(payload_envelope).unwrap()["kind"],
                "folder_tree_mutation"
            );
            assert_eq!(
                serde_json::to_value(result_envelope).unwrap()["kind"],
                "folder_tree_mutation"
            );
        }
    }

    #[tokio::test]
    async fn folder_tree_mutation_process_finishes_delete_restore_and_lock_takeover() {
        let state = build_test_state().await;
        let (user, parent) = insert_test_user_and_root(&state, "process-success", None).await;
        let root = memory_folder(
            &user,
            parent.id,
            "process-child".to_string(),
            SystemClock.now(),
        )
        .insert(state.writer_db())
        .await
        .expect("folder-tree process root should insert");
        let scope = WorkspaceStorageScope::Personal { user_id: user.id };

        let delete = super::create_folder_tree_mutation_task_in_scope(
            &state,
            scope,
            root.id,
            FolderTreeMutationOperation::Delete,
        )
        .await
        .expect("delete task should create");
        let (delete_task, delete_context) = claim_task_with_context(&state, delete.id).await;
        let delete_lease_guard = delete_context.lease_guard().clone();
        let persisted_token =
            super::ensure_operation_lock(&state, &delete_task, &delete_lease_guard, scope, &root)
                .await
                .expect("delete operation lock should persist");
        let adopted_token =
            super::ensure_operation_lock(&state, &delete_task, &delete_lease_guard, scope, &root)
                .await
                .expect("stale task snapshot should adopt its existing operation lock");
        assert_eq!(adopted_token, persisted_token);
        let delete_task = background_task_repo::find_by_id(state.writer_db(), delete.id)
            .await
            .expect("delete task with runtime lock token should reload");
        assert_eq!(
            super::ensure_operation_lock(&state, &delete_task, &delete_lease_guard, scope, &root,)
                .await
                .expect("runtime lock token should resolve directly"),
            persisted_token
        );

        super::process_folder_tree_mutation_task(&state, &delete_task, delete_context)
            .await
            .expect("delete task should finish");
        let deleted_root = folder_repo::find_by_id(state.writer_db(), root.id)
            .await
            .expect("deleted root should reload");
        assert!(deleted_root.deleted_at.is_some());
        assert_eq!(
            background_task_repo::find_by_id(state.writer_db(), delete.id)
                .await
                .expect("finished delete task should reload")
                .status,
            BackgroundTaskStatus::Succeeded
        );

        let restore = super::create_folder_tree_mutation_task_in_scope(
            &state,
            scope,
            root.id,
            FolderTreeMutationOperation::Restore,
        )
        .await
        .expect("restore task should create");
        let (restore_task, restore_context) = claim_task_with_context(&state, restore.id).await;
        super::process_folder_tree_mutation_task(&state, &restore_task, restore_context)
            .await
            .expect("restore task should finish");
        let restored_root = folder_repo::find_by_id(state.writer_db(), root.id)
            .await
            .expect("restored root should reload");
        assert!(restored_root.deleted_at.is_none());
        assert_eq!(restored_root.parent_id, Some(parent.id));
        assert_eq!(
            background_task_repo::find_by_id(state.writer_db(), restore.id)
                .await
                .expect("finished restore task should reload")
                .status,
            BackgroundTaskStatus::Succeeded
        );

        let mut detached_root = memory_folder(
            &user,
            parent.id,
            "process-detached-child".to_string(),
            SystemClock.now(),
        );
        detached_root.deleted_at = Set(Some(SystemClock.now()));
        let detached_root = detached_root
            .insert(state.writer_db())
            .await
            .expect("deleted folder-tree root should insert");
        let detached_restore = super::create_folder_tree_mutation_task_in_scope(
            &state,
            scope,
            detached_root.id,
            FolderTreeMutationOperation::Restore,
        )
        .await
        .expect("detached restore task should create");
        let mut deleted_parent: folder::ActiveModel = parent.into();
        deleted_parent.deleted_at = Set(Some(SystemClock.now()));
        let deleted_parent = deleted_parent
            .update(state.writer_db())
            .await
            .expect("restore parent should enter trash");
        let (detached_restore_task, detached_restore_context) =
            claim_task_with_context(&state, detached_restore.id).await;
        super::process_folder_tree_mutation_task(
            &state,
            &detached_restore_task,
            detached_restore_context,
        )
        .await
        .expect("restore should detach a root from a deleted parent");
        assert_eq!(
            folder_repo::find_by_id(state.writer_db(), detached_root.id)
                .await
                .expect("detached restored root should reload")
                .parent_id,
            None
        );

        let root_restore = super::create_folder_tree_mutation_task_in_scope(
            &state,
            scope,
            deleted_parent.id,
            FolderTreeMutationOperation::Restore,
        )
        .await
        .expect("workspace-root restore task should create");
        let (root_restore_task, root_restore_context) =
            claim_task_with_context(&state, root_restore.id).await;
        super::process_folder_tree_mutation_task(&state, &root_restore_task, root_restore_context)
            .await
            .expect("workspace-root restore should finish");
        assert_eq!(
            folder_repo::find_by_id(state.writer_db(), deleted_parent.id)
                .await
                .expect("restored workspace root should reload")
                .parent_id,
            None
        );
    }

    #[tokio::test]
    async fn folder_tree_process_rejects_missing_persisted_steps() {
        for (fixture, retained_step, missing_step) in [
            ("missing-waiting-step", None, TASK_STEP_WAITING),
            (
                "missing-tree-step",
                Some(TASK_STEP_WAITING),
                TASK_STEP_FOLDER_TREE,
            ),
        ] {
            let state = build_test_state().await;
            let (user, root) = insert_test_user_and_root(&state, fixture, None).await;
            let scope = WorkspaceStorageScope::Personal { user_id: user.id };
            let created = super::create_folder_tree_mutation_task_in_scope(
                &state,
                scope,
                root.id,
                FolderTreeMutationOperation::Delete,
            )
            .await
            .expect("folder-tree task should create");
            let task = background_task_repo::find_by_id(state.writer_db(), created.id)
                .await
                .expect("folder-tree task should load");
            let mut steps = crate::services::task::steps::parse_task_steps_json(
                task.steps_json.as_ref().map(AsRef::as_ref),
            )
            .expect("folder-tree steps should decode");
            steps.retain(|step| retained_step == Some(step.key.as_str()));
            let mut active: background_task::ActiveModel = task.into();
            active.steps_json = Set(Some(StoredTaskSteps(
                serde_json::to_string(&steps).expect("reduced folder-tree steps should serialize"),
            )));
            active
                .update(state.writer_db())
                .await
                .expect("reduced folder-tree steps should persist");
            let (task, context) = claim_task_with_context(&state, created.id).await;

            let error = super::process_folder_tree_mutation_task(&state, &task, context)
                .await
                .expect_err("missing persisted task steps must fail processing");

            assert!(error.message().contains(missing_step));
            assert_eq!(
                crate::db::repository::folder_tree_operation_repo::count(
                    state.writer_db(),
                    created.id,
                )
                .await
                .expect("failed task staging count should load"),
                0
            );
        }
    }

    #[tokio::test]
    async fn finalization_rolls_back_for_step_lock_and_lease_contract_failures() {
        let state = build_test_state().await;
        let (user, root) = insert_test_user_and_root(&state, "finalize-rollback", None).await;
        let scope = WorkspaceStorageScope::Personal { user_id: user.id };
        let created = super::create_folder_tree_mutation_task_in_scope(
            &state,
            scope,
            root.id,
            FolderTreeMutationOperation::Delete,
        )
        .await
        .expect("folder-tree task should create");
        let (task, context) = claim_task_with_context(&state, created.id).await;
        let lease_guard = context.lease_guard().clone();
        let token = super::ensure_operation_lock(&state, &task, &lease_guard, scope, &root)
            .await
            .expect("folder-tree operation lock should acquire");
        let payload = FolderTreeMutationTaskPayload {
            folder_id: root.id,
            operation: FolderTreeMutationOperation::Delete,
        };
        let mut steps = crate::services::task::steps::parse_task_steps_json(
            task.steps_json.as_ref().map(AsRef::as_ref),
        )
        .expect("folder-tree steps should decode");
        super::process_staging(
            &state,
            &task,
            &context,
            &lease_guard,
            scope,
            &payload,
            &token,
            root.clone(),
            &mut steps,
            None,
        )
        .await
        .expect("folder-tree staging should finish");
        let staged_count =
            crate::db::repository::folder_tree_operation_repo::count(state.writer_db(), created.id)
                .await
                .expect("folder-tree staging count should load");
        assert_eq!(staged_count, 1);

        let mut missing_tree_step = steps.clone();
        missing_tree_step.retain(|step| step.key != TASK_STEP_FOLDER_TREE);
        let error = super::finalize_operation(
            &state,
            &task,
            &context,
            &lease_guard,
            scope,
            &payload,
            &token,
            &mut missing_tree_step,
        )
        .await
        .expect_err("missing finalization step must roll back");
        assert!(error.message().contains(TASK_STEP_FOLDER_TREE));

        let operation_lock = lock_repo::find_by_token(state.writer_db(), &token)
            .await
            .expect("folder-tree lock lookup should execute")
            .expect("folder-tree operation lock should exist");
        let mut mismatched_lock: resource_lock::ActiveModel = operation_lock.clone().into();
        mismatched_lock.owner_info = Set(Some(StoredLockOwnerInfo(
            serde_json::json!({
                "kind": "text",
                "value": "folder-tree-task:other",
            })
            .to_string(),
        )));
        mismatched_lock
            .update(state.writer_db())
            .await
            .expect("mismatched folder-tree lock marker should persist");
        let error = super::finalize_operation(
            &state,
            &task,
            &context,
            &lease_guard,
            scope,
            &payload,
            &token,
            &mut steps,
        )
        .await
        .expect_err("mismatched finalization lock must roll back");
        assert!(error.message().contains("no longer matches"));

        let mut matching_lock: resource_lock::ActiveModel = operation_lock.into();
        matching_lock.owner_info = Set(Some(StoredLockOwnerInfo(
            serde_json::json!({
                "kind": "text",
                "value": super::operation_lock_marker(task.id),
            })
            .to_string(),
        )));
        matching_lock
            .update(state.writer_db())
            .await
            .expect("matching folder-tree lock marker should be restored");
        let mut stolen_task: background_task::ActiveModel = task.clone().into();
        stolen_task.processing_token = Set(task.processing_token + 1);
        stolen_task
            .update(state.writer_db())
            .await
            .expect("folder-tree task lease token should change");
        let error = super::finalize_operation(
            &state,
            &task,
            &context,
            &lease_guard,
            scope,
            &payload,
            &token,
            &mut steps,
        )
        .await
        .expect_err("lost finalization lease must roll back");
        assert!(super::super::is_task_lease_lost(&error));

        assert!(
            folder_repo::find_by_id(state.writer_db(), root.id)
                .await
                .expect("rolled-back folder-tree root should reload")
                .deleted_at
                .is_none()
        );
        assert_eq!(
            crate::db::repository::folder_tree_operation_repo::count(
                state.writer_db(),
                created.id,
            )
            .await
            .expect("rolled-back staging count should load"),
            staged_count
        );
        assert!(
            lock_repo::find_by_token(state.writer_db(), &token)
                .await
                .expect("rolled-back operation lock lookup should execute")
                .is_some()
        );

        super::cleanup_operation(&state, created.id, &token).await;
        let unrelated_lock = crate::services::files::lock::acquire(
            &state,
            crate::services::files::lock::LockTarget {
                workspace: crate::services::files::lock::LockWorkspace::Personal {
                    user_id: user.id,
                },
                root: crate::services::files::lock::LockRoot::Folder { folder_id: root.id },
                depth: LockDepth::Infinity,
            },
            LockMode::Exclusive,
            LockOrigin::Product,
            None,
            Some(crate::services::files::lock::ResourceLockOwnerInfo::Text(
                crate::services::files::lock::TextLockOwnerInfo {
                    value: "unrelated product lock".to_string(),
                },
            )),
            None,
            Some("/finalize-rollback".to_string()),
        )
        .await
        .expect("unrelated product lock should acquire");
        let task = background_task_repo::find_by_id(state.writer_db(), created.id)
            .await
            .expect("folder-tree task should reload for terminal cleanup");
        let txn = aster_forge_db::transaction::begin(state.writer_db())
            .await
            .unwrap();
        super::cleanup_terminal_operation_on(&txn, &task, &state.forge_stores.clock)
            .await
            .expect("terminal cleanup should ignore unrelated locks");
        aster_forge_db::transaction::commit(txn).await.unwrap();
        assert!(
            lock_repo::find_by_token(state.writer_db(), &unrelated_lock.token)
                .await
                .expect("unrelated lock lookup should execute")
                .is_some()
        );
        crate::services::files::lock::unlock_by_token_on(
            state.writer_db(),
            &state.forge_stores.clock,
            &unrelated_lock.token,
        )
        .await
        .expect("unrelated lock should clean up");

        state.writer_db().clone().close().await.unwrap();
        super::cleanup_operation(&state, created.id, "missing-lock").await;
    }

    #[tokio::test]
    async fn failed_folder_tree_task_releases_dedupe_key_for_resubmission() {
        let state = build_test_state().await;
        let (user, root) = insert_test_user_and_root(&state, "dedupe-failed", None).await;
        let scope = WorkspaceStorageScope::Personal { user_id: user.id };
        let first = super::create_folder_tree_mutation_task_in_scope(
            &state,
            scope,
            root.id,
            FolderTreeMutationOperation::Delete,
        )
        .await
        .expect("first folder-tree task should create");
        let first_model = background_task_repo::find_by_id(state.writer_db(), first.id)
            .await
            .expect("first folder-tree task should load");
        let failed_at = SystemClock.now();
        let mut failed: background_task::ActiveModel = first_model.into();
        failed.status = Set(BackgroundTaskStatus::Failed);
        failed.finished_at = Set(Some(failed_at));
        failed.updated_at = Set(failed_at);
        failed
            .update(state.writer_db())
            .await
            .expect("folder-tree task should enter failed terminal state");

        let resubmitted = super::create_folder_tree_mutation_task_in_scope(
            &state,
            scope,
            root.id,
            FolderTreeMutationOperation::Delete,
        )
        .await
        .expect("failed folder-tree task should not block resubmission");

        assert_ne!(first.id, resubmitted.id);
        assert!(
            background_task_repo::find_by_id(state.writer_db(), first.id)
                .await
                .expect("failed folder-tree task should remain available for history")
                .dedupe_key
                .is_none()
        );
        assert!(
            background_task_repo::find_by_id(state.writer_db(), resubmitted.id)
                .await
                .expect("resubmitted folder-tree task should load")
                .dedupe_key
                .is_some()
        );
    }

    #[tokio::test]
    async fn concurrent_failed_task_resubmissions_converge_on_the_new_task() {
        let state = build_test_state().await;
        let (user, root) = insert_test_user_and_root(&state, "dedupe-failed-race", None).await;
        let scope = WorkspaceStorageScope::Personal { user_id: user.id };
        let first = super::create_folder_tree_mutation_task_in_scope(
            &state,
            scope,
            root.id,
            FolderTreeMutationOperation::Delete,
        )
        .await
        .expect("first folder-tree task should create");
        let first_model = background_task_repo::find_by_id(state.writer_db(), first.id)
            .await
            .expect("first folder-tree task should load");
        let failed_at = SystemClock.now();
        let mut failed: background_task::ActiveModel = first_model.into();
        failed.status = Set(BackgroundTaskStatus::Failed);
        failed.finished_at = Set(Some(failed_at));
        failed.updated_at = Set(failed_at);
        failed
            .update(state.writer_db())
            .await
            .expect("folder-tree task should enter failed terminal state");

        let barrier = Barrier::new(2);
        let submit = || {
            super::create_folder_tree_mutation_task_in_scope_with_failed_barrier(
                &state,
                scope,
                root.id,
                FolderTreeMutationOperation::Delete,
                Some(&barrier),
            )
        };
        let (first_resubmission, second_resubmission) = tokio::join!(submit(), submit());
        let first_resubmission = first_resubmission.expect("first resubmission should resolve");
        let second_resubmission = second_resubmission.expect("second resubmission should resolve");

        assert_ne!(first_resubmission.id, first.id);
        assert_eq!(first_resubmission.id, second_resubmission.id);
        assert_eq!(
            background_task::Entity::find()
                .filter(background_task::Column::Kind.eq(BackgroundTaskKind::FolderTreeMutation))
                .count(state.writer_db())
                .await
                .expect("folder-tree task count should load"),
            2
        );
        assert!(
            background_task_repo::find_by_id(state.writer_db(), first.id)
                .await
                .expect("failed folder-tree task should remain available for history")
                .dedupe_key
                .is_none()
        );
    }

    #[tokio::test]
    async fn folder_tree_dedupe_key_separates_operation_scope_and_mutation_cycle() {
        let state = build_test_state().await;
        let (user, root) = insert_test_user_and_root(&state, "dedupe-key", None).await;
        let personal_scope = WorkspaceStorageScope::Personal { user_id: user.id };
        let team_scope = WorkspaceStorageScope::Team {
            team_id: 42,
            actor_user_id: user.id,
        };
        let delete = super::folder_tree_dedupe_key(
            personal_scope,
            &root,
            FolderTreeMutationOperation::Delete,
        )
        .unwrap();
        let restore = super::folder_tree_dedupe_key(
            personal_scope,
            &root,
            FolderTreeMutationOperation::Restore,
        )
        .unwrap();
        let team =
            super::folder_tree_dedupe_key(team_scope, &root, FolderTreeMutationOperation::Delete)
                .unwrap();
        let mut next_cycle_root = root.clone();
        next_cycle_root.updated_at += chrono::Duration::microseconds(1);
        let next_cycle = super::folder_tree_dedupe_key(
            personal_scope,
            &next_cycle_root,
            FolderTreeMutationOperation::Delete,
        )
        .unwrap();

        assert_ne!(delete, restore);
        assert_ne!(delete, team);
        assert_ne!(delete, next_cycle);
    }

    fn memory_folder(
        user: &user::Model,
        parent_id: i64,
        name: String,
        now: chrono::DateTime<Utc>,
    ) -> folder::ActiveModel {
        folder::ActiveModel {
            name: Set(name),
            parent_id: Set(Some(parent_id)),
            team_id: Set(None),
            owner_user_id: Set(Some(user.id)),
            created_by_user_id: Set(Some(user.id)),
            created_by_username: Set(user.username.clone()),
            policy_id: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
            deleted_at: Set(None),
            ..Default::default()
        }
    }

    async fn measure_real_traversal_peak(
        state: &crate::runtime::PrimaryAppState,
        user: &user::Model,
        root: folder::Model,
        expected_staged_folder_count: usize,
        mut observer: super::TraversalWorkingSetObserver,
    ) -> super::TraversalWorkingSetObserver {
        let task_info = super::create_folder_tree_mutation_task_in_scope(
            state,
            WorkspaceStorageScope::Personal { user_id: user.id },
            root.id,
            FolderTreeMutationOperation::Delete,
        )
        .await
        .expect("folder-tree memory task should create");
        let claimed_at = SystemClock.now();
        assert!(
            background_task_repo::try_claim(
                state.writer_db(),
                task_info.id,
                0,
                claimed_at,
                claimed_at - chrono::Duration::minutes(10),
                1,
                claimed_at + chrono::Duration::minutes(1),
            )
            .await
            .expect("folder-tree memory task claim should execute")
        );
        let task = background_task_repo::find_by_id(state.writer_db(), task_info.id)
            .await
            .expect("claimed folder-tree memory task should load");
        let context = TaskExecutionContext::new(
            TaskLease::new(task.id, task.processing_token),
            std::time::Duration::from_secs(60),
            CancellationToken::new(),
        );
        let lease_guard = context.lease_guard().clone();
        let scope = WorkspaceStorageScope::Personal { user_id: user.id };
        let token = super::ensure_operation_lock(state, &task, &lease_guard, scope, &root)
            .await
            .expect("folder-tree memory operation lock should acquire");
        let payload = crate::services::task::types::FolderTreeMutationTaskPayload {
            folder_id: root.id,
            operation: FolderTreeMutationOperation::Delete,
        };
        let mut steps = crate::services::task::steps::parse_task_steps_json(
            task.steps_json.as_ref().map(|raw| raw.as_ref()),
        )
        .expect("folder-tree memory task steps should decode");
        super::process_staging(
            state,
            &task,
            &context,
            &lease_guard,
            scope,
            &payload,
            &token,
            root,
            &mut steps,
            Some(&mut observer),
        )
        .await
        .expect("real folder-tree staging traversal should finish");
        assert_eq!(
            crate::db::repository::folder_tree_operation_repo::count(state.writer_db(), task.id)
                .await
                .expect("folder-tree memory staging count should load"),
            u64::try_from(expected_staged_folder_count).unwrap()
        );
        super::cleanup_operation(state, task.id, &token).await;
        assert_eq!(
            crate::db::repository::folder_tree_operation_repo::count(state.writer_db(), task.id)
                .await
                .expect("cleaned folder-tree memory staging count should load"),
            0
        );
        observer
    }

    async fn measure_wide_traversal_peak(child_count: usize) -> usize {
        const INSERT_BATCH: usize = 400;

        let state = build_test_state().await;
        let (user, root) =
            insert_test_user_and_root(&state, &format!("memory-wide-{child_count}"), None).await;
        let now = SystemClock.now();
        for batch_start in (0..child_count).step_by(INSERT_BATCH) {
            let batch_end = (batch_start + INSERT_BATCH).min(child_count);
            let children = (batch_start..batch_end).map(|index| {
                memory_folder(&user, root.id, format!("memory-child-{index:06}"), now)
            });
            folder_repo::create_many(state.writer_db(), children.collect())
                .await
                .expect("folder-tree memory children should insert");
        }
        let mut policy = crate::storage::connectors::test_support::local_policy(format!(
            "/tmp/folder-tree-memory-wide-{child_count}"
        ));
        policy.name = format!("Folder tree memory policy {child_count}");
        let policy = crate::storage::connectors::test_support::insertable_policy(policy)
            .insert(state.writer_db())
            .await
            .expect("folder-tree memory policy should insert");
        let blob = file_blob::ActiveModel {
            hash: Set(format!("folder-tree-memory-blob-{child_count}")),
            size: Set(0),
            policy_id: Set(policy.id),
            storage_path: Set(Some(format!("folder-tree-memory-blob-{child_count}"))),
            ref_count: Set(1),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(state.writer_db())
        .await
        .expect("folder-tree memory blob should insert");
        file::ActiveModel {
            name: Set("memory-file.txt".to_string()),
            folder_id: Set(Some(root.id)),
            team_id: Set(None),
            blob_id: Set(blob.id),
            size: Set(0),
            owner_user_id: Set(Some(user.id)),
            created_by_user_id: Set(Some(user.id)),
            created_by_username: Set(user.username.clone()),
            mime_type: Set("text/plain".to_string()),
            extension: Set("txt".to_string()),
            compound_extension: Set(None),
            file_category: Set(FileCategory::Document),
            created_at: Set(now),
            updated_at: Set(now),
            deleted_at: Set(None),
            ..Default::default()
        }
        .insert(state.writer_db())
        .await
        .expect("folder-tree memory file should insert");

        measure_real_traversal_peak(
            &state,
            &user,
            root,
            child_count.saturating_add(2),
            super::TraversalWorkingSetObserver::default(),
        )
        .await
        .peak_bytes
    }

    async fn measure_deep_traversal(depth: usize) -> super::TraversalWorkingSetObserver {
        const INSERT_BATCH: usize = 400;

        let page_width = usize::try_from(super::PAGE_SIZE).expect("page size should fit usize");
        let state = build_test_state().await;
        let (user, root) =
            insert_test_user_and_root(&state, &format!("memory-deep-{depth}"), None).await;
        let now = SystemClock.now();
        let mut parent_id = root.id;
        for level in 0..depth {
            let spine = memory_folder(
                &user,
                parent_id,
                format!("memory-depth-{level:04}-0000"),
                now,
            )
            .insert(state.writer_db())
            .await
            .expect("folder-tree memory spine should insert");
            for batch_start in (1..page_width).step_by(INSERT_BATCH) {
                let batch_end = (batch_start + INSERT_BATCH).min(page_width);
                let siblings = (batch_start..batch_end).map(|index| {
                    memory_folder(
                        &user,
                        parent_id,
                        format!("memory-depth-{level:04}-{index:04}"),
                        now,
                    )
                });
                folder_repo::create_many(state.writer_db(), siblings.collect())
                    .await
                    .expect("folder-tree memory depth siblings should insert");
            }
            parent_id = spine.id;
        }

        measure_real_traversal_peak(
            &state,
            &user,
            root,
            depth.saturating_add(1),
            super::TraversalWorkingSetObserver::stopping_at_stack_len(depth.saturating_add(1)),
        )
        .await
    }

    #[tokio::test(flavor = "current_thread")]
    async fn large_fixtures_keep_peak_working_set_bounded() {
        let page_width = usize::try_from(super::PAGE_SIZE).expect("page size should fit usize");
        let mut peaks = Vec::new();
        for child_count in [page_width.saturating_mul(4), page_width.saturating_mul(8)] {
            peaks.push(measure_wide_traversal_peak(child_count).await);
        }

        let baseline = peaks[0];
        for &peak in &peaks {
            assert!(
                peak <= baseline.saturating_add(4096),
                "bounded traversal peak grew with fixture size: baseline={baseline}, peak={peak}, all={peaks:?}"
            );
        }

        let deepest_fixture = 16usize;
        let depth_observer = measure_deep_traversal(deepest_fixture).await;
        let measured_depth_peaks = [4, 8, deepest_fixture].map(|depth| {
            (
                depth,
                depth_observer
                    .peak_at_stack_len(depth.saturating_add(1))
                    .expect("deep traversal should observe every stack depth"),
            )
        });
        let page_bytes = usize::try_from(super::PAGE_SIZE)
            .expect("page size should fit usize")
            .saturating_mul(std::mem::size_of::<i64>());
        for pair in measured_depth_peaks.windows(2) {
            let (shallower_depth, shallower_peak) = pair[0];
            let (deeper_depth, deeper_peak) = pair[1];
            let added_depth = deeper_depth.saturating_sub(shallower_depth);
            let added_bytes = deeper_peak.saturating_sub(shallower_peak);
            assert!(
                deeper_peak > shallower_peak,
                "cached child pages should grow with traversal depth: {measured_depth_peaks:?}"
            );
            assert!(
                added_bytes >= added_depth.saturating_mul(page_bytes),
                "each additional depth should retain one full child page: {measured_depth_peaks:?}"
            );
            assert!(
                added_bytes
                    <= added_depth.saturating_mul(
                        page_bytes
                            .saturating_mul(2)
                            .saturating_add(std::mem::size_of::<Frame>()),
                    ),
                "depth working set should remain linear in cached pages: {measured_depth_peaks:?}"
            );
        }
        let maximum_bounded_working_set = MAX_BACKGROUND_DEPTH.saturating_add(2).saturating_mul(
            page_bytes
                .saturating_mul(2)
                .saturating_add(std::mem::size_of::<Frame>()),
        );
        assert!(
            measured_depth_peaks
                .iter()
                .all(|(_, peak)| *peak <= maximum_bounded_working_set),
            "depth fixtures must remain within the configured traversal bound: bound={maximum_bounded_working_set}, peaks={measured_depth_peaks:?}"
        );
    }

    #[tokio::test]
    async fn queued_cancellation_releases_resumable_staging_and_operation_lock() {
        let state = build_test_state().await;
        let (user, root) = insert_test_user_and_root(&state, "queued-cancel", None).await;
        let scope = WorkspaceStorageScope::Personal { user_id: user.id };
        let info = super::create_folder_tree_mutation_task_in_scope(
            &state,
            scope,
            root.id,
            FolderTreeMutationOperation::Delete,
        )
        .await
        .unwrap();
        let (task, context) = claim_task_with_context(&state, info.id).await;
        super::ensure_operation_lock(&state, &task, context.lease_guard(), scope, &root)
            .await
            .unwrap();
        crate::db::repository::folder_tree_operation_repo::stage_ids(
            state.writer_db(),
            task.id,
            EntityType::Folder,
            &[root.id],
        )
        .await
        .unwrap();
        let mut retry: background_task::ActiveModel = task.clone().into();
        retry.status = Set(BackgroundTaskStatus::Retry);
        retry.processing_started_at = Set(None);
        retry.lease_expires_at = Set(None);
        retry.update(state.writer_db()).await.unwrap();
        let audit = crate::services::ops::audit::AuditContext {
            user_id: user.id,
            ip_address: None,
            user_agent: None,
        };

        for _ in 0..2 {
            let canceled = crate::services::task::cancel::request(&state, scope, task.id, &audit)
                .await
                .unwrap();
            assert_eq!(canceled.status, BackgroundTaskStatus::Canceled);
        }
        assert_eq!(
            crate::db::repository::folder_tree_operation_repo::count(state.writer_db(), task.id)
                .await
                .unwrap(),
            0
        );
        assert!(
            lock_repo::find_all_by_entity(state.writer_db(), EntityType::Folder, root.id)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            folder_repo::find_by_id(state.writer_db(), root.id)
                .await
                .unwrap()
                .deleted_at
                .is_none()
        );
    }

    #[tokio::test]
    async fn admin_terminal_cleanup_releases_staging_and_operation_lock() {
        let state = build_test_state().await;
        let now = SystemClock.now();
        let user = user::ActiveModel {
            username: Set("folder-tree-terminal-cleanup".to_string()),
            email: Set("folder-tree-terminal-cleanup@example.com".to_string()),
            password_hash: Set("not-used".to_string()),
            role: Set(UserRole::User),
            status: Set(UserStatus::Active),
            session_version: Set(0),
            email_verified_at: Set(Some(now)),
            pending_email: Set(None),
            storage_used: Set(0),
            storage_quota: Set(0),
            policy_group_id: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
            config: Set(None),
            ..Default::default()
        }
        .insert(state.writer_db())
        .await
        .expect("terminal cleanup user should insert");
        let root = folder::ActiveModel {
            name: Set("terminal-cleanup-root".to_string()),
            parent_id: Set(None),
            team_id: Set(None),
            owner_user_id: Set(Some(user.id)),
            created_by_user_id: Set(Some(user.id)),
            created_by_username: Set(user.username.clone()),
            policy_id: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
            deleted_at: Set(None),
            ..Default::default()
        }
        .insert(state.writer_db())
        .await
        .expect("terminal cleanup root should insert");
        let task_info = super::create_folder_tree_mutation_task_in_scope(
            &state,
            WorkspaceStorageScope::Personal { user_id: user.id },
            root.id,
            FolderTreeMutationOperation::Delete,
        )
        .await
        .expect("terminal cleanup task should create");
        let claimed_at = SystemClock.now();
        assert!(
            background_task_repo::try_claim(
                state.writer_db(),
                task_info.id,
                0,
                claimed_at,
                claimed_at - chrono::Duration::minutes(10),
                1,
                claimed_at + chrono::Duration::minutes(1),
            )
            .await
            .expect("terminal cleanup task claim should execute")
        );
        let task = background_task_repo::find_by_id(state.writer_db(), task_info.id)
            .await
            .expect("claimed terminal cleanup task should load");
        let lease_guard = aster_forge_tasks::TaskLeaseGuard::new(
            TaskLease::new(task.id, task.processing_token),
            std::time::Duration::from_secs(60),
        );
        super::ensure_operation_lock(
            &state,
            &task,
            &lease_guard,
            WorkspaceStorageScope::Personal { user_id: user.id },
            &root,
        )
        .await
        .expect("terminal cleanup operation lock should acquire");
        crate::db::repository::folder_tree_operation_repo::stage_ids(
            state.writer_db(),
            task.id,
            EntityType::Folder,
            &[root.id],
        )
        .await
        .expect("terminal cleanup staging should insert");
        assert!(
            background_task_repo::mark_failed(
                state.writer_db(),
                background_task_repo::TaskFailureUpdate {
                    id: task.id,
                    processing_token: task.processing_token,
                    attempt_count: 1,
                    last_error: "terminal fixture",
                    finished_at: now,
                    expires_at: now + chrono::Duration::hours(1),
                    steps_json: None,
                    failure_can_retry: false,
                },
            )
            .await
            .expect("terminal cleanup task should mark failed")
        );

        let removed = crate::services::task::cleanup_tasks_for_admin(
            &state,
            crate::services::task::AdminTaskCleanupFilters {
                finished_before: now + chrono::Duration::seconds(1),
                kind: Some(BackgroundTaskKind::FolderTreeMutation),
                status: Some(BackgroundTaskStatus::Failed),
            },
        )
        .await
        .expect("admin terminal cleanup should succeed");
        assert_eq!(removed, 1);
        assert!(matches!(
            background_task_repo::find_by_id(state.writer_db(), task.id).await,
            Err(crate::errors::AsterError::RecordNotFound(_))
        ));
        assert_eq!(
            crate::db::repository::folder_tree_operation_repo::count(state.writer_db(), task.id)
                .await
                .expect("terminal staging count should load"),
            0
        );
        assert!(
            crate::db::repository::lock_repo::find_all_by_entity(
                state.writer_db(),
                EntityType::Folder,
                root.id,
            )
            .await
            .expect("terminal operation locks should load")
            .is_empty()
        );
    }

    #[tokio::test]
    async fn malformed_folder_tree_payload_does_not_block_admin_terminal_cleanup() {
        let state = build_test_state().await;
        let now = SystemClock.now();
        let (first_user, first_root) =
            insert_test_user_and_root(&state, "cleanup-corrupt", None).await;
        let (second_user, second_root) =
            insert_test_user_and_root(&state, "cleanup-valid", None).await;
        let first = super::create_folder_tree_mutation_task_in_scope(
            &state,
            WorkspaceStorageScope::Personal {
                user_id: first_user.id,
            },
            first_root.id,
            FolderTreeMutationOperation::Delete,
        )
        .await
        .expect("corrupt cleanup fixture task should create");
        let second = super::create_folder_tree_mutation_task_in_scope(
            &state,
            WorkspaceStorageScope::Personal {
                user_id: second_user.id,
            },
            second_root.id,
            FolderTreeMutationOperation::Delete,
        )
        .await
        .expect("valid cleanup fixture task should create");

        for (task_id, corrupt_payload) in [(first.id, true), (second.id, false)] {
            let task = background_task_repo::find_by_id(state.writer_db(), task_id)
                .await
                .expect("terminal cleanup fixture task should load");
            let mut active: background_task::ActiveModel = task.into();
            active.status = Set(BackgroundTaskStatus::Failed);
            active.finished_at = Set(Some(now));
            active.expires_at = Set(now + chrono::Duration::hours(1));
            active.updated_at = Set(now);
            if corrupt_payload {
                active.payload_json = Set(StoredTaskPayload("{".to_string()));
            }
            active
                .update(state.writer_db())
                .await
                .expect("terminal cleanup fixture task should update");
        }
        crate::db::repository::folder_tree_operation_repo::stage_ids(
            state.writer_db(),
            first.id,
            EntityType::Folder,
            &[first_root.id],
        )
        .await
        .expect("corrupt task staging should insert");

        let removed = crate::services::task::cleanup_tasks_for_admin(
            &state,
            crate::services::task::AdminTaskCleanupFilters {
                finished_before: now + chrono::Duration::seconds(1),
                kind: Some(BackgroundTaskKind::FolderTreeMutation),
                status: Some(BackgroundTaskStatus::Failed),
            },
        )
        .await
        .expect("one malformed payload should not abort terminal cleanup");

        assert_eq!(removed, 2);
        assert_eq!(
            background_task::Entity::find()
                .filter(background_task::Column::Id.is_in([first.id, second.id]))
                .count(state.writer_db())
                .await
                .expect("cleaned task count should load"),
            0
        );
        assert_eq!(
            crate::db::repository::folder_tree_operation_repo::count(state.writer_db(), first.id)
                .await
                .expect("corrupt task staging count should load"),
            0
        );
    }
}
