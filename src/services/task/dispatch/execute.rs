use aster_forge_db::clock::WaitBound;
use aster_forge_db::transaction;
use chrono::Utc;
use tokio_util::sync::CancellationToken;

use super::{TASK_HEARTBEAT_INTERVAL, TASK_LEASE_TTL, task_expiration_from, truncate_error};
use crate::db::repository::background_task_repo;
use crate::errors::{AsterError, Result};
use crate::runtime::{PrimaryAppState, SharedRuntimeState, TaskRuntimeState};
use crate::services::task::{
    registry,
    steps::{parse_task_steps_json, serialize_task_steps},
};
use aster_drive_model::entities::background_task;
use aster_drive_model::types::{BackgroundTaskKind, BackgroundTaskStatus};
use aster_forge_tasks::{DispatchStats, TaskLease, mark_active_step_failed};

pub(super) async fn run_claimed_tasks(
    state: &PrimaryAppState,
    claimed_tasks: Vec<(background_task::Model, TaskLease)>,
    shutdown_token: CancellationToken,
) -> Result<DispatchStats> {
    aster_forge_tasks::run_claimed_task_batch_with_store(
        BackgroundTaskExecutionStore::new(state.clone()),
        claimed_tasks,
        |(task, _)| (task.created_at, task.id),
        shutdown_token,
        execution_config()?,
    )
    .await
}

/// Forge's execution config with Drive's retry backoff, a plain function of the attempt count.
pub(super) type TaskExecutionConfig = aster_forge_tasks::ClaimedTaskExecutionConfig<fn(i32) -> i64>;

/// How claimed tasks run: heartbeats every [`TASK_HEARTBEAT_INTERVAL`] on a [`TASK_LEASE_TTL`]
/// lease, with Forge's retry backoff.
///
/// # Errors
///
/// Forge refuses a heartbeat slower than half the lease; both are constants, pinned by a test.
pub(super) fn execution_config() -> Result<TaskExecutionConfig> {
    Ok(aster_forge_tasks::ClaimedTaskExecutionConfig::new(
        TASK_HEARTBEAT_INTERVAL,
        TASK_LEASE_TTL,
        aster_forge_tasks::default_task_retry_delay_secs as fn(i32) -> i64,
    )?)
}

/// The time a fenced single-statement task update writes: no lock precedes it, and the update may
/// wait for row locks of other task transactions (cancellation, folder-tree cleanup), which only
/// makes the written time earlier than the commit.
fn task_update_time(state: &PrimaryAppState) -> Result<chrono::DateTime<Utc>> {
    Ok(state
        .forge_stores
        .clock
        .now_unlocked(WaitBound::RowLocksOf("a background task transaction"))?)
}

#[derive(Clone)]
pub(super) struct BackgroundTaskExecutionStore {
    state: PrimaryAppState,
}

impl BackgroundTaskExecutionStore {
    pub(super) fn new(state: PrimaryAppState) -> Self {
        Self { state }
    }

    /// The task's latest steps with the active one marked failed at `at`; `None` when the task
    /// has no steps or they cannot be read (the failure is still recorded without them).
    async fn failed_steps_json(
        &self,
        task: &background_task::Model,
        display_error: &str,
        at: chrono::DateTime<Utc>,
    ) -> Option<String> {
        let latest = background_task_repo::find_by_id(self.state.writer_db(), task.id)
            .await
            .ok()?;
        let mut steps =
            parse_task_steps_json(latest.steps_json.as_ref().map(|raw| raw.as_ref())).ok()?;
        if steps.is_empty() {
            return None;
        }
        mark_active_step_failed(&mut steps, Some(display_error), at);
        serialize_task_steps(&steps).ok().map(Into::into)
    }
}

#[async_trait::async_trait]
impl aster_forge_tasks::TaskHeartbeatStore for BackgroundTaskExecutionStore {
    type Error = AsterError;

    async fn touch_task_heartbeat(
        &self,
        lease: TaskLease,
        lease_ttl: aster_forge_tasks::LeaseTtl,
    ) -> Result<aster_forge_tasks::TaskHeartbeatOutcome> {
        let now = task_update_time(&self.state)?;
        let renewed = background_task_repo::touch_heartbeat(
            self.state.writer_db(),
            lease.task_id,
            lease.processing_token,
            now,
            lease_ttl.expires_at(now),
        )
        .await?;
        if renewed {
            return Ok(aster_forge_tasks::TaskHeartbeatOutcome::Renewed);
        }
        let row = background_task_repo::find_by_id(self.state.writer_db(), lease.task_id).await?;
        if row.processing_token == lease.processing_token
            && row.status == BackgroundTaskStatus::Canceling
        {
            Ok(aster_forge_tasks::TaskHeartbeatOutcome::CancellationRequested)
        } else {
            Ok(aster_forge_tasks::TaskHeartbeatOutcome::Lost)
        }
    }
}

#[async_trait::async_trait]
impl aster_forge_tasks::ClaimedTaskExecutionStore<background_task::Model, BackgroundTaskKind>
    for BackgroundTaskExecutionStore
{
    async fn confirm_task_succeeded(
        &self,
        _task: &background_task::Model,
        lease: TaskLease,
    ) -> Result<bool> {
        let current =
            background_task_repo::find_by_id(self.state.writer_db(), lease.task_id).await?;
        Ok(current.processing_token == lease.processing_token
            && current.status == BackgroundTaskStatus::Succeeded)
    }

    fn is_cancellation_requested_error(&self, error: &AsterError) -> bool {
        error.api_error_code_override()
            == Some(crate::api::api_error_code::ApiErrorCode::TaskCancellationRequested)
    }

    async fn cancel_task_if_requested(
        &self,
        task: &background_task::Model,
        lease: TaskLease,
    ) -> Result<bool> {
        crate::services::task::cancel::acknowledge(
            self.state.writer_db(),
            task,
            lease,
            task_expiration_from(
                &self.state,
                self.state.forge_stores.clock.now_unlocked(
                    aster_forge_db::clock::WaitBound::RowLocksOf("a background task transaction"),
                )?,
            ),
            self.state.forge_stores.clock.now_unlocked(
                aster_forge_db::clock::WaitBound::RowLocksOf("a background task transaction"),
            )?,
            &self.state.forge_stores.clock,
        )
        .await
    }

    async fn process_task(
        &self,
        task: &background_task::Model,
        context: aster_forge_tasks::TaskExecutionContext,
    ) -> Result<()> {
        struct Observation {
            recorder: aster_forge_metrics::SharedMetricsRecorder,
            kind: &'static str,
            started: std::time::Instant,
            result: &'static str,
        }

        impl Drop for Observation {
            fn drop(&mut self) {
                self.recorder.task_handler_active(self.kind, -1);
                self.recorder.task_handler_finished(
                    self.kind,
                    self.result,
                    self.started.elapsed().as_secs_f64(),
                );
            }
        }

        // 用户委托文件任务在每次执行/自动重试前读取当前资格；系统维护是已接受的
        // 系统工作，不因创建者降权而卡住恢复，但任何手动重启仍单独检查当前管理权限。
        match task.kind {
            BackgroundTaskKind::ArchiveExtract
            | BackgroundTaskKind::ArchiveCompress
            | BackgroundTaskKind::TrashPurgeAll
            | BackgroundTaskKind::FolderTreeMutation
            | BackgroundTaskKind::OfflineDownload => {
                crate::services::workspace::scope::authorize_workspace_on(
                    self.state.writer_db(),
                    crate::services::task::task_scope(task)?,
                    crate::services::workspace::scope::WorkspaceOperation::ReadMetadata,
                    &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
                    &self.state.forge_stores.clock,
                )
                .await?;
            }
            _ => {}
        }
        if !self.state.metrics().enabled() {
            return registry::process_task(&self.state, task, context).await;
        }
        let recorder = self.state.metrics().forge_recorder();
        recorder.task_handler_active(task.kind.as_str(), 1);
        let mut observation = Observation {
            recorder,
            kind: task.kind.as_str(),
            started: std::time::Instant::now(),
            result: "dropped",
        };
        let result = registry::process_task(&self.state, task, context).await;
        observation.result = if result.is_ok() {
            "returned_ok"
        } else {
            "returned_error"
        };
        result
    }

    fn is_lease_lost_error(&self, error: &AsterError) -> bool {
        super::super::is_task_lease_lost(error)
    }

    fn is_lease_renewal_timed_out_error(&self, error: &AsterError) -> bool {
        super::super::is_task_lease_renewal_timed_out(error)
    }

    fn is_worker_shutdown_requested_error(&self, error: &AsterError) -> bool {
        super::super::is_task_worker_shutdown_requested(error)
    }

    fn retry_class(
        &self,
        task: &background_task::Model,
        error: &AsterError,
    ) -> aster_forge_tasks::TaskRetryClass {
        registry::task_retry_class(task.kind, error)
    }

    fn storage_error(&self, error: &AsterError) -> String {
        truncate_error(&crate::errors::encode_task_error_for_storage(error))
    }

    fn display_error(&self, storage_error: &str) -> String {
        crate::errors::task_error_display_message(storage_error).to_string()
    }

    async fn mark_task_failed(
        &self,
        task: &background_task::Model,
        lease: TaskLease,
        failure: aster_forge_tasks::TaskPermanentFailure<'_>,
    ) -> Result<bool> {
        let finished_at = task_update_time(&self.state)?;
        let steps_json = self
            .failed_steps_json(task, failure.display_error, finished_at)
            .await;
        let marked = background_task_repo::mark_failed(
            self.state.writer_db(),
            background_task_repo::TaskFailureUpdate {
                id: task.id,
                processing_token: lease.processing_token,
                attempt_count: failure.attempt_count,
                last_error: failure.storage_error,
                finished_at,
                expires_at: task_expiration_from(&self.state, finished_at),
                steps_json: steps_json.as_deref(),
                failure_can_retry: failure.failure_can_retry,
            },
        )
        .await?;
        if marked
            && let Err(error) = transaction::with_transaction(self.state.writer_db(), async |txn| {
                super::super::folder_tree::cleanup_terminal_operation_on(
                    txn,
                    task,
                    &self.state.forge_stores.clock,
                )
                .await
            })
            .await
        {
            tracing::error!(
                task_id = task.id,
                error_code = error.api_error_code().as_str(),
                "failed to clean terminal folder-tree task state"
            );
        }
        Ok(marked)
    }

    async fn mark_task_retry(
        &self,
        task: &background_task::Model,
        lease: TaskLease,
        retry: aster_forge_tasks::TaskRetryUpdate<'_>,
    ) -> Result<bool> {
        let now = task_update_time(&self.state)?;
        let steps_json = self.failed_steps_json(task, retry.display_error, now).await;
        background_task_repo::mark_retry(
            self.state.writer_db(),
            task.id,
            lease.processing_token,
            retry.attempt_count,
            retry.retry_at(now),
            retry.storage_error,
            steps_json.as_deref(),
            now,
        )
        .await
    }

    async fn release_task_for_shutdown(
        &self,
        task: &background_task::Model,
        lease: TaskLease,
    ) -> Result<bool> {
        background_task_repo::release_processing(
            self.state.writer_db(),
            task.id,
            lease.processing_token,
            self.state.forge_stores.clock.now_unlocked(
                aster_forge_db::clock::WaitBound::RowLocksOf("a background task transaction"),
            )?,
            BackgroundTaskStatus::Retry,
        )
        .await
    }

    fn record_task_transition(&self, task: &background_task::Model, status: &'static str) {
        self.state
            .metrics()
            .record_background_task_transition(task.kind.as_str(), status);
    }

    fn wake_dispatcher(&self) {
        self.state.task_wakeup().notify();
    }
}
