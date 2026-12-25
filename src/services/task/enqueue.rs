//! Enqueueing Drive tasks on Forge's queue in the caller's transaction, together
//! with the product's ownership row and subject.

use aster_forge_db::transaction::InTransaction;
use aster_forge_tasks::{Enqueued, NewTask, TaskKind, TaskView};

use crate::errors::{AsterError, Result};
use crate::runtime::TaskRuntimeState;
use crate::services::workspace::storage::WorkspaceStorageScope;

use super::owner::{self, TaskOwner};

/// Adds the owner's Forge `subject` (`team:<id>` or `user:<id>`) to `task`.
pub(super) fn with_owner_subject<K: TaskKind>(task: NewTask<K>, owner: TaskOwner) -> NewTask<K> {
    match owner.subject() {
        Some(subject) => task.subject(subject),
        None => task,
    }
}

/// Queues `task` in `txn` and records `owner` for it in the same transaction.
/// Returns the stored task and whether this call created it (`false` when an
/// active task already held the dedupe key).
pub(super) async fn enqueue_drive_task_in_txn<K: TaskKind>(
    state: &impl TaskRuntimeState,
    txn: &impl InTransaction,
    owner: TaskOwner,
    task: NewTask<K>,
) -> Result<(TaskView, bool)> {
    let enqueued = state
        .task_queue()
        .enqueue_in(txn, with_owner_subject(task, owner))
        .await?;
    let (view, created) = match enqueued {
        Enqueued::Created(view) => (view, true),
        Enqueued::Deduplicated(view) => (view, false),
    };
    owner::ensure_on(txn, view.id(), owner).await?;
    Ok((view, created))
}

/// Queues `task` in its own transaction for `scope`'s owner, wakes this
/// instance's consumers after the commit, and returns the stored task.
pub(crate) async fn create_drive_task<K: TaskKind>(
    state: &(impl TaskRuntimeState + Sync),
    scope: WorkspaceStorageScope,
    display_name: &str,
    payload: K::Payload,
) -> Result<TaskView> {
    create_drive_task_with_owner(
        state,
        TaskOwner::from_scope(scope),
        display_name,
        payload,
    )
    .await
}

/// As [`create_drive_task`], with an explicit owner (or none for a system task).
pub(crate) async fn create_drive_task_with_owner<K: TaskKind>(
    state: &(impl TaskRuntimeState + Sync),
    owner: TaskOwner,
    display_name: &str,
    payload: K::Payload,
) -> Result<TaskView> {
    let task = NewTask::<K>::new(display_name, payload);
    let view = aster_forge_db::transaction::with_transaction(
        state.writer_db(),
        async |txn| {
            let (view, _) = enqueue_drive_task_in_txn(state, txn, owner, task).await?;
            Ok::<_, AsterError>(view)
        },
    )
    .await?;
    state.task_queue().wake();
    tracing::debug!(
        task_id = view.id(),
        kind = view.kind(),
        event = "enqueue_committed",
        "background task enqueue committed"
    );
    Ok(view)
}

/// Reconstructs an owner from Forge's `subject` when the side table has no row
/// (a task created through `TaskQueue::ensure` before its owner row could be
/// written, or written outside Drive).
pub(crate) fn owner_from_subject(subject: Option<&str>) -> Option<TaskOwner> {
    let subject = subject?;
    if let Some(team_id) = subject.strip_prefix("team:") {
        return team_id.parse().ok().map(|team_id| TaskOwner {
            creator_user_id: None,
            team_id: Some(team_id),
            share_id: None,
        });
    }
    subject
        .strip_prefix("user:")
        .and_then(|user_id| user_id.parse().ok())
        .map(|user_id| TaskOwner {
            creator_user_id: Some(user_id),
            team_id: None,
            share_id: None,
        })
}

/// The workspace scope a task runs in, from its owner row (or subject fallback).
pub(crate) async fn task_scope(
    state: &impl TaskRuntimeState,
    view: &TaskView,
) -> Result<WorkspaceStorageScope> {
    let owner = match owner::find(state.writer_db(), view.id()).await? {
        Some(owner) => Some(owner),
        None => owner_from_subject(view.subject()),
    };
    owner::scope_of(view.id(), owner)
}
