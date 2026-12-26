//! Database authority shared by trash admission and fenced purge mutations.

use aster_drive_model::types::BackgroundTaskKind;
use aster_forge_db::transaction::InTransaction;
use aster_forge_tasks::TaskContext;
use sea_orm::QueryTrait as _;
use sea_orm::sea_query::Query;
use sea_orm::sea_query::{Alias, Expr};
use sea_orm::{ConnectionTrait, QuerySelect};

use crate::{
    api::api_error_code::ApiErrorCode,
    errors::{AsterError, Result},
    runtime::TaskRuntimeState,
    services::{
        files::lock::{self, LockWorkspace},
        task::{NAMESPACE, owner},
        workspace::storage::WorkspaceResourceScope,
    },
};

/// The statuses under which a trash purge task still owns its workspace.
const ACTIVE_TRASH_PURGE_STATUSES: [&str; 4] = ["pending", "processing", "canceling", "retry"];

/// Hold this lock until the enclosing product/admission transaction commits.
pub(crate) async fn lock_scope_on<C: ConnectionTrait>(
    db: &C,
    scope: WorkspaceResourceScope,
) -> Result<()> {
    let workspace = match scope {
        WorkspaceResourceScope::Personal { user_id } => LockWorkspace::Personal { user_id },
        WorkspaceResourceScope::Team { team_id } => LockWorkspace::Team { team_id },
    };
    lock::lock_workspace_for_mutation_on(db, workspace).await?;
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
/// Runs on the caller's connection inside the transaction that holds the
/// workspace lock. Forge's queue read APIs use their own pool and have no
/// in-transaction form: on `SQLite` (single writer connection) reading through
/// `TaskQueue` while this transaction holds the connection would wait for it.
async fn has_active_purge_in_scope<C: ConnectionTrait>(
    db: &C,
    scope: WorkspaceResourceScope,
) -> Result<bool> {
    let subject = queue_subject(scope);
    let query = Query::select()
        .column(Alias::new("id"))
        .from(Alias::new("aster_forge_tasks"))
        .and_where(Expr::col(Alias::new("namespace")).eq(NAMESPACE.as_str()))
        .and_where(Expr::col(Alias::new("kind")).eq(BackgroundTaskKind::TrashPurgeAll.as_str()))
        .and_where(Expr::col(Alias::new("status")).is_in(ACTIVE_TRASH_PURGE_STATUSES))
        .and_where(Expr::col(Alias::new("subject")).eq(subject))
        .limit(1)
        .lock_shared()
        .to_owned();
    Ok(db.query_one(&query).await?.is_some())
}

/// Admits an ordinary (non-task) mutation in `scope`: takes the workspace lock
/// and refuses while an empty-trash task is active.
pub(crate) async fn admit_mutation_on<C: ConnectionTrait>(
    db: &C,
    scope: impl Into<WorkspaceResourceScope>,
) -> Result<()> {
    let scope = scope.into();
    lock_scope_on(db, scope).await?;
    if has_active_purge_in_scope(db, scope).await? {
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
/// namespace follows, then the task row is read on the same connection to
/// confirm its kind and owning workspace. That order matches the lock order in
/// [`crate::services::workspace::scope::authorize_workspace_on`], where the task
/// fence is documented before the namespace.
pub(crate) async fn fence_purge_on(
    txn: &impl InTransaction,
    scope: WorkspaceResourceScope,
    context: &TaskContext,
) -> Result<()> {
    context.fence_in(txn).await?;
    lock_scope_on(txn, scope).await?;
    let query = Query::select()
        .column(Alias::new("kind"))
        .from(Alias::new("aster_forge_tasks"))
        .and_where(Expr::col(Alias::new("namespace")).eq(NAMESPACE.as_str()))
        .and_where(Expr::col(Alias::new("id")).eq(context.task_id()))
        .limit(1)
        .to_owned();
    let Some(row) = txn.query_one(&query).await? else {
        return Err(AsterError::internal_error(
            "Trash purge task disappeared while fenced",
        ));
    };
    let kind: String = row.try_get("", "kind")?;
    let owner = owner::find(txn, context.task_id()).await?;
    let matches_scope = match (scope, owner) {
        (WorkspaceResourceScope::Personal { user_id }, Some(owner)) => {
            owner.team_id.is_none() && owner.creator_user_id == Some(user_id)
        }
        (WorkspaceResourceScope::Team { team_id }, Some(owner)) => owner.team_id == Some(team_id),
        (_, None) => false,
    };
    if kind != BackgroundTaskKind::TrashPurgeAll.as_str() || !matches_scope {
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
    ) -> Result<()> {
        match self {
            Self::Mutation => admit_mutation_on(db, scope).await,
            Self::Task(context) => fence_purge_on(db, scope, &context).await,
            Self::Maintenance => lock_scope_on(db, scope).await,
        }
    }
}

/// The active-purging check for callers holding the runtime state rather than
/// an open connection.
pub(crate) async fn active_purge_in_scope(
    state: &impl TaskRuntimeState,
    scope: WorkspaceResourceScope,
) -> Result<bool> {
    has_active_purge_in_scope(state.writer_db(), scope).await
}
