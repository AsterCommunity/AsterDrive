//! Helpers for reading and arranging Drive's Forge task-queue rows in integration tests.

#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    reason = "test code: a panic fails the test"
)]
use aster_drive::runtime::PrimaryAppState;
use aster_drive_model::types::{BackgroundTaskKind, BackgroundTaskStatus};
use aster_forge_api::PageLimit;
use aster_forge_tasks::{
    TaskEntry, TaskFilter, TaskKind, TaskKindFilter, TaskKindName, TaskStatus, TaskView,
};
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

json_task_kind!(ThumbnailGenerate, "thumbnail_generate");
json_task_kind!(ArchivePreviewGenerate, "archive_preview_generate");
json_task_kind!(MediaMetadataExtract, "media_metadata_extract");
json_task_kind!(FolderTreeMutation, "folder_tree_mutation");
json_task_kind!(StoragePolicyTempCleanup, "storage_policy_temp_cleanup");

pub(crate) struct StoragePolicyMigrationResult;

impl TaskKind for StoragePolicyMigrationResult {
    const KIND: TaskKindName = TaskKindName::new("storage_policy_migration");
    type Payload = Value;
    type Output = aster_drive::services::task::types::StoragePolicyMigrationTaskResult;
}

/// Maps a Forge task status onto Drive's task wire status.
pub(crate) fn drive_status(view: &TaskView) -> BackgroundTaskStatus {
    match view.status() {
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
        kind: TaskKindFilter::Only(TaskKindName::new(kind.as_str())),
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

/// Lists the newest tasks of the Forge task kind `kind`, newest first.
pub(crate) async fn list_kind_name(
    state: &PrimaryAppState,
    kind: &'static str,
    limit: u64,
) -> Vec<TaskView> {
    let filter = TaskFilter {
        kind: TaskKindFilter::Only(TaskKindName::new(kind)),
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

/// Counts every task in the product namespace.
pub(crate) async fn count_all(state: &PrimaryAppState) -> u64 {
    state
        .task_queue()
        .count(&TaskFilter::default())
        .await
        .expect("task count should load")
}

/// Renders the newest task rows for assertion diagnostics.
pub(crate) async fn debug_snapshot(state: &PrimaryAppState) -> String {
    match state
        .task_queue()
        .list(&TaskFilter::default(), PageLimit::new(20, 20), None)
        .await
    {
        Ok(page) => format!("{:?}", page.items),
        Err(error) => format!("task list failed: {error}"),
    }
}

/// Loads one task by id; `None` when the row is missing.
pub(crate) async fn find(state: &PrimaryAppState, id: i64) -> Option<TaskView> {
    state
        .task_queue()
        .find(id)
        .await
        .expect("task lookup should succeed")
}

/// Overwrites a task row's lifecycle columns to `status` in the shape Forge decodes for that
/// status: terminal rows need `finished_at`, held rows a lease, failed rows a retry class.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) and bulk query update (`sea_orm::sea_query::Query::update`) predates the Forge database/Clock/KeyOrdered adoption; migrate in the owning flow"
)]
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
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) and bulk query update (`sea_orm::sea_query::Query::update`) predates the Forge database/Clock/KeyOrdered adoption; migrate in the owning flow"
)]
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

/// Reads one task's rendered info through the admin task list API, which decodes every kind
/// (including ownerless thumbnail and metadata tasks) with its handler retry budget.
pub(crate) async fn task_api_json<S, B>(app: &S, token: &str, task_id: i64) -> Value
where
    S: actix_web::dev::Service<
            actix_http::Request,
            Response = actix_web::dev::ServiceResponse<B>,
            Error = actix_web::Error,
        >,
    B: actix_web::body::MessageBody + 'static,
{
    let req = actix_web::test::TestRequest::get()
        .uri("/api/v1/admin/tasks?limit=100")
        .insert_header(("Cookie", crate::common::access_cookie_header(token)))
        .insert_header(crate::common::csrf_header_for(token))
        .to_request();
    let resp = actix_web::test::call_service(app, req).await;
    assert_eq!(
        resp.status(),
        200,
        "task #{task_id} should be readable through the admin task API"
    );
    let body: Value = actix_web::test::read_body_json(resp).await;
    body["data"]["items"]
        .as_array()
        .and_then(|items| {
            items
                .iter()
                .find(|item| item["id"].as_i64() == Some(task_id))
        })
        .cloned()
        .unwrap_or_else(|| panic!("task #{task_id} should be in the admin task list: {body}"))
}

/// The string wire value of a step status, matching the JSON API shape.
pub(crate) fn step_status_str(status: aster_forge_tasks::TaskStepStatus) -> &'static str {
    match status {
        aster_forge_tasks::TaskStepStatus::Pending => "pending",
        aster_forge_tasks::TaskStepStatus::Active => "active",
        aster_forge_tasks::TaskStepStatus::Succeeded => "succeeded",
        aster_forge_tasks::TaskStepStatus::Failed => "failed",
        aster_forge_tasks::TaskStepStatus::Skipped => "skipped",
        aster_forge_tasks::TaskStepStatus::Canceled => "canceled",
    }
}
