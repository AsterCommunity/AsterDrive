//! Maintenance and test drivers for the product's Forge task consumers.

use chrono::Utc;

use crate::config::operations;
use crate::errors::{AsterError, Result};
use crate::runtime::{SharedRuntimeState, TaskRuntimeState};
use aster_forge_tasks::TaskStatus;

/// Removes expired background task artifact directories from every configured
/// temp root and returns how many directories were cleaned. Task records stay
/// in Forge's table until the queue's retention upkeep purges them.
pub async fn cleanup_expired(state: &impl TaskRuntimeState) -> Result<u64> {
    let mut cleaned = cleanup_expired_in_root(state, &state.config().server.temp_dir).await?;
    if let Some(temp_root) = operations::offline_download_temp_dir(state.runtime_config())
        && temp_root != state.config().server.temp_dir
    {
        cleaned += cleanup_expired_in_root(state, &temp_root).await?;
    }
    Ok(cleaned)
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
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
        return super::super::DEFAULT_TASK_RETENTION_HOURS;
    };
    match raw.parse::<i64>() {
        Ok(hours) if hours > 0 => hours,
        _ => {
            tracing::warn!(
                "invalid task_retention_hours value '{}', using default",
                raw
            );
            super::super::DEFAULT_TASK_RETENTION_HOURS
        }
    }
}

/// Counts what every executed task did while forwarding metrics to the
/// runtime's queue metrics recorder.
#[cfg(any(test, feature = "test-support"))]
struct DrainMetrics {
    inner: aster_forge_metrics::TaskQueueMetrics,
    stats: std::sync::Mutex<aster_forge_tasks::DispatchStats>,
}

#[cfg(any(test, feature = "test-support"))]
impl DrainMetrics {
    fn new(state: &crate::runtime::PrimaryAppState) -> Self {
        Self {
            inner: aster_forge_metrics::TaskQueueMetrics::new(state.metrics().forge_recorder()),
            stats: std::sync::Mutex::new(aster_forge_tasks::DispatchStats::default()),
        }
    }

    fn stats(&self) -> aster_forge_tasks::DispatchStats {
        *self
            .stats
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[cfg(any(test, feature = "test-support"))]
impl aster_forge_tasks::TaskMetricsRecorder for DrainMetrics {
    fn record(&self, metric: aster_forge_tasks::TaskMetric) {
        if let aster_forge_tasks::TaskMetric::Transition { status, .. } = metric {
            let mut stats = self
                .stats
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            stats.claimed = stats.claimed.saturating_add(1);
            match status {
                "succeeded" => stats.succeeded = stats.succeeded.saturating_add(1),
                "failed" | "set_aside" => stats.failed = stats.failed.saturating_add(1),
                "retry" | "finish_failed" => stats.retried = stats.retried.saturating_add(1),
                "canceled" => stats.canceled = stats.canceled.saturating_add(1),
                _ => {}
            }
        }
        aster_forge_tasks::TaskMetricsRecorder::record(&self.inner, metric);
    }
}

/// Runs every due task of the product's queue to its end on the real consumers
/// and reports what each execution did.
///
/// Used by tests and shutdown paths that need all due work finished without
/// waiting for the consumer pollers.
#[cfg(any(test, feature = "test-support"))]
pub async fn drain(
    state: &crate::runtime::PrimaryAppState,
) -> Result<aster_forge_tasks::DispatchStats> {
    let metrics = std::sync::Arc::new(DrainMetrics::new(state));
    let recorder: std::sync::Arc<dyn aster_forge_tasks::TaskMetricsRecorder> = metrics.clone();
    super::super::queue::task_consumers_with_metrics(state, recorder)
        .run_due()
        .await
        .map_err(|error| AsterError::internal_error(error.to_string()))?;
    Ok(metrics.stats())
}

/// Runs the due tasks through the product's consumers and reports what each
/// execution did. Forge's `run_due` drains every due task in one call, so this
/// is the queue-era replacement for the legacy per-lane dispatcher pass.
#[cfg(any(test, feature = "test-support"))]
pub async fn dispatch_due(
    state: &crate::runtime::PrimaryAppState,
) -> Result<aster_forge_tasks::DispatchStats> {
    drain(state).await
}
