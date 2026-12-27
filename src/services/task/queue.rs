//! Drive's task lanes, live lane limits and runtime consumers.

use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;

use aster_forge_metrics::TaskQueueMetrics;
use aster_forge_tasks::{
    BackgroundTaskComponent, LaneLimits, LeaseTtl, PollIntervals, TaskConsumers, TaskLaneName,
    TaskLaneSettings, TaskMetricsRecorder, TaskRunConfig,
};

use crate::config::{RuntimeConfig, operations};
use crate::errors::Result;
use crate::runtime::{PrimaryAppState, SharedRuntimeState, TaskRuntimeState};
use crate::services::task::archive::{
    ArchiveCompressHandler, ArchiveExtractHandler, ArchivePreviewHandler,
};
use crate::services::task::blob_maintenance::BlobMaintenanceHandler;
use crate::services::task::folder_tree::FolderTreeMutationHandler;
use crate::services::task::media_metadata::MediaMetadataHandler;
use crate::services::task::offline_download::OfflineDownloadHandler;
use crate::services::task::storage_migration::StoragePolicyMigrationHandler;
use crate::services::task::storage_policy_cleanup::StoragePolicyTempCleanupHandler;
use crate::services::task::storage_policy_forced_purge::StoragePolicyForcedPurgeHandler;
use crate::services::task::thumbnail::{ImagePreviewGenerateHandler, ThumbnailGenerateHandler};
use crate::services::task::trash::TrashPurgeAllHandler;

use super::{
    LANE_ARCHIVE, LANE_FALLBACK, LANE_OFFLINE_DOWNLOAD, LANE_STORAGE_MIGRATION, LANE_THUMBNAIL,
    steps::StepFailureReporting,
};

/// The lease a queue consumer's claim takes, and how often a running task renews it.
/// The legacy dispatcher treated a task stale after 60 seconds and heartbeated every
/// 10 seconds.
const TASK_LEASE_TTL: LeaseTtl = LeaseTtl::secs::<60>();
const TASK_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);

/// The consumer component's name, matching the runtime's existing task consumer group.
pub(crate) const TASK_CONSUMERS_COMPONENT: &str = "task_consumers";

/// The queue's consumers: every product lane with its kind handlers and the
/// metrics recorder. Tests run them with `TaskConsumers::run_due`; the runtime
/// mounts them through [`task_consumers_component`].
pub(crate) fn task_consumers(state: &PrimaryAppState) -> TaskConsumers {
    task_consumers_with_metrics(
        state,
        Arc::new(TaskQueueMetrics::new(state.metrics().forge_recorder())),
    )
}

/// The queue's consumers with an explicit metrics recorder, so callers such as
/// the test drain can observe each task's transition while the standard
/// recorder still receives every measurement.
pub(crate) fn task_consumers_with_metrics(
    state: &PrimaryAppState,
    metrics: Arc<dyn TaskMetricsRecorder>,
) -> TaskConsumers {
    let run = TaskRunConfig {
        lease_ttl: TASK_LEASE_TTL,
        heartbeat: TASK_HEARTBEAT_INTERVAL,
        temp_root: state.config.server.temp_dir.clone().into(),
        shutdown: state.config.worker.consumer_config(),
    };
    TaskRuntimeState::task_queue(state)
        .consumers(run, LaneSettings(Arc::clone(&state.runtime_config)))
        .lane(LANE_ARCHIVE)
        .lane(LANE_THUMBNAIL)
        .lane(LANE_OFFLINE_DOWNLOAD)
        .lane(LANE_STORAGE_MIGRATION)
        .lane(LANE_FALLBACK)
        .lane(TaskLaneName::MAINTENANCE)
        .handler(StepFailureReporting::new(
            state.clone(),
            ArchiveCompressHandler::new(state.clone()),
        ))
        .handler(StepFailureReporting::new(
            state.clone(),
            ArchiveExtractHandler::new(state.clone()),
        ))
        .handler(StepFailureReporting::new(
            state.clone(),
            ArchivePreviewHandler::new(state.clone()),
        ))
        .handler(StepFailureReporting::new(
            state.clone(),
            ThumbnailGenerateHandler::new(state.clone()),
        ))
        .handler(StepFailureReporting::new(
            state.clone(),
            ImagePreviewGenerateHandler::new(state.clone()),
        ))
        .handler(StepFailureReporting::new(
            state.clone(),
            MediaMetadataHandler::new(state.clone()),
        ))
        .handler(StepFailureReporting::new(
            state.clone(),
            TrashPurgeAllHandler::new(state.clone()),
        ))
        .handler(StepFailureReporting::new(
            state.clone(),
            FolderTreeMutationHandler::new(state.clone()),
        ))
        .handler(StepFailureReporting::new(
            state.clone(),
            StoragePolicyTempCleanupHandler::new(state.clone()),
        ))
        .handler(StepFailureReporting::new(
            state.clone(),
            StoragePolicyMigrationHandler::new(state.clone()),
        ))
        .handler(StepFailureReporting::new(
            state.clone(),
            StoragePolicyForcedPurgeHandler::new(state.clone()),
        ))
        .handler(StepFailureReporting::new(
            state.clone(),
            BlobMaintenanceHandler::new(state.clone()),
        ))
        .handler(StepFailureReporting::new(
            state.clone(),
            OfflineDownloadHandler::new(state.clone()),
        ))
        .handler(state.account_kernel().flows().account_purge())
        .metrics(metrics)
}

/// Builds the runtime component that runs the task consumers. Refuses a wiring
/// mistake (a lane without a handler, a kind added twice, a heartbeat too slow
/// for the lease) so the runtime fails to start.
pub(crate) fn task_consumers_component(state: &PrimaryAppState) -> Result<BackgroundTaskComponent> {
    Ok(task_consumers(state).component(BackgroundTaskComponent::new(TASK_CONSUMERS_COMPONENT))?)
}

/// The lanes' live limits and poll intervals, read from the runtime configuration
/// before each claim: each lane runs at most its local setting in this process
/// and its cluster setting across the cluster.
struct LaneSettings(Arc<RuntimeConfig>);

impl TaskLaneSettings for LaneSettings {
    fn limits(&self, lane: TaskLaneName) -> LaneLimits {
        let runtime = &self.0;
        let local = if lane == LANE_ARCHIVE {
            operations::background_task_archive_max_concurrency(runtime)
        } else if lane == LANE_THUMBNAIL {
            operations::background_task_thumbnail_max_concurrency(runtime)
        } else if lane == LANE_OFFLINE_DOWNLOAD {
            operations::offline_download_max_concurrency(runtime)
        } else if lane == LANE_STORAGE_MIGRATION {
            operations::background_task_storage_migration_max_concurrency(runtime)
        } else {
            operations::background_task_max_concurrency(runtime)
        };
        let cluster_key = if lane == LANE_ARCHIVE {
            crate::config::definitions::TASK_ARCHIVE_CLUSTER_CONCURRENCY_KEY
        } else if lane == LANE_THUMBNAIL {
            crate::config::definitions::TASK_THUMBNAIL_CLUSTER_CONCURRENCY_KEY
        } else if lane == LANE_OFFLINE_DOWNLOAD {
            crate::config::definitions::TASK_OFFLINE_DOWNLOAD_CLUSTER_CONCURRENCY_KEY
        } else if lane == LANE_STORAGE_MIGRATION {
            crate::config::definitions::TASK_STORAGE_MIGRATION_CLUSTER_CONCURRENCY_KEY
        } else {
            crate::config::definitions::TASK_FALLBACK_CLUSTER_CONCURRENCY_KEY
        };
        let cluster = operations::task_cluster_concurrency(runtime, cluster_key)
            .and_then(|limit| u32::try_from(limit).ok())
            .and_then(NonZeroU32::new);
        LaneLimits {
            local: u32::try_from(local).unwrap_or(u32::MAX),
            cluster,
        }
    }

    fn poll(&self) -> PollIntervals {
        let runtime = &self.0;
        PollIntervals {
            interval: Duration::from_secs(operations::background_task_dispatch_interval_secs(
                runtime,
            )),
            idle_max: Duration::from_secs(
                operations::background_task_dispatch_idle_max_interval_secs(runtime),
            ),
        }
    }
}
