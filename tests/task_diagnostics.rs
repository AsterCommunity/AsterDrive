//! Keep diagnostic capture isolated from unrelated concurrent integration tests.
#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    reason = "test code: a panic fails the test"
)]
#[macro_use]
#[path = "common/mod.rs"]
mod common;

use actix_web::test;
use aster_drive::services::task;
use aster_forge_logging::test_support::CapturedLogs;
use aster_forge_tasks::{
    NewTask, TaskFilter, TaskKind, TaskKindFilter, TaskKindName, TaskStatus as ForgeTaskStatus,
};
use sea_orm::ConnectionTrait;
use sea_orm::sea_query::{Alias, Expr, ExprTrait as _, Query};
use serde_json::Value;

struct TrashPurgeAllTestKind;

impl TaskKind for TrashPurgeAllTestKind {
    const KIND: TaskKindName = TaskKindName::new("trash_purge_all");
    const STEPS: &'static [aster_forge_tasks::TaskStepSpec] = &[
        aster_forge_tasks::TaskStepSpec {
            key: "waiting",
            title: "waiting",
        },
        aster_forge_tasks::TaskStepSpec {
            key: "purge_trash",
            title: "purge_trash",
        },
    ];
    type Payload = Value;
    type Output = Value;
}

async fn find_status(state: &aster_drive::runtime::PrimaryAppState, id: i64) -> ForgeTaskStatus {
    state
        .task_queue()
        .find(id)
        .await
        .expect("task lookup should succeed")
        .expect("task should exist")
        .status()
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`), bulk query delete (`sea_orm::sea_query::Query::delete`) and bulk query update (`sea_orm::sea_query::Query::update`) predates the Forge database/Clock/KeyOrdered adoption; migrate in the owning flow"
)]
async fn claim_diagnostics_distinguish_quota_from_empty_queue_and_keep_transaction_context() {
    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    let (token, _) = register_and_login!(app);
    let request = test::TestRequest::delete()
        .uri("/api/v1/trash")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let logs = CapturedLogs::new();
    let response = logs
        .capture_future(async { test::call_service(&app, request).await })
        .await;
    assert_eq!(response.status(), 200);
    let response: Value = test::read_body_json(response).await;
    let task_id = response["data"]["id"].as_i64().unwrap();
    let occupied = aster_forge_db::transaction::with_transaction(state.writer_db(), async |txn| {
        let view = state
            .task_queue()
            .enqueue_in(
                txn,
                NewTask::<TrashPurgeAllTestKind>::new(
                    "SECRET-task-title-canary",
                    serde_json::json!({}),
                ),
            )
            .await?;
        let view = match view {
            aster_forge_tasks::Enqueued::Created(view)
            | aster_forge_tasks::Enqueued::Deduplicated(view) => view,
        };
        Ok::<_, aster_drive::errors::AsterError>(view.id())
    })
    .await
    .unwrap();
    let now = chrono::Utc::now();
    let mut update = Query::update();
    update
        .table(Alias::new("aster_forge_tasks"))
        .value(Alias::new("status"), "processing")
        .value(Alias::new("processing_token"), 1_i64)
        .value(Alias::new("started_at"), now)
        .value(
            Alias::new("lease_expires_at"),
            now + chrono::Duration::minutes(1),
        )
        .value(Alias::new("updated_at"), now)
        .and_where(Expr::col(Alias::new("id")).eq(occupied));
    state
        .writer_db()
        .execute(&update)
        .await
        .expect("occupied task fixture should update");
    aster_drive::services::ops::config::set(&state, "task_fallback_cluster_concurrency", "1", 1)
        .await
        .unwrap();
    logs.capture_future(async {
        let blocked = task::dispatch_due(&state).await.unwrap();
        assert_eq!(blocked.claimed, 0);
        assert_eq!(find_status(&state, task_id).await, ForgeTaskStatus::Pending);
        let mut delete = Query::delete();
        delete
            .from_table(Alias::new("aster_forge_tasks"))
            .and_where(Expr::col(Alias::new("id")).eq(occupied));
        state
            .writer_db()
            .execute(&delete)
            .await
            .expect("occupied task should delete");
        let completed = task::dispatch_due(&state).await.unwrap();
        assert_eq!(completed.succeeded, 1, "{completed:?}");
        assert_eq!(task::dispatch_due(&state).await.unwrap().claimed, 0);
        // Forge's config store rejects an invalid cluster concurrency at write time, so
        // the secret value never reaches the runtime snapshot or any task claim.
        let rejected = aster_drive::services::ops::config::set(
            &state,
            "task_fallback_cluster_concurrency",
            "SECRET-quota-canary",
            1,
        )
        .await;
        assert!(
            rejected.is_err(),
            "invalid concurrency must be rejected at the boundary"
        );
        assert_eq!(
            state
                .runtime_config()
                .get("task_fallback_cluster_concurrency")
                .as_deref(),
            Some("1")
        );
        let queued =
            aster_forge_db::transaction::with_transaction(state.writer_db(), async |txn| {
                let view = state
                    .task_queue()
                    .enqueue_in(
                        txn,
                        NewTask::<TrashPurgeAllTestKind>::new(
                            "queued-after-rejection",
                            serde_json::json!({}),
                        )
                        .subject("user:1".to_string()),
                    )
                    .await?;
                let view = match view {
                    aster_forge_tasks::Enqueued::Created(view)
                    | aster_forge_tasks::Enqueued::Deduplicated(view) => view,
                };
                Ok::<_, aster_drive::errors::AsterError>(view.id())
            })
            .await
            .unwrap();
        task::dispatch_due(&state).await.unwrap();
        assert_eq!(
            find_status(&state, queued).await,
            ForgeTaskStatus::Succeeded
        );
    })
    .await;
    let text = logs.text();
    for field in [
        "enqueue_committed",
        "background task enqueue committed",
        "transaction_id=",
        "caller_file=",
    ] {
        assert!(text.contains(field), "missing {field}: {text}");
    }
    assert!(!text.contains("SECRET-task-title-canary"));
    assert!(!text.contains("SECRET-quota-canary"));
    assert_eq!(
        find_status(&state, task_id).await,
        ForgeTaskStatus::Succeeded
    );
    let unreferenced = state
        .task_queue()
        .count(&TaskFilter {
            kind: TaskKindFilter::Only(TaskKindName::new("trash_purge_all")),
            statuses: &[ForgeTaskStatus::Failed],
            subject: None,
        })
        .await
        .unwrap();
    assert_eq!(unreferenced, 0);
}
