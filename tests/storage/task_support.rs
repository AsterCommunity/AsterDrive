//! Helpers for reading and arranging Drive's Forge task-queue rows in storage tests.

use aster_drive::runtime::PrimaryAppState;
use aster_drive_model::types::{BackgroundTaskKind, BackgroundTaskStatus};
use aster_forge_api::PageLimit;
use aster_forge_tasks::{TaskEntry, TaskFilter, TaskKind, TaskKindName, TaskStatus, TaskView};
use chrono::Utc;
use sea_orm::ConnectionTrait;
use sea_orm::sea_query::{Alias, Expr, ExprTrait, Query};
use serde_json::Value;

/// A test-side task kind decoding the stored payload and output of a Drive kind as raw JSON.
macro_rules! json_task_kind {
    ($name:ident, $wire:literal) => {
        pub(crate) struct $name;

        impl TaskKind for $name {
            const KIND: TaskKindName = TaskKindName::new($wire);
            type Payload = Value;
            type Output = Value;
        }
    };
}

json_task_kind!(StoragePolicyTempCleanup, "storage_policy_temp_cleanup");

pub(crate) struct StoragePolicyMigrationResult;

impl TaskKind for StoragePolicyMigrationResult {
    const KIND: TaskKindName = TaskKindName::new("storage_policy_migration");
    type Payload = Value;
    type Output = aster_drive::services::task::types::StoragePolicyMigrationTaskResult;
}

/// Maps a Forge task status onto Drive's task wire status.
pub(crate) fn drive_status(view: &TaskView) -> BackgroundTaskStatus {
    match view.lifecycle().phase.status() {
        TaskStatus::Pending => BackgroundTaskStatus::Pending,
        TaskStatus::Processing => BackgroundTaskStatus::Processing,
        TaskStatus::Canceling => BackgroundTaskStatus::Canceling,
        TaskStatus::Retry => BackgroundTaskStatus::Retry,
        TaskStatus::Succeeded => BackgroundTaskStatus::Succeeded,
        TaskStatus::Failed => BackgroundTaskStatus::Failed,
        TaskStatus::Canceled => BackgroundTaskStatus::Canceled,
    }
}

/// Lists the newest tasks of `kind`, newest first.
pub(crate) async fn list_kind(
    state: &PrimaryAppState,
    kind: BackgroundTaskKind,
    limit: u64,
) -> Vec<TaskView> {
    let filter = TaskFilter {
        kind: Some(TaskKindName::new(kind.as_str())),
        statuses: &[],
        subject: None,
    };
    state
        .task_queue()
        .list(&filter, PageLimit::new(limit, 1000), None)
        .await
        .expect("task list should load")
        .items
        .into_iter()
        .filter_map(|entry| match entry {
            TaskEntry::Task(view) => Some(view),
            TaskEntry::Undecodable(_) => None,
        })
        .collect()
}

/// Loads one task by id; panics when the task row is missing.
pub(crate) async fn find(state: &PrimaryAppState, id: i64) -> TaskView {
    state
        .task_queue()
        .find(id)
        .await
        .expect("task lookup should succeed")
        .expect("task should exist")
}

/// Overwrites a task row's lifecycle columns to `status` in the shape Forge decodes for that
/// status: terminal rows need `finished_at`, held rows a lease, failed rows a retry class.
pub(crate) async fn set_status(state: &PrimaryAppState, id: i64, status: BackgroundTaskStatus) {
    let now = Utc::now();
    let mut update = Query::update();
    update
        .table(Alias::new("aster_forge_tasks"))
        .value(Alias::new("status"), status.as_str())
        .value(Alias::new("updated_at"), now)
        .value(
            Alias::new("lease_expires_at"),
            Option::<chrono::DateTime<Utc>>::None,
        )
        .value(
            Alias::new("finished_at"),
            Option::<chrono::DateTime<Utc>>::None,
        )
        .value(Alias::new("failure_retry"), Option::<&str>::None);
    match status {
        BackgroundTaskStatus::Processing | BackgroundTaskStatus::Canceling => {
            update.value(
                Alias::new("lease_expires_at"),
                Some(now - chrono::Duration::hours(1)),
            );
        }
        BackgroundTaskStatus::Failed => {
            update
                .value(Alias::new("finished_at"), Some(now))
                .value(Alias::new("failure_retry"), Some("manual"));
        }
        BackgroundTaskStatus::Succeeded | BackgroundTaskStatus::Canceled => {
            update.value(Alias::new("finished_at"), Some(now));
        }
        BackgroundTaskStatus::Pending | BackgroundTaskStatus::Retry => {
            update.value(Alias::new("next_run_at"), now);
        }
    }
    update.and_where(Expr::col(Alias::new("id")).eq(id));
    state
        .writer_db()
        .execute(&update.to_owned())
        .await
        .expect("task row should update");
}

/// Moves a task's creation time back so a handler's startup grace has already elapsed.
pub(crate) async fn backdate_created_at(
    state: &PrimaryAppState,
    id: i64,
    earlier: chrono::Duration,
) {
    let at = Utc::now() - earlier;
    let update = Query::update()
        .table(Alias::new("aster_forge_tasks"))
        .value(Alias::new("created_at"), at)
        .value(Alias::new("next_run_at"), at)
        .and_where(Expr::col(Alias::new("id")).eq(id))
        .to_owned();
    state
        .writer_db()
        .execute(&update)
        .await
        .expect("task schedule should update");
}
