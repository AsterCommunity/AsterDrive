//! Unit tests for the product's task handlers, retry policies and publication
//! receipts. Forge owns the queue engine (claims, leases, heartbeats, CAS and
//! retention), so tests here drive the product consumers through Forge's queue.

use std::time::Duration;

use aster_drive_model::entities::{file, file_blob, folder, user};
use aster_drive_model::types::{BackgroundTaskStatus, EntityType, UserRole, UserStatus};
use aster_forge_db::transaction;
use aster_forge_tasks::{
    Enqueued, NewTask, TaskFailureRetry, TaskHandler, TaskKind, TaskKindName, TaskRetryClass,
    TaskStatus, TaskStop, TaskView,
};
use chrono::Utc;
use sea_orm::sea_query::{Alias, Expr, ExprTrait as _, Query};
use sea_orm::{ActiveModelTrait, ConnectionTrait, Set};
use serde_json::Value;

use crate::api::api_error_code::ApiErrorCode;
use crate::db::repository::{file_repo, folder_repo, folder_tree_operation_repo, lock_repo};
use crate::errors::AsterError;
use crate::runtime::PrimaryAppState;
use crate::services::task::archive::{
    ArchiveCompressHandler, ArchiveCompressRetryPolicy, ArchiveExtractHandler,
    ArchiveExtractRetryPolicy, ArchivePreviewHandler,
};
use crate::services::task::blob_maintenance::BlobMaintenanceHandler;
use crate::services::task::folder_tree::FolderTreeMutationHandler;
use crate::services::task::media_metadata::{MediaMetadataHandler, MediaMetadataRetryPolicy};
use crate::services::task::offline_download::OfflineDownloadHandler;
use crate::services::task::retry::TaskRetryPolicy;
use crate::services::task::storage_migration::StoragePolicyMigrationHandler;
use crate::services::task::storage_policy_cleanup::StoragePolicyTempCleanupHandler;
use crate::services::task::storage_policy_forced_purge::StoragePolicyForcedPurgeHandler;
use crate::services::task::thumbnail::{
    ImagePreviewGenerateHandler, ThumbnailGenerateHandler, ThumbnailRetryPolicy,
};
use crate::services::task::trash::TrashPurgeAllHandler;
use crate::services::task::types::FolderTreeMutationOperation;
use crate::services::workspace::storage::WorkspaceStorageScope;
use aster_drive_storage::error::{StorageErrorKind, storage_driver_error};
use aster_forge_file_classification::FileCategory;

mod publication;

macro_rules! test_task_kind {
    ($name:ident, $wire:literal) => {
        struct $name;

        impl TaskKind for $name {
            const KIND: TaskKindName = TaskKindName::new($wire);
            type Payload = Value;
            type Output = Value;
        }
    };
}

test_task_kind!(ArchiveCompressTestKind, "archive_compress");
test_task_kind!(ArchiveExtractTestKind, "archive_extract");
test_task_kind!(ThumbnailGenerateTestKind, "thumbnail_generate");

async fn build_dispatch_test_state() -> PrimaryAppState {
    crate::runtime::test_support::primary_state().await
}

async fn enqueue_test_task<K: TaskKind<Payload = Value>>(
    state: &PrimaryAppState,
    display_name: &str,
    payload: Value,
) -> i64 {
    let view = transaction::with_transaction(state.writer_db(), async |txn| {
        let enqueued = state
            .task_queue()
            .enqueue_in(txn, NewTask::<K>::new(display_name, payload))
            .await?;
        let view = match enqueued {
            Enqueued::Created(view) | Enqueued::Deduplicated(view) => view,
        };
        Ok::<_, AsterError>(view)
    })
    .await
    .expect("task fixture should enqueue");
    view.id()
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy bulk query update (`sea_orm::sea_query::Query::update`) predates the AsterForge KeyOrdered adoption; migrate in the owning flow"
)]
async fn update_task(
    state: &PrimaryAppState,
    task_id: i64,
    values: impl FnOnce(&mut sea_orm::sea_query::UpdateStatement),
) {
    let mut query = Query::update();
    query.table(Alias::new("aster_forge_tasks"));
    values(&mut query);
    query.and_where(Expr::col(Alias::new("id")).eq(task_id));
    state
        .writer_db()
        .execute(&query)
        .await
        .expect("task fixture update should succeed");
}

async fn find_task(state: &PrimaryAppState, task_id: i64) -> TaskView {
    state
        .task_queue()
        .find(task_id)
        .await
        .expect("task lookup should succeed")
        .expect("task should exist")
}

fn task_status(view: &TaskView) -> BackgroundTaskStatus {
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

#[test]
fn task_lane_keeps_archive_and_thumbnail_separate() {
    assert_eq!(
        <ArchiveCompressHandler as TaskHandler>::LANE,
        super::super::LANE_ARCHIVE
    );
    assert_eq!(
        <ArchiveExtractHandler as TaskHandler>::LANE,
        super::super::LANE_ARCHIVE
    );
    assert_eq!(
        <ArchivePreviewHandler as TaskHandler>::LANE,
        super::super::LANE_ARCHIVE
    );
    assert_eq!(
        <ThumbnailGenerateHandler as TaskHandler>::LANE,
        super::super::LANE_THUMBNAIL
    );
    assert_eq!(
        <ImagePreviewGenerateHandler as TaskHandler>::LANE,
        super::super::LANE_THUMBNAIL
    );
    assert_eq!(
        <MediaMetadataHandler as TaskHandler>::LANE,
        super::super::LANE_THUMBNAIL
    );
    assert_eq!(
        <OfflineDownloadHandler as TaskHandler>::LANE,
        super::super::LANE_OFFLINE_DOWNLOAD
    );
    assert_eq!(
        <TrashPurgeAllHandler as TaskHandler>::LANE,
        super::super::LANE_FALLBACK
    );
    assert_eq!(
        <FolderTreeMutationHandler as TaskHandler>::LANE,
        super::super::LANE_FALLBACK
    );
    assert_eq!(
        <StoragePolicyTempCleanupHandler as TaskHandler>::LANE,
        super::super::LANE_FALLBACK
    );
    assert_eq!(
        <StoragePolicyMigrationHandler as TaskHandler>::LANE,
        super::super::LANE_STORAGE_MIGRATION
    );
    assert_eq!(
        <StoragePolicyForcedPurgeHandler as TaskHandler>::LANE,
        super::super::LANE_STORAGE_MIGRATION
    );
    assert_eq!(
        <BlobMaintenanceHandler as TaskHandler>::LANE,
        super::super::LANE_FALLBACK
    );
}

#[test]
fn thumbnail_retry_only_keeps_transient_storage_errors() {
    let transient = AsterError::from(storage_driver_error(
        StorageErrorKind::Transient,
        "remote timeout",
    ));
    let misconfigured = AsterError::from(storage_driver_error(
        StorageErrorKind::Misconfigured,
        "missing bucket",
    ));

    for policy in [
        ThumbnailRetryPolicy::retry_class(&transient),
        MediaMetadataRetryPolicy::retry_class(&transient),
    ] {
        assert!(policy.should_auto_retry());
    }
    for policy in [
        ThumbnailRetryPolicy::retry_class(&misconfigured),
        MediaMetadataRetryPolicy::retry_class(&misconfigured),
    ] {
        assert!(!policy.can_manual_retry());
        assert!(!policy.should_auto_retry());
    }
    assert!(matches!(
        ThumbnailRetryPolicy::retry_class(&misconfigured),
        TaskRetryClass::Never
    ));
}

#[test]
fn archive_validation_errors_are_not_retryable() {
    let error = AsterError::validation_error("archive entry compression ratio exceeds limit");
    let retry_class = ArchiveExtractRetryPolicy::retry_class(&error);

    assert!(!retry_class.should_auto_retry());
    assert!(!retry_class.can_manual_retry());
}

#[test]
fn archive_transient_storage_errors_are_auto_retryable() {
    let error = AsterError::from(storage_driver_error(
        StorageErrorKind::Transient,
        "remote timeout",
    ));
    let retry_class = ArchiveCompressRetryPolicy::retry_class(&error);

    assert!(retry_class.should_auto_retry());
    assert!(retry_class.can_manual_retry());
}

#[test]
fn forge_task_stops_map_to_drive_error_codes() {
    for (stop, expected) in [
        (TaskStop::LeaseLost, ApiErrorCode::TaskLeaseLost),
        (TaskStop::Unconfirmed, ApiErrorCode::TaskLeaseLost),
        (
            TaskStop::RenewalTimedOut,
            ApiErrorCode::TaskLeaseRenewalTimedOut,
        ),
        (
            TaskStop::CancellationRequested,
            ApiErrorCode::TaskCancellationRequested,
        ),
        (
            TaskStop::Shutdown,
            ApiErrorCode::TaskWorkerShutdownRequested,
        ),
        (TaskStop::InvalidState, ApiErrorCode::InternalServerError),
    ] {
        let error = AsterError::from(stop);
        assert_eq!(error.api_error_code_override(), Some(expected));
    }
    assert!(crate::services::task::is_task_lease_lost(
        &AsterError::from(TaskStop::LeaseLost)
    ));
    assert!(crate::services::task::is_task_lease_renewal_timed_out(
        &AsterError::from(TaskStop::RenewalTimedOut)
    ));
    assert!(crate::services::task::is_task_worker_shutdown_requested(
        &AsterError::from(TaskStop::Shutdown)
    ));
    assert!(crate::services::task::is_task_cancellation_requested(
        &AsterError::from(TaskStop::CancellationRequested)
    ));
}

#[tokio::test]
async fn drain_marks_undecodable_payload_task_failed_without_auto_retry() {
    let state = build_dispatch_test_state().await;
    let task_id =
        enqueue_test_task::<ArchiveCompressTestKind>(&state, "invalid payload", Value::Null).await;

    let stats = super::maintenance::drain(&state)
        .await
        .expect("drain should succeed");
    assert_eq!(stats.claimed, 1);
    assert_eq!(stats.failed, 1);
    assert_eq!(stats.retried, 0);
    assert_eq!(stats.succeeded, 0);

    let stored = find_task(&state, task_id).await;
    assert_eq!(task_status(&stored), BackgroundTaskStatus::Failed);
    assert_eq!(stored.lifecycle().attempts, 1);
    assert_eq!(stored.failure_retry(), Some(TaskFailureRetry::Never));
    assert!(stored.error().is_some());
    assert!(stored.lifecycle().phase.lease_expires_at().is_none());
}

#[tokio::test]
async fn drain_acknowledges_requested_cancellation_without_running_handler() {
    let state = build_dispatch_test_state().await;
    let task_id = enqueue_test_task::<ArchiveCompressTestKind>(
        &state,
        "invalid payload canceled",
        Value::Null,
    )
    .await;
    let outcome = transaction::with_transaction(state.writer_db(), async |txn| {
        state.task_queue().cancel_in(txn, task_id).await
    })
    .await
    .expect("cancel request should commit");
    assert!(matches!(
        outcome,
        aster_forge_tasks::CancelOutcome::Requested(_)
    ));

    let stats = super::maintenance::drain(&state)
        .await
        .expect("drain should succeed");
    assert_eq!(stats.canceled, 1);
    assert_eq!(stats.failed, 0);
    assert_eq!(stats.retried, 0);

    let stored = find_task(&state, task_id).await;
    assert_eq!(task_status(&stored), BackgroundTaskStatus::Canceled);
    assert_eq!(stored.lifecycle().attempts, 0);
    assert_eq!(stored.lifecycle().token.get(), 1);
    assert!(stored.lifecycle().phase.lease_expires_at().is_none());
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn reclaiming_a_canceling_task_acknowledges_without_running_its_invalid_payload() {
    let state = build_dispatch_test_state().await;
    let task_id = enqueue_test_task::<ArchiveCompressTestKind>(
        &state,
        "canceling invalid payload",
        Value::Null,
    )
    .await;
    let expired = Utc::now() - chrono::Duration::seconds(1);
    update_task(&state, task_id, |query| {
        query
            .value(Alias::new("status"), "canceling")
            .value(Alias::new("processing_token"), 0_i64)
            .value(Alias::new("processing_started_at"), expired)
            .value(Alias::new("lease_expires_at"), expired)
            .value(Alias::new("updated_at"), Utc::now());
    })
    .await;

    let stats = super::maintenance::drain(&state)
        .await
        .expect("drain should succeed");
    assert_eq!(stats.canceled, 1);
    assert_eq!(stats.failed, 0);
    assert_eq!(stats.retried, 0);

    let finished = find_task(&state, task_id).await;
    assert_eq!(task_status(&finished), BackgroundTaskStatus::Canceled);
    assert_eq!(finished.lifecycle().attempts, 0);
    assert_eq!(finished.lifecycle().token.get(), 1);
    assert!(finished.lifecycle().phase.lease_expires_at().is_none());
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn cluster_quota_blocks_claims_until_the_runtime_limit_allows_them() {
    let state = build_dispatch_test_state().await;
    crate::db::repository::config_repo::upsert_with_actor(
        &state.system_config,
        "task_thumbnail_cluster_concurrency",
        "1",
        None,
    )
    .await
    .expect("cluster quota should update");
    state
        .runtime_config
        .reload(&state.system_config)
        .await
        .expect("runtime config should reload");

    let now = Utc::now();
    let occupied =
        enqueue_test_task::<ThumbnailGenerateTestKind>(&state, "occupied thumbnail", Value::Null)
            .await;
    update_task(&state, occupied, |query| {
        query
            .value(Alias::new("status"), "processing")
            .value(Alias::new("processing_token"), 1_i64)
            .value(Alias::new("started_at"), now)
            .value(Alias::new("processing_started_at"), now)
            .value(Alias::new("last_heartbeat_at"), now)
            .value(
                Alias::new("lease_expires_at"),
                now + chrono::Duration::seconds(60),
            )
            .value(Alias::new("updated_at"), now);
    })
    .await;
    let pending = enqueue_test_task::<ThumbnailGenerateTestKind>(
        &state,
        "quota-blocked thumbnail",
        Value::Null,
    )
    .await;

    let blocked = super::maintenance::drain(&state)
        .await
        .expect("blocked drain should succeed");
    assert_eq!(blocked.claimed, 0, "{blocked:?}");
    assert_eq!(
        task_status(&find_task(&state, pending).await),
        BackgroundTaskStatus::Pending
    );

    crate::db::repository::config_repo::upsert_with_actor(
        &state.system_config,
        "task_thumbnail_cluster_concurrency",
        "2",
        None,
    )
    .await
    .expect("cluster quota should update");
    state
        .runtime_config
        .reload(&state.system_config)
        .await
        .expect("runtime config should reload");
    let allowed = super::maintenance::drain(&state)
        .await
        .expect("allowed drain should succeed");
    assert_eq!(allowed.claimed, 1, "{allowed:?}");
    assert_eq!(allowed.failed, 1, "{allowed:?}");
    assert_eq!(
        task_status(&find_task(&state, pending).await),
        BackgroundTaskStatus::Failed
    );
    assert_eq!(
        task_status(&find_task(&state, occupied).await),
        BackgroundTaskStatus::Processing
    );
}

struct TreeFixture {
    user_id: i64,
    root_id: i64,
    movable_id: i64,
    movable_file_a_id: i64,
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn seed_folder_tree_fixture(state: &PrimaryAppState, child_count: usize) -> TreeFixture {
    let now = Utc::now();
    let user = user::ActiveModel {
        id: Set(1),
        username: Set("folder-tree-dispatch-user".to_string()),
        email: Set("folder-tree-dispatch@example.com".to_string()),
        password_hash: Set("not-used".to_string()),
        role: Set(UserRole::User),
        status: Set(UserStatus::Active),
        session_version: Set(0),
        email_verified_at: Set(Some(now)),
        storage_used: Set(0),
        storage_quota: Set(0),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(state.writer_db())
    .await
    .expect("folder-tree dispatch user should insert");
    let root = folder::ActiveModel {
        name: Set("folder-tree-root".to_string()),
        parent_id: Set(None),
        team_id: Set(None),
        owner_user_id: Set(Some(user.id)),
        created_by_user_id: Set(Some(user.id)),
        created_by_username: Set(user.username.clone()),
        created_at: Set(now),
        updated_at: Set(now),
        deleted_at: Set(None),
        ..Default::default()
    }
    .insert(state.writer_db())
    .await
    .expect("folder-tree root should insert");
    let movable = folder::ActiveModel {
        name: Set("movable-folder".to_string()),
        parent_id: Set(None),
        team_id: Set(None),
        owner_user_id: Set(Some(user.id)),
        created_by_user_id: Set(Some(user.id)),
        created_by_username: Set(user.username.clone()),
        created_at: Set(now),
        updated_at: Set(now),
        deleted_at: Set(None),
        ..Default::default()
    }
    .insert(state.writer_db())
    .await
    .expect("movable folder should insert");
    let mut policy = crate::storage::connectors::test_support::local_policy(
        std::env::temp_dir()
            .join("folder-tree-dispatch-uploads")
            .to_string_lossy()
            .into_owned(),
    );
    policy.name = "Folder Tree Dispatch Policy".to_string();
    policy.is_default = true;
    let policy = crate::storage::connectors::test_support::insertable_policy(policy)
        .insert(state.writer_db())
        .await
        .expect("folder-tree dispatch policy should insert");
    let blob = file_blob::ActiveModel {
        hash: Set("folder-tree-dispatch-blob".to_string()),
        size: Set(0),
        policy_id: Set(policy.id),
        storage_path: Set(Some("folder-tree-dispatch-blob".to_string())),
        ref_count: Set(2),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(state.writer_db())
    .await
    .expect("folder-tree dispatch blob should insert");
    let movable_files = ["movable-file-a.txt", "movable-file-b.txt"]
        .into_iter()
        .map(|name| file::ActiveModel {
            name: Set(name.to_string()),
            folder_id: Set(None),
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
        })
        .collect::<Vec<_>>();
    file_repo::create_many(state.writer_db(), movable_files)
        .await
        .expect("movable files should insert");
    let movable_file_a =
        file_repo::find_by_name_in_folder(state.writer_db(), user.id, None, "movable-file-a.txt")
            .await
            .expect("movable file lookup should succeed")
            .expect("movable file should exist");
    for batch_start in (0..child_count).step_by(400) {
        let batch_end = (batch_start + 400).min(child_count);
        let models = (batch_start..batch_end)
            .map(|index| folder::ActiveModel {
                name: Set(format!("child-{index:05}")),
                parent_id: Set(Some(root.id)),
                team_id: Set(None),
                owner_user_id: Set(Some(user.id)),
                created_by_user_id: Set(Some(user.id)),
                created_by_username: Set(user.username.clone()),
                created_at: Set(now),
                updated_at: Set(now),
                deleted_at: Set(None),
                ..Default::default()
            })
            .collect();
        folder_repo::create_many(state.writer_db(), models)
            .await
            .expect("folder-tree children should insert");
    }
    TreeFixture {
        user_id: user.id,
        root_id: root.id,
        movable_id: movable.id,
        movable_file_a_id: movable_file_a.id,
    }
}

#[tokio::test]
async fn folder_tree_task_blocks_membership_changes_and_cleans_up() {
    let state = build_dispatch_test_state().await;
    let fixture = seed_folder_tree_fixture(&state, 2_000).await;
    let scope = WorkspaceStorageScope::Personal {
        user_id: fixture.user_id,
    };
    let invalid_restore =
        crate::services::task::folder_tree::create_folder_tree_mutation_task_in_scope(
            &state,
            scope,
            fixture.root_id,
            FolderTreeMutationOperation::Restore,
        )
        .await
        .expect_err("an active folder must not create a restore task");
    assert!(matches!(invalid_restore, AsterError::RecordNotFound(_)));

    let task = crate::services::task::folder_tree::create_folder_tree_mutation_task_in_scope(
        &state,
        scope,
        fixture.root_id,
        FolderTreeMutationOperation::Delete,
    )
    .await
    .expect("folder-tree delete task should be created");
    let task_id = task.id;
    folder_tree_operation_repo::stage_ids(
        state.writer_db(),
        task_id,
        EntityType::Folder,
        &[fixture.root_id, fixture.root_id],
    )
    .await
    .expect("duplicate staging IDs should insert idempotently");
    assert_eq!(
        folder_tree_operation_repo::count(state.writer_db(), task_id)
            .await
            .unwrap(),
        1
    );
    folder_tree_operation_repo::clear(state.writer_db(), task_id)
        .await
        .unwrap();

    let runner_state = state.clone();
    let runner = tokio::spawn(async move { super::maintenance::drain(&runner_state).await });
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let staged = folder_tree_operation_repo::count(state.writer_db(), task_id)
                .await
                .expect("staged member count should load");
            let locks = lock_repo::find_all_by_entity(
                state.writer_db(),
                EntityType::Folder,
                fixture.root_id,
            )
            .await
            .expect("folder-tree operation lock should load");
            if staged > 0 && !locks.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("folder-tree task should begin staging while holding its operation lock");

    let create_error = crate::services::files::folder::create(
        &state,
        fixture.user_id,
        "concurrent-child",
        Some(fixture.root_id),
    )
    .await
    .expect_err("operation lock should block inserting a child into the tree");
    assert!(matches!(create_error, AsterError::ResourceLocked(_)));
    let move_error = crate::services::files::folder::move_folder(
        &state,
        fixture.movable_id,
        fixture.user_id,
        Some(fixture.root_id),
    )
    .await
    .expect_err("operation lock should block moving a folder into the tree");
    assert!(matches!(move_error, AsterError::ResourceLocked(_)));
    let file_move_error = crate::services::files::file::move_file(
        &state,
        fixture.movable_file_a_id,
        fixture.user_id,
        Some(fixture.root_id),
    )
    .await
    .expect_err("operation lock should block moving a file into the tree");
    assert!(matches!(file_move_error, AsterError::ResourceLocked(_)));

    let stats = tokio::time::timeout(Duration::from_secs(20), runner)
        .await
        .expect("folder-tree task should finish")
        .expect("folder-tree task should not panic")
        .expect("folder-tree drain should succeed");
    assert_eq!(stats.failed, 0, "{stats:?}");
    assert_eq!(stats.succeeded, 1, "{stats:?}");
    let stored = find_task(&state, task_id).await;
    assert_eq!(task_status(&stored), BackgroundTaskStatus::Succeeded);
    let result = stored
        .output::<FolderTreeMutationHandler>()
        .expect("folder-tree result should decode")
        .expect("folder-tree task should store its result");
    assert!(result.folder_count > 0);
    assert_eq!(
        folder_tree_operation_repo::count(state.writer_db(), task_id)
            .await
            .unwrap(),
        0
    );
    assert!(
        lock_repo::find_all_by_entity(state.writer_db(), EntityType::Folder, fixture.root_id,)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        folder_repo::find_by_id(state.writer_db(), fixture.root_id)
            .await
            .unwrap()
            .deleted_at
            .is_some()
    );
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy unprepared SQL (`sea_orm::ConnectionTrait::execute_unprepared`) predates the Forge database helper adoption; migrate in the owning flow"
)]
async fn folder_tree_cancellation_cleans_staging_and_locks() {
    use sea_orm::{ConnectionTrait, DbBackend};
    let state = build_dispatch_test_state().await;
    let fixture = seed_folder_tree_fixture(&state, 4).await;
    let scope = WorkspaceStorageScope::Personal {
        user_id: fixture.user_id,
    };
    let task = crate::services::task::folder_tree::create_folder_tree_mutation_task_in_scope(
        &state,
        scope,
        fixture.root_id,
        FolderTreeMutationOperation::Delete,
    )
    .await
    .expect("folder-tree delete task should be created");
    let task_id = task.id;
    let trigger = match state.writer_db().get_database_backend() {
        DbBackend::Sqlite => format!(
            "CREATE TRIGGER cancel_folder_tree_staging AFTER INSERT ON folder_tree_operation_members WHEN NEW.task_id = {task_id} BEGIN UPDATE aster_forge_tasks SET status = 'canceling' WHERE id = {task_id}; END"
        ),
        DbBackend::Postgres => format!(
            "CREATE FUNCTION cancel_folder_tree_staging() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.task_id = {task_id} THEN UPDATE aster_forge_tasks SET status = 'canceling' WHERE id = {task_id}; END IF; RETURN NEW; END $$; CREATE TRIGGER cancel_folder_tree_staging AFTER INSERT ON folder_tree_operation_members FOR EACH ROW EXECUTE FUNCTION cancel_folder_tree_staging();"
        ),
        DbBackend::MySql => format!(
            "CREATE TRIGGER cancel_folder_tree_staging AFTER INSERT ON folder_tree_operation_members FOR EACH ROW BEGIN IF NEW.task_id = {task_id} THEN UPDATE aster_forge_tasks SET status = 'canceling' WHERE id = {task_id}; END IF; END"
        ),
        _ => panic!("unsupported test database backend"),
    };
    state
        .writer_db()
        .execute_unprepared(&trigger)
        .await
        .unwrap();
    let stats = super::maintenance::drain(&state)
        .await
        .expect("drain should succeed");
    state
        .writer_db()
        .execute_unprepared(if state.writer_db().get_database_backend() == DbBackend::Postgres {
            "DROP TRIGGER cancel_folder_tree_staging ON folder_tree_operation_members; DROP FUNCTION cancel_folder_tree_staging();"
        } else {
            "DROP TRIGGER cancel_folder_tree_staging"
        })
        .await
        .unwrap();
    assert_eq!(stats.canceled, 1);
    assert_eq!(
        task_status(&find_task(&state, task_id).await),
        BackgroundTaskStatus::Canceled
    );
    assert_eq!(
        folder_tree_operation_repo::count(state.writer_db(), task_id)
            .await
            .unwrap(),
        0
    );
    assert!(
        lock_repo::find_all_by_entity(state.writer_db(), EntityType::Folder, fixture.root_id,)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        folder_repo::find_by_id(state.writer_db(), fixture.root_id)
            .await
            .unwrap()
            .deleted_at
            .is_none()
    );
}
