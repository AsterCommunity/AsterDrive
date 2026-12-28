//! Database authority shared by trash admission and fenced purge mutations.

use aster_drive_model::types::BackgroundTaskKind;
use aster_forge_db::transaction::InTransaction;
use aster_forge_tasks::{
    TaskContext, TaskFilter, TaskKindFilter, TaskKindName, TaskQueue, TaskStatus,
};

use crate::{
    api::api_error_code::ApiErrorCode,
    errors::{AsterError, Result},
    services::{
        files::lock::{self, LockWorkspace},
        task::owner,
        workspace::storage::WorkspaceResourceScope,
    },
};

const TRASH_PURGE_KIND: TaskKindName =
    TaskKindName::new(BackgroundTaskKind::TrashPurgeAll.as_str());

/// The statuses under which a trash purge task still owns its workspace.
const ACTIVE_TRASH_PURGE_STATUSES: [TaskStatus; 4] = [
    TaskStatus::Pending,
    TaskStatus::Processing,
    TaskStatus::Canceling,
    TaskStatus::Retry,
];

/// Hold this lock until the enclosing product/admission transaction commits.
pub(crate) async fn lock_scope_on<C: InTransaction>(
    db: &C,
    scope: WorkspaceResourceScope,
) -> Result<()> {
    let workspace = match scope {
        WorkspaceResourceScope::Personal { user_id } => LockWorkspace::Personal { user_id },
        WorkspaceResourceScope::Team { team_id } => LockWorkspace::Team { team_id },
    };
    lock::lock_workspace_for_mutation_on(db, workspace, &aster_drive_migration::system_clock())
        .await?;
    Ok(())
}

/// The queue subject of `scope`: `user:<id>` for a personal workspace and
/// `team:<id>` for a team workspace.
pub(crate) fn queue_subject(scope: WorkspaceResourceScope) -> String {
    match scope {
        WorkspaceResourceScope::Personal { user_id } => format!("user:{user_id}"),
        WorkspaceResourceScope::Team { team_id } => format!("team:{team_id}"),
    }
}

/// Reports whether `scope` has an active trash-purge task.
///
/// Reads inside the caller's transaction that holds the workspace lock, so
/// the existence check sees the same committed state as the mutation and on
/// `SQLite` never waits for its own writer connection.
async fn has_active_purge_in_scope(
    txn: &impl InTransaction,
    queue: &TaskQueue,
    scope: WorkspaceResourceScope,
) -> Result<bool> {
    let subject = queue_subject(scope);
    let filter = TaskFilter {
        kind: TaskKindFilter::Only(TRASH_PURGE_KIND),
        statuses: &ACTIVE_TRASH_PURGE_STATUSES,
        subject: Some(&subject),
    };
    Ok(queue.matches_in(txn, &filter, &[]).await?)
}

/// Admits an ordinary (non-task) mutation in `scope`: takes the workspace lock
/// and refuses while an empty-trash task is active.
pub(crate) async fn admit_mutation_on<C: InTransaction>(
    db: &C,
    scope: impl Into<WorkspaceResourceScope>,
    queue: &TaskQueue,
) -> Result<()> {
    let scope = scope.into();
    lock_scope_on(db, scope).await?;
    if has_active_purge_in_scope(db, queue, scope).await? {
        return Err(AsterError::conflict(
            "Trash is being emptied; wait until the task finishes before restoring or deleting items",
        )
        .with_api_error_code(ApiErrorCode::TrashPurgeInProgress));
    }
    Ok(())
}

/// Fence every destructive transaction, including an old worker after lease takeover.
///
/// Forge's `TaskContext::fence_in` locks the task row first; the workspace
/// namespace follows, then the task row is read in the same transaction to
/// confirm its kind and owning workspace. That order matches the lock order in
/// [`crate::services::workspace::scope::authorize_workspace_on`], where the task
/// fence is documented before the namespace.
pub(crate) async fn fence_purge_on(
    txn: &impl InTransaction,
    scope: WorkspaceResourceScope,
    context: &TaskContext,
    queue: &TaskQueue,
) -> Result<()> {
    context.fence_in(txn).await?;
    lock_scope_on(txn, scope).await?;
    let Some(task) = queue.find_in(txn, context.task_id()).await? else {
        return Err(AsterError::internal_error(
            "Trash purge task disappeared while fenced",
        ));
    };
    let owner = owner::find(txn, context.task_id()).await?;
    let matches_scope = match (scope, owner) {
        (WorkspaceResourceScope::Personal { user_id }, Some(owner)) => {
            owner.team_id.is_none() && owner.creator_user_id == Some(user_id)
        }
        (WorkspaceResourceScope::Team { team_id }, Some(owner)) => owner.team_id == Some(team_id),
        (_, None) => false,
    };
    if task.kind() != TRASH_PURGE_KIND.as_str() || !matches_scope {
        return Err(AsterError::internal_error(
            "Trash purge fence belongs to another scope or task kind",
        ));
    }
    Ok(())
}

/// Destructive purge callers must state whether they are ordinary mutations, a
/// fenced empty-trash worker, or internal maintenance outside this workflow.
#[derive(Clone)]
pub(crate) enum PurgeGuard {
    Mutation,
    Task(TaskContext),
    Maintenance,
}

impl PurgeGuard {
    pub(crate) async fn enforce_on<C: InTransaction>(
        self,
        db: &C,
        scope: WorkspaceResourceScope,
        queue: &TaskQueue,
    ) -> Result<()> {
        match self {
            Self::Mutation => admit_mutation_on(db, scope, queue).await,
            Self::Task(context) => fence_purge_on(db, scope, &context, queue).await,
            Self::Maintenance => lock_scope_on(db, scope).await,
        }
    }
}
