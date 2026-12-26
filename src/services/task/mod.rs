//! Persistent background tasks on Forge's task queue (`aster_forge_tasks::TaskQueue`).
//!
//! Forge owns the queue table (`aster_forge_tasks`), the lifecycle executor, claims,
//! leases, retries, steps and retention. Drive owns its task kinds and payload/result
//! types (each kind implements `TaskKind` + `TaskHandler` in its service module), its
//! ownership side table (`background_task_owners`), the enqueue entry points and this
//! task API. The runtime mounts the lane consumers built in [`queue`].

pub(crate) mod archive;
pub(crate) mod blob_maintenance;
pub(crate) mod cancel;
mod enqueue;
mod error;
mod execution;
pub(crate) mod folder_tree;
mod info;
mod kinds;
pub(crate) mod media_metadata;
pub(crate) mod offline_download;
mod owner;
mod presentation;
mod queue;
mod retry;
mod steps;
pub(crate) mod storage_migration;
pub(crate) mod storage_policy_cleanup;
pub(crate) mod storage_policy_forced_purge;
pub(crate) mod thumbnail;
pub(crate) mod trash;
pub mod types;

use std::num::NonZeroU32;

use aster_drive_model::types::{BackgroundTaskKind, BackgroundTaskStatus};
use aster_forge_api::{CursorPage, IdCursor, PageLimit};
use aster_forge_db::transaction;
use aster_forge_tasks::{
    TaskContext, TaskFilter, TaskKindName, TaskLaneName, TaskStatus, TaskView,
};
use chrono::Utc;

use crate::api::api_error_code::ApiErrorCode;
use crate::config::operations;
use crate::errors::{AsterError, Result, validation_error_with_code};
use crate::runtime::{PrimaryAppState, SharedRuntimeState, TaskRuntimeState};
use crate::services::{
    ops::audit::{self, AuditContext},
    workspace::storage::WorkspaceStorageScope,
};

pub(crate) use enqueue::{create_drive_task, task_scope};
use owner::TaskOwner;
pub(crate) use queue::{TASK_CONSUMERS_COMPONENT, task_consumers, task_consumers_component};
use types::{TaskEntry, TaskInfo};

/// Drive's task namespace in Forge's queue (reverse-DNS product identifier).
pub(crate) const NAMESPACE: aster_forge_utils::reverse_dns::ReverseDns =
    aster_forge_utils::reverse_dns::ReverseDns::new("com.astercosm.drive");

/// The five product lanes; their limits are read from the runtime configuration.
pub(super) const LANE_ARCHIVE: TaskLaneName = TaskLaneName::new("archive");
pub(super) const LANE_THUMBNAIL: TaskLaneName = TaskLaneName::new("thumbnail");
pub(super) const LANE_OFFLINE_DOWNLOAD: TaskLaneName = TaskLaneName::new("offline_download");
pub(super) const LANE_STORAGE_MIGRATION: TaskLaneName = TaskLaneName::new("storage_migration");
pub(super) const LANE_FALLBACK: TaskLaneName = TaskLaneName::new("fallback");

/// Attempt budgets for handlers (Forge's `TaskHandler::MAX_ATTEMPTS` is a constant).
pub(super) const ONE_ATTEMPT: NonZeroU32 = match NonZeroU32::new(1) {
    Some(attempts) => attempts,
    None => NonZeroU32::MIN,
};
pub(super) const THREE_ATTEMPTS: NonZeroU32 = match NonZeroU32::new(3) {
    Some(attempts) => attempts,
    None => NonZeroU32::MIN,
};

/// Default lifetime in hours for task artifact directories.
pub(super) const DEFAULT_TASK_RETENTION_HOURS: i64 = 24;

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct AdminTaskListFilters {
    pub(crate) kind: Option<BackgroundTaskKind>,
    pub(crate) status: Option<BackgroundTaskStatus>,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct AdminTaskCleanupFilters {
    pub(crate) finished_before: chrono::DateTime<chrono::Utc>,
    pub(crate) kind: Option<BackgroundTaskKind>,
    pub(crate) status: Option<BackgroundTaskStatus>,
}

impl crate::services::workspace::storage::StorageCancellationCheck for TaskContext {
    fn checkpoint(&self) -> Result<()> {
        self.ensure_active().map_err(AsterError::from)
    }
}

pub(crate) async fn list_tasks_paginated_in_scope(
    state: &impl TaskRuntimeState,
    scope: WorkspaceStorageScope,
    limit: PageLimit,
    cursor: Option<IdCursor>,
) -> Result<CursorPage<TaskEntry, IdCursor>> {
    crate::services::workspace::scope::authorize_workspace_on(
        state.writer_db(),
        scope,
        crate::services::workspace::scope::WorkspaceOperation::ReadMetadata,
        &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
    )
    .await?;

    let limit = limit.at_most(operations::task_list_max_limit(state.runtime_config()));
    let subject = match scope {
        WorkspaceStorageScope::Personal { user_id } => format!("user:{user_id}"),
        WorkspaceStorageScope::Team { team_id, .. } => format!("team:{team_id}"),
    };
    let filter = TaskFilter {
        kind: None,
        statuses: &[],
        subject: Some(&subject),
    };
    list_page(state, &filter, limit, cursor).await
}

pub(crate) async fn list_tasks_paginated_for_admin(
    state: &impl TaskRuntimeState,
    limit: PageLimit,
    filters: AdminTaskListFilters,
    cursor: Option<IdCursor>,
) -> Result<CursorPage<TaskEntry, IdCursor>> {
    let limit = limit.at_most(operations::task_list_max_limit(state.runtime_config()));
    let Some(kind) = filter_kind(filters.kind)? else {
        return Ok(CursorPage::new(Vec::new(), 0, limit.get(), None));
    };
    let statuses: Vec<TaskStatus> = filters.status.into_iter().map(TaskStatus::from).collect();
    let filter = TaskFilter {
        kind,
        statuses: &statuses,
        subject: None,
    };
    list_page(state, &filter, limit, cursor).await
}

async fn list_page(
    state: &impl TaskRuntimeState,
    filter: &TaskFilter<'_>,
    limit: PageLimit,
    cursor: Option<IdCursor>,
) -> Result<CursorPage<TaskEntry, IdCursor>> {
    let page = state
        .task_queue()
        .list(filter, limit, cursor.as_ref())
        .await?;
    let items = info::hydrate_page(state, page.items).await?;
    Ok(CursorPage::new(
        items,
        page.total,
        page.limit,
        page.next_cursor,
    ))
}

/// Maps an optional `BackgroundTaskKind` filter to Forge's kind name. `None` means
/// the filter names a kind Drive does not run, so the caller returns an empty page.
fn filter_kind(kind: Option<BackgroundTaskKind>) -> Result<Option<Option<TaskKindName>>> {
    match kind {
        None => Ok(Some(None)),
        Some(kind) => Ok(kinds::kind_name(kind).map(Some)),
    }
}

pub(crate) async fn cleanup_tasks_for_admin(
    state: &impl TaskRuntimeState,
    filters: AdminTaskCleanupFilters,
) -> Result<u64> {
    if let Some(status) = filters.status
        && !status.is_terminal()
    {
        return Err(AsterError::validation_error(
            "only completed task statuses can be cleaned up",
        ));
    }
    let Some(kind) = filter_kind(filters.kind)? else {
        return Ok(0);
    };
    let statuses: Vec<TaskStatus> = filters.status.into_iter().map(TaskStatus::from).collect();
    let filter = TaskFilter {
        kind,
        statuses: &statuses,
        subject: None,
    };
    let now = Utc::now();
    let retention = (now - filters.finished_before).to_std().unwrap_or_default();
    Ok(state
        .task_queue()
        .purge_finished(&filter, retention, u64::MAX)
        .await?)
}

pub(crate) async fn get_task_in_scope(
    state: &impl TaskRuntimeState,
    scope: WorkspaceStorageScope,
    task_id: i64,
) -> Result<TaskInfo> {
    crate::services::workspace::scope::authorize_workspace_on(
        state.writer_db(),
        scope,
        crate::services::workspace::scope::WorkspaceOperation::ReadMetadata,
        &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
    )
    .await?;
    let view = state
        .task_queue()
        .find(task_id)
        .await?
        .ok_or_else(|| AsterError::record_not_found(format!("task #{task_id}")))?;
    ensure_task_in_scope(state, &view, scope).await?;
    match info::one_entry(state, &view).await? {
        TaskEntry::Task(task) => Ok(task),
        TaskEntry::Undecodable { id } => Err(AsterError::internal_error(format!(
            "task #{id} does not decode"
        ))),
    }
}

pub(crate) async fn ensure_task_in_scope(
    state: &impl SharedRuntimeState,
    view: &TaskView,
    scope: WorkspaceStorageScope,
) -> Result<()> {
    let owner = match owner::find(state.writer_db(), view.id()).await? {
        Some(owner) => Some(owner),
        None => enqueue::owner_from_subject(view.subject()),
    };
    match scope {
        WorkspaceStorageScope::Personal { user_id } => {
            if owner.is_some_and(|owner| owner.team_id.is_some()) {
                return Err(AsterError::auth_forbidden(
                    "task belongs to a team workspace",
                ));
            }
            let creator_user_id =
                owner
                    .and_then(|owner| owner.creator_user_id)
                    .ok_or_else(|| {
                        AsterError::internal_error(format!(
                            "task #{} is missing creator_user_id",
                            view.id()
                        ))
                    })?;
            crate::ownership::verify_owner(creator_user_id, user_id, "task")?;
        }
        WorkspaceStorageScope::Team { team_id, .. } => {
            if owner.and_then(|owner| owner.team_id) != Some(team_id) {
                return Err(AsterError::auth_forbidden("task is outside team workspace"));
            }
        }
    }
    Ok(())
}

pub(crate) async fn retry_task_in_scope(
    state: &impl TaskRuntimeState,
    scope: WorkspaceStorageScope,
    task_id: i64,
) -> Result<TaskInfo> {
    crate::services::workspace::scope::authorize_workspace_on(
        state.writer_db(),
        scope,
        crate::services::workspace::scope::WorkspaceOperation::ReadMetadata,
        &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
    )
    .await?;
    let view = state
        .task_queue()
        .find(task_id)
        .await?
        .ok_or_else(|| AsterError::record_not_found(format!("task #{task_id}")))?;
    ensure_task_in_scope(state, &view, scope).await?;
    let kind = task_kind(&view)?;
    // 准入必须先于任何副作用，不能让无权重试的人先触发产品写入。
    crate::services::workspace::scope::require_task_control_on(
        state.writer_db(),
        scope.actor_user_id(),
        kind,
    )
    .await?;

    let outcome = transaction::with_transaction(state.writer_db(), async |txn| {
        crate::services::workspace::scope::authorize_workspace_on(
            txn,
            scope,
            crate::services::workspace::scope::WorkspaceOperation::RetryTask,
            &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
        )
        .await?;
        crate::services::workspace::scope::require_task_control_on(
            txn,
            scope.actor_user_id(),
            kind,
        )
        .await?;
        match kind {
            BackgroundTaskKind::TrashPurgeAll => {
                crate::services::files::trash::coordination::lock_scope_on(txn, scope.into())
                    .await?;
            }
            BackgroundTaskKind::FolderTreeMutation => {
                crate::services::files::trash::coordination::admit_mutation_on(txn, scope).await?;
            }
            _ => {}
        }
        Ok::<_, AsterError>(state.task_queue().retry_in(txn, task_id).await?)
    })
    .await?;
    match outcome {
        aster_forge_tasks::RetryOutcome::Requeued(_) => {}
        aster_forge_tasks::RetryOutcome::NotFailed(_) => {
            return Err(validation_error_with_code(
                ApiErrorCode::TaskRetryStatusConflict,
                "only failed tasks can be retried",
            ));
        }
        aster_forge_tasks::RetryOutcome::NotRetryable(_) => {
            return Err(validation_error_with_code(
                ApiErrorCode::TaskRetryNotAllowed,
                "this task failure cannot be retried",
            ));
        }
        aster_forge_tasks::RetryOutcome::NotFound => {
            return Err(AsterError::record_not_found(format!("task #{task_id}")));
        }
    }
    state.task_queue().wake();
    tracing::debug!(
        task_id,
        kind = kind.as_str(),
        event = "retry_committed",
        "background task retry committed"
    );
    get_task_in_scope(state, scope, task_id).await
}

pub(crate) async fn retry_task_in_scope_with_audit(
    state: &impl TaskRuntimeState,
    scope: WorkspaceStorageScope,
    task_id: i64,
    audit_ctx: &AuditContext,
) -> Result<TaskInfo> {
    let previous = get_task_in_scope(state, scope, task_id).await?;
    let task = retry_task_in_scope(state, scope, task_id).await?;
    audit::log_with_details(
        state,
        audit_ctx,
        audit::AuditAction::TaskRetry,
        crate::services::ops::audit::AuditEntityType::Task,
        Some(task.id),
        Some(&task.display_name),
        || {
            audit::details(audit::TaskRetryAuditDetails {
                kind: format!("{:?}", previous.kind),
                previous_attempt_count: previous.attempt_count,
            })
        },
    )
    .await;
    Ok(task)
}

fn task_kind(view: &TaskView) -> Result<BackgroundTaskKind> {
    kinds::kind_from_wire(view.kind()).ok_or_else(|| {
        AsterError::internal_error(format!(
            "task #{} has an unknown or retired kind '{}'",
            view.id(),
            view.kind()
        ))
    })
}

/// Removes expired background task artifact directories from every configured
/// temp root and returns how many directories were cleaned. Task records stay
/// in Forge's table until the queue's retention upkeep purges them.
pub(crate) async fn cleanup_expired(state: &impl TaskRuntimeState) -> Result<u64> {
    let mut cleaned = cleanup_expired_in_root(state, &state.config().server.temp_dir).await?;
    if let Some(temp_root) = operations::offline_download_temp_dir(state.runtime_config())
        && temp_root != state.config().server.temp_dir
    {
        cleaned += cleanup_expired_in_root(state, &temp_root).await?;
    }
    Ok(cleaned)
}

async fn cleanup_expired_in_root(state: &impl TaskRuntimeState, temp_root: &str) -> Result<u64> {
    let now = Utc::now();
    let retention = chrono::Duration::hours(load_task_retention_hours(state));
    let tasks_root = aster_forge_utils::paths::join_path(temp_root, "tasks");
    let mut entries = match tokio::fs::read_dir(&tasks_root).await {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => {
            return Err(AsterError::storage_driver_error(format!(
                "read task temp root {tasks_root}: {error}"
            )));
        }
    };
    let mut cleaned = 0;

    while let Some(entry) = entries.next_entry().await.map_err(|error| {
        AsterError::storage_driver_error(format!("iterate task temp root {tasks_root}: {error}"))
    })? {
        let path = entry.path();
        let path_display = path.to_string_lossy().to_string();
        let file_type = entry.file_type().await.map_err(|error| {
            AsterError::storage_driver_error(format!(
                "read task temp entry type {path_display}: {error}"
            ))
        })?;
        if !file_type.is_dir() {
            continue;
        }

        let dir_name = entry.file_name();
        let Some(dir_name) = dir_name.to_str() else {
            tracing::warn!(path = %path_display, "skipping task temp dir with non-utf8 name");
            continue;
        };
        let Ok(task_id) = dir_name.parse::<i64>() else {
            tracing::warn!(path = %path_display, "skipping task temp dir with invalid task id");
            continue;
        };

        // 这里只删“产物目录”，不删任务记录：
        // - 终态且过了产物保留期的任务：删 temp 目录，保留历史行；
        // - 数据库里已经没有任务行的孤儿目录：直接删，避免长期泄露磁盘。
        let should_cleanup = match state.task_queue().find(task_id).await {
            Ok(Some(view)) => {
                matches!(
                    view.lifecycle().phase.status(),
                    TaskStatus::Succeeded | TaskStatus::Failed | TaskStatus::Canceled
                ) && view
                    .lifecycle()
                    .phase
                    .finished_at()
                    .is_some_and(|finished_at| finished_at + retention <= now)
            }
            Ok(None) => {
                tracing::warn!(
                    task_id,
                    path = %path_display,
                    "cleaning orphaned task temp dir without task record"
                );
                true
            }
            Err(error) => return Err(error.into()),
        };
        if !should_cleanup {
            continue;
        }

        aster_forge_utils::fs::cleanup_temp_dir(&path).await;
        let still_exists = tokio::fs::try_exists(&path).await.map_err(|error| {
            AsterError::storage_driver_error(format!(
                "verify task temp dir cleanup {path_display}: {error}"
            ))
        })?;
        if still_exists {
            tracing::warn!(
                task_id,
                path = %path_display,
                "task temp dir still exists after cleanup attempt"
            );
            continue;
        }
        cleaned += 1;
    }

    Ok(cleaned)
}

fn load_task_retention_hours(state: &impl SharedRuntimeState) -> i64 {
    let Some(raw) = state.runtime_config().get("task_retention_hours") else {
        return DEFAULT_TASK_RETENTION_HOURS;
    };
    match raw.parse::<i64>() {
        Ok(hours) if hours > 0 => hours,
        _ => {
            tracing::warn!(
                "invalid task_retention_hours value '{}', using default",
                raw
            );
            DEFAULT_TASK_RETENTION_HOURS
        }
    }
}

pub(crate) fn is_task_lease_lost(error: &AsterError) -> bool {
    error.api_error_code_override() == Some(ApiErrorCode::TaskLeaseLost)
}

pub(crate) fn is_task_lease_renewal_timed_out(error: &AsterError) -> bool {
    error.api_error_code_override() == Some(ApiErrorCode::TaskLeaseRenewalTimedOut)
}

pub(crate) fn is_task_worker_shutdown_requested(error: &AsterError) -> bool {
    error.api_error_code_override() == Some(ApiErrorCode::TaskWorkerShutdownRequested)
}

pub(crate) fn is_task_cancellation_requested(error: &AsterError) -> bool {
    error.api_error_code_override() == Some(ApiErrorCode::TaskCancellationRequested)
}
