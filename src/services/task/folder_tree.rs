//! Bounded, resumable folder-tree delete/restore tasks.

#![cfg_attr(
    test,
    expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")
)]
use std::num::NonZeroU32;

use aster_forge_db::transaction::{self, TransactionRef};
use aster_forge_tasks::{
    NewTask, TaskContext, TaskEnd, TaskFailure, TaskHandler, TaskKind, TaskKindName, TaskLaneName,
    TaskProgress, TaskRun, TaskStepInfo, TaskStepSpec, TaskView, set_task_step_active,
    set_task_step_succeeded,
};
use chrono::Utc;
use sea_orm::{ActiveModelTrait, Set};

use crate::db::repository::{
    file_repo, folder_repo, folder_tree_operation_repo, lock_namespace_repo, lock_repo,
};
use crate::errors::{AsterError, Result};
use crate::runtime::{PrimaryAppState, TaskRuntimeState};
use crate::services::commit_effects::StorageCommitEffects;
use crate::services::events::storage_change;
use crate::services::files::lock::{self, SubmittedLockCredentials};
use crate::services::task::enqueue::enqueue_drive_task_in_txn;
use crate::services::task::owner::TaskOwner;
use crate::services::task::steps::{TASK_STEP_FOLDER_TREE, TASK_STEP_WAITING};
use crate::services::task::types::{
    FolderTreeMutationOperation, FolderTreeMutationTaskPayload, FolderTreeMutationTaskResult,
    TaskInfo,
};
use crate::services::workspace::storage::WorkspaceStorageScope;
use aster_drive_model::entities::{folder as folder_entity, resource_lock};
use aster_drive_model::types::{EntityType, LockDepth, LockMode, LockOrigin};

use super::task_scope;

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
}

pub(super) const FOLDER_TREE_STEPS: &[TaskStepSpec] = &[
    TaskStepSpec {
        key: TASK_STEP_WAITING,
        title: "Waiting",
    },
    TaskStepSpec {
        key: TASK_STEP_FOLDER_TREE,
        title: "Mutate folder tree",
    },
];

pub(crate) struct FolderTreeMutationHandler {
    state: PrimaryAppState,
}

impl FolderTreeMutationHandler {
    pub(in crate::services::task) fn new(state: PrimaryAppState) -> Self {
        Self { state }
    }
}

impl TaskKind for FolderTreeMutationHandler {
    const KIND: TaskKindName = TaskKindName::new("folder_tree_mutation");
    const STEPS: &'static [TaskStepSpec] = FOLDER_TREE_STEPS;
    type Payload = FolderTreeMutationTaskPayload;
    type Output = FolderTreeMutationTaskResult;
}

impl TaskHandler for FolderTreeMutationHandler {
    const LANE: TaskLaneName = super::LANE_FALLBACK;
    const MAX_ATTEMPTS: NonZeroU32 = super::THREE_ATTEMPTS;
    type Error = AsterError;

    #[expect(
        clippy::disallowed_methods,
        reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
    )]
    async fn run(
        &self,
        task: TaskRun<'_, Self::Payload>,
        context: &TaskContext,
    ) -> Result<Self::Output> {
        let state = &self.state;
        let view = task.task();
        let payload = task.payload();
        let scope = task_scope(state, view).await?;
        let root = folder_repo::find_by_id(state.writer_db(), payload.folder_id).await?;
        ensure_root_scope(&root, scope)?;

        let marker = operation_lock_marker(view.id());
        let operation_active =
            lock_repo::find_all_by_entity(state.writer_db(), EntityType::Folder, root.id)
                .await?
                .iter()
                .any(|lock| operation_lock_matches(lock, root.id, &marker).unwrap_or(false));
        let already_applied = match payload.operation {
            FolderTreeMutationOperation::Delete => root.deleted_at.is_some(),
            FolderTreeMutationOperation::Restore => root.deleted_at.is_none(),
        };
        if already_applied && !operation_active {
            // A previous attempt committed the mutation in its product
            // transaction and lost its lease before Forge wrote the task's
            // success. The staged rows still describe the finished work.
            return staged_counts(state, view.id()).await;
        }

        ensure_operation_state(&root, payload.operation)?;
        let token = ensure_operation_lock(state, view, context, scope, &root).await?;
        let result = async {
            let mut steps = view.steps()?;
            let at = Utc::now();
            set_task_step_succeeded(
                &mut steps,
                TASK_STEP_WAITING,
                Some("Worker claimed task"),
                None,
                at,
            )?;
            set_task_step_active(
                &mut steps,
                TASK_STEP_FOLDER_TREE,
                Some("Scanning folder tree"),
                None,
                at,
            )?;
            context
                .progress(TaskProgress {
                    current: 0,
                    total: 0,
                    text: Some("Scanning folder tree"),
                    steps: Some(&steps),
                })
                .await?;

            process_staging(
                state,
                view.id(),
                context,
                scope,
                payload,
                &token,
                root,
                &mut steps,
                #[cfg(test)]
                None,
            )
            .await?;

            let task_result =
                finalize_operation(state, view.id(), context, scope, payload, &token).await?;
            let progress = i64::try_from(
                task_result
                    .file_count
                    .saturating_add(task_result.folder_count),
            )
            .unwrap_or(i64::MAX);
            set_task_step_succeeded(
                &mut steps,
                TASK_STEP_FOLDER_TREE,
                Some("Folder tree mutation finished"),
                Some((progress, progress)),
                Utc::now(),
            )?;
            context
                .progress(TaskProgress {
                    current: progress,
                    total: progress,
                    text: Some("Folder tree mutation finished"),
                    steps: Some(&steps),
                })
                .await?;
            Ok::<_, AsterError>(task_result)
        }
        .await;
        match result {
            Ok(result) => Ok(result),
            Err(error) => {
                let preserves_resumable_state = should_preserve_resumable_state(&error);
                if !preserves_resumable_state {
                    cleanup_operation(state, view.id(), &token).await;
                }
                Err(error)
            }
        }
    }

    fn failure(&self, error: &AsterError) -> TaskFailure {
        TaskFailure::new(
            super::retry::default_retry_class(error),
            error.code(),
            error,
        )
    }

    async fn on_finished_in(
        &self,
        txn: TransactionRef<'_>,
        task: &TaskView,
        end: TaskEnd<'_, Self::Output>,
    ) -> Result<()> {
        match end {
            // The mutation committed in the handler's product transaction; the
            // staged rows only serve replay detection until the outcome lands.
            TaskEnd::Succeeded(_) => {
                folder_tree_operation_repo::clear(&txn, task.id()).await?;
            }
            TaskEnd::Failed(_) | TaskEnd::Canceled => {
                cleanup_terminal_operation_on(&txn, task).await?;
            }
        }
        Ok(())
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
    )
    .await?;
    let txn = transaction::begin_write(state.writer_db()).await?;
    crate::services::files::trash::coordination::admit_mutation_on(&txn, scope, state.task_queue())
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
    let dedupe_key = folder_tree_dedupe_key(scope, &root, operation);
    let create_request = || {
        NewTask::<FolderTreeMutationHandler>::new(display_name, payload.clone())
            .dedupe(dedupe_key.clone())
    };
    // Scope serialization lets us resolve dedupe before the insert. An existing
    // failed task holding the dedupe key is requeued so a resubmission retries
    // the same operation record.
    let owner = TaskOwner::from_scope(scope);
    let (original, created) =
        enqueue_drive_task_in_txn(state, &txn, owner, create_request()).await?;
    let mut task = original;
    if !created {
        let status = task.status();
        if status == aster_forge_tasks::TaskStatus::Failed {
            #[cfg(test)]
            if let Some(barrier) = failed_task_barrier {
                barrier.wait().await;
            }
            if let aster_forge_tasks::RetryOutcome::Requeued(requeued) =
                state.task_queue().retry_in(&txn, task.id()).await?
            {
                task = requeued;
            }
        }
    }
    transaction::commit(txn).await?;
    tracing::debug!(
        task_id = task.id(),
        kind = task.kind(),
        event = "enqueue_committed",
        "background task enqueue committed"
    );
    state.task_queue().wake();
    super::get_task_in_scope(state, scope, task.id()).await
}

fn folder_tree_dedupe_key(
    scope: WorkspaceStorageScope,
    root: &folder_entity::Model,
    operation: FolderTreeMutationOperation,
) -> String {
    let scope_key = match scope {
        WorkspaceStorageScope::Personal { user_id } => format!("personal:{user_id}"),
        WorkspaceStorageScope::Team { team_id, .. } => format!("team:{team_id}"),
    };
    let operation_key = match operation {
        FolderTreeMutationOperation::Delete => "delete",
        FolderTreeMutationOperation::Restore => "restore",
    };
    format!(
        "folder-tree:{scope_key}:{}:{operation_key}:{}",
        root.id,
        root.updated_at.timestamp_micros()
    )
}

fn should_preserve_resumable_state(error: &AsterError) -> bool {
    super::is_task_lease_lost(error)
        || super::is_task_lease_renewal_timed_out(error)
        || super::is_task_worker_shutdown_requested(error)
        || super::is_task_cancellation_requested(error)
        || super::retry::default_retry_class(error).should_auto_retry()
}

async fn staged_counts(
    state: &PrimaryAppState,
    task_id: i64,
) -> Result<FolderTreeMutationTaskResult> {
    let mut file_count = 0_u64;
    let mut after_id = 0;
    loop {
        let files =
            folder_tree_operation_repo::staged_files(state.writer_db(), task_id, after_id).await?;
        let Some(last) = files.last() else {
            break;
        };
        after_id = last.id;
        file_count = file_count.saturating_add(files.len() as u64);
    }
    let mut folder_count = 0_u64;
    let mut after_id = 0;
    loop {
        let folders =
            folder_tree_operation_repo::staged_folders(state.writer_db(), task_id, after_id)
                .await?;
        let Some(last) = folders.last() else {
            break;
        };
        after_id = last.id;
        folder_count = folder_count.saturating_add(folders.len() as u64);
    }
    Ok(FolderTreeMutationTaskResult {
        file_count,
        folder_count,
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "the traversal keeps task, lease, scope, payload, lock, and progress state explicit"
)]
async fn process_staging(
    state: &PrimaryAppState,
    task_id: i64,
    context: &TaskContext,
    scope: WorkspaceStorageScope,
    payload: &FolderTreeMutationTaskPayload,
    token: &str,
    root: folder_entity::Model,
    steps: &mut [TaskStepInfo],
    #[cfg(test)] mut working_set_observer: Option<&mut TraversalWorkingSetObserver>,
) -> Result<()> {
    let lock_tokens = [token.to_string()];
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
    let mut staged = folder_tree_operation_repo::count(state.writer_db(), task_id).await?;
    let mut legacy_cleanup = false;

    while !stack.is_empty() {
        #[cfg(test)]
        if let Some(observer) = working_set_observer.as_deref_mut()
            && observer.observe(&stack)
        {
            break;
        }
        let Some(frame) = stack.last_mut() else {
            break;
        };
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
                enforce_task_root_lock(txn, &root, &lock_tokens).await?;
                folder_tree_operation_repo::stage_ids(
                    txn,
                    task_id,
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
            update_task_progress(context, staged, "Scanning folder tree", steps).await?;
            continue;
        }
        if !frame.files_done {
            let folder_id = frame.folder_id;
            let after = frame.next_file_after;
            let ids = transaction::with_transaction(state.writer_db(), async |txn| {
                enforce_task_root_lock(txn, &root, &lock_tokens).await?;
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
                let Some(last) = ids.last().copied() else {
                    break;
                };
                let staged_total = transaction::with_transaction(state.writer_db(), async |txn| {
                    enforce_task_root_lock(txn, &root, &lock_tokens).await?;
                    folder_tree_operation_repo::stage_ids(txn, task_id, EntityType::File, &ids)
                        .await
                })
                .await?;
                frame.next_file_after = Some(last);
                staged = staged
                    .checked_add(staged_total)
                    .ok_or_else(|| AsterError::internal_error("folder staging count overflow"))?;
                update_task_progress(context, staged, "Scanning folder tree", steps).await?;
            }
            continue;
        }

        if frame.next_child_index >= frame.child_page.len() {
            let parent_id = frame.folder_id;
            let after = frame.next_child_after;
            let mut child_page = transaction::with_transaction(state.writer_db(), async |txn| {
                enforce_task_root_lock(txn, &root, &lock_tokens).await?;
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
            match stack.first_mut() {
                Some(root_frame) => *root_frame = child_frame,
                None => stack.push(child_frame),
            }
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
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn finalize_operation(
    state: &PrimaryAppState,
    task_id: i64,
    context: &TaskContext,
    scope: WorkspaceStorageScope,
    payload: &FolderTreeMutationTaskPayload,
    token: &str,
) -> Result<FolderTreeMutationTaskResult> {
    let lock_tokens = [token.to_string()];
    context.ensure_active()?;
    let now = Utc::now();
    let marker = operation_lock_marker(task_id);
    let (task_result, _original_parent_id, _restored_parent_id) =
        transaction::with_transaction_effects(
            state.writer_db(),
            StorageCommitEffects::new(state),
            async |txn, effects| {
                context.fence_in(txn).await?;
                let result: Result<(FolderTreeMutationTaskResult, Option<i64>, Option<i64>)> =
                    async {
                        crate::services::files::trash::coordination::admit_mutation_on(
                            txn,
                            scope,
                            state.task_queue(),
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
                        let access =
                            crate::services::workspace::scope::authorize_workspace_mutation_on(
                                txn,
                                scope,
                                operation,
                                &crate::services::workspace::scope::WorkspaceAccessConstraints::default(
                                ),
                            )
                            .await?;
                        let root = folder_repo::find_by_id(txn, payload.folder_id).await?;
                        ensure_root_scope(&root, scope)?;
                        enforce_task_root_lock(txn, &root, &lock_tokens).await?;
                        let original_parent_id = root.parent_id;
                        let mut restored_parent_id = match payload.operation {
                            FolderTreeMutationOperation::Delete => root.parent_id,
                            FolderTreeMutationOperation::Restore => match root.parent_id {
                                Some(id) => restore_parent_id(
                                    folder_repo::find_by_id(txn, id).await,
                                    scope,
                                )?,
                                None => None,
                            },
                        };
                        // task 的深度锁保护整棵树，但不涵盖其外部父集合。删除/恢复的成员变化
                        // 必须额外检查该集合；用当前任务 token 满足自己的锁，不绕过别人的锁。
                        access
                            .collection(
                                restored_parent_id,
                                &SubmittedLockCredentials {
                                    holder_user_id: None,
                                    tokens: &lock_tokens,
                                },
                            )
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
                        let mut activity =
                            crate::services::workspace::activity::ActivityContext::actor(
                                txn,
                                state.account_store(),
                                scope.actor_user_id(),
                                crate::services::workspace::activity::ActivitySource::Task,
                            )
                            .await?;
                        activity.operation_id = format!("folder-tree:{task_id}");
                        let deleting =
                            matches!(payload.operation, FolderTreeMutationOperation::Delete);
                        let mut after_id = 0;
                        loop {
                            let files =
                                folder_tree_operation_repo::staged_files(txn, task_id, after_id)
                                    .await?;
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
                                folder_tree_operation_repo::staged_folders(txn, task_id, after_id)
                                    .await?;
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
                                    folder_tree_operation_repo::apply_delete(txn, task_id, now)
                                        .await?;
                                let mut root_active: folder_entity::ActiveModel =
                                    root.clone().into();
                                root_active.updated_at = Set(now);
                                root_active.update(txn).await.map_err(AsterError::from)?;
                                counts
                            }
                            FolderTreeMutationOperation::Restore => {
                                let mut root_active: folder_entity::ActiveModel =
                                    root.clone().into();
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
                                root_active.update(txn).await.map_err(|error| {
                                    folder_repo::map_name_db_err(error, &root.name)
                                })?;
                                // Staged restore changes only trash/update timestamps. It must not overwrite the
                                // root parent selected above, which may have been detached from an unavailable
                                // parent.
                                folder_tree_operation_repo::apply_restore(txn, task_id).await?
                            }
                        };
                        let task_result = FolderTreeMutationTaskResult {
                            file_count: counts.0,
                            folder_count: counts.1,
                        };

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
                            lock_namespace_repo::lock_by_id(txn, operation_lock.namespace_id)
                                .await?;
                        lock_repo::delete_by_id(txn, operation_lock.id).await?;
                        lock_namespace_repo::increment_generation(txn, namespace).await?;
                        Ok::<(FolderTreeMutationTaskResult, Option<i64>, Option<i64>), AsterError>(
                            (task_result, original_parent_id, restored_parent_id),
                        )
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
    Ok(task_result)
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
    view: &TaskView,
    context: &TaskContext,
    scope: WorkspaceStorageScope,
    root: &folder_entity::Model,
) -> Result<String> {
    let marker = operation_lock_marker(view.id());
    if let Some(token) = view.saved_state::<String>()?
        && let Some(existing) = lock_repo::find_by_token(state.writer_db(), &token).await?
        && operation_lock_matches(&existing, root.id, &marker)?
    {
        return Ok(token);
    }
    for lock in
        lock_repo::find_all_by_entity(state.writer_db(), EntityType::Folder, root.id).await?
    {
        if operation_lock_matches(&lock, root.id, &marker)? {
            persist_lock_token(context, &lock.token).await?;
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
    persist_lock_token(context, &lock.token).await?;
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

async fn persist_lock_token(context: &TaskContext, token: &str) -> Result<()> {
    context.save_state(&token.to_string()).await?;
    Ok(())
}

async fn cleanup_operation(state: &PrimaryAppState, task_id: i64, token: &str) {
    if let Err(error) = folder_tree_operation_repo::clear(state.writer_db(), task_id).await {
        tracing::warn!(task_id, %error, "failed to clear staged folder-tree operation members");
    }
    if let Err(error) = lock::unlock_by_token_on(state.writer_db(), token).await {
        tracing::warn!(task_id, %error, "failed to release folder-tree operation lock");
    }
}

pub(super) async fn cleanup_terminal_operation_on<C: aster_forge_db::transaction::InTransaction>(
    db: &C,
    task: &TaskView,
) -> Result<()> {
    if task.kind() != aster_drive_model::types::BackgroundTaskKind::FolderTreeMutation.as_str() {
        return Ok(());
    }
    let payload = match task.payload::<FolderTreeMutationHandler>() {
        Ok(payload) => payload,
        Err(error) => {
            tracing::error!(
                task_id = task.id(),
                %error,
                "failed to decode folder-tree task payload during terminal cleanup"
            );
            folder_tree_operation_repo::clear(db, task.id()).await?;
            return Ok(());
        }
    };
    folder_tree_operation_repo::clear(db, task.id()).await?;
    let Some(payload) = payload else {
        return Ok(());
    };
    let marker = operation_lock_marker(task.id());
    for operation_lock in
        lock_repo::find_all_by_entity_for_update(db, EntityType::Folder, payload.folder_id).await?
    {
        if !operation_lock_matches(&operation_lock, payload.folder_id, &marker)? {
            continue;
        }
        let namespace = lock_namespace_repo::lock_by_id(db, operation_lock.namespace_id).await?;
        lock_repo::delete_by_id(db, operation_lock.id).await?;
        lock_namespace_repo::increment_generation(db, namespace).await?;
    }
    Ok(())
}

async fn enforce_task_root_lock<C: aster_forge_db::transaction::InTransaction>(
    db: &C,
    root: &folder_entity::Model,
    tokens: &[String],
) -> Result<()> {
    lock::enforce_folder_mutation_on(
        db,
        root,
        LockDepth::Infinity,
        &SubmittedLockCredentials {
            holder_user_id: None,
            tokens,
        },
    )
    .await
    .map(|_| ())
}

async fn update_task_progress(
    context: &TaskContext,
    current: u64,
    status: &str,
    steps: &[TaskStepInfo],
) -> Result<()> {
    context
        .progress(TaskProgress {
            current: i64::try_from(current).unwrap_or(i64::MAX),
            total: 0,
            text: Some(status),
            steps: Some(steps),
        })
        .await?;
    Ok(())
}

fn ensure_root_scope(root: &folder_entity::Model, scope: WorkspaceStorageScope) -> Result<()> {
    match scope {
        WorkspaceStorageScope::Personal { user_id }
            if root.team_id.is_none() && root.owner_user_id == Some(user_id) =>
        {
            Ok(())
        }
        WorkspaceStorageScope::Team { team_id, .. } if root.team_id == Some(team_id) => Ok(()),
        WorkspaceStorageScope::Personal { .. } | WorkspaceStorageScope::Team { .. } => Err(
            AsterError::record_not_found("folder not found in workspace scope"),
        ),
    }
}

fn ensure_operation_state(
    root: &folder_entity::Model,
    operation: FolderTreeMutationOperation,
) -> Result<()> {
    match operation {
        FolderTreeMutationOperation::Delete if root.deleted_at.is_none() => Ok(()),
        FolderTreeMutationOperation::Restore if root.deleted_at.is_some() => Ok(()),
        FolderTreeMutationOperation::Delete | FolderTreeMutationOperation::Restore => Err(
            AsterError::record_not_found("folder is not in the requested trash state"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::{Frame, MAX_BACKGROUND_DEPTH, ensure_background_depth, take_next_child_frame};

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
}
