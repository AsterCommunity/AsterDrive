//! Background task spec registry.
//!
//! 这个文件只做一件事：把 `BackgroundTaskKind` 映射到对应的 typed spec，
//! 然后把所有需要跨层复用的行为统一从 spec 往外转发。
//!
//! 也就是说，dispatch、presentation、payload/result 解码、初始 steps、lane、
//! max attempts 和 retry class 都不应该在上层各自重复写一份 kind match。
//! 如果要给后台任务增加一种新 kind，先改 `spec.rs`，再在这里注册即可。

use crate::config::RuntimeConfig;
use crate::errors::{AsterError, Result};
use crate::runtime::PrimaryAppState;
use aster_drive_model::entities::background_task;
use aster_drive_model::types::{BackgroundTaskKind, BackgroundTaskStatus};
use aster_forge_tasks::TaskExecutionContext;
use aster_forge_tasks::{TaskRetryClass, TaskStepInfo, initial_task_steps_from_specs};

use super::dispatch::TaskLane;
use super::presentation::TaskPresentationContext;
use super::spec::{
    ArchiveCompressTask, ArchiveExtractTask, ArchivePreviewGenerateTask, BlobMaintenanceTask,
    ErasedBackgroundTaskSpec, FolderTreeMutationTask, ImagePreviewGenerateTask,
    MediaMetadataExtractTask, OfflineDownloadTask, StoragePolicyForcedPurgeTask,
    StoragePolicyMigrationTask, StoragePolicyTempCleanupTask, SystemRuntimeTask, TaskProcessFuture,
    ThumbnailGenerateTask, TrashPurgeAllTask,
};
use super::types::{TaskPayload, TaskPresentation, TaskResult};

aster_forge_tasks::task_registry! {
    pub(super) mod registered {
        state: crate::runtime::PrimaryAppState;
        task: aster_drive_model::entities::background_task::Model;
        config: crate::config::RuntimeConfig;
        context: aster_forge_tasks::TaskExecutionContext;
        error: crate::errors::AsterError;
        kind: aster_drive_model::types::BackgroundTaskKind;
        lane: crate::services::task::dispatch::TaskLane;
        payload: crate::services::task::types::TaskPayload;
        result: crate::services::task::types::TaskResult;
        specs {
            ARCHIVE_COMPRESS: super::ArchiveCompressTask => aster_drive_model::types::BackgroundTaskKind::ArchiveCompress,
            ARCHIVE_EXTRACT: super::ArchiveExtractTask => aster_drive_model::types::BackgroundTaskKind::ArchiveExtract,
            ARCHIVE_PREVIEW_GENERATE: super::ArchivePreviewGenerateTask => aster_drive_model::types::BackgroundTaskKind::ArchivePreviewGenerate,
            THUMBNAIL_GENERATE: super::ThumbnailGenerateTask => aster_drive_model::types::BackgroundTaskKind::ThumbnailGenerate,
            IMAGE_PREVIEW_GENERATE: super::ImagePreviewGenerateTask => aster_drive_model::types::BackgroundTaskKind::ImagePreviewGenerate,
            MEDIA_METADATA_EXTRACT: super::MediaMetadataExtractTask => aster_drive_model::types::BackgroundTaskKind::MediaMetadataExtract,
            TRASH_PURGE_ALL: super::TrashPurgeAllTask => aster_drive_model::types::BackgroundTaskKind::TrashPurgeAll,
            FOLDER_TREE_MUTATION: super::FolderTreeMutationTask => aster_drive_model::types::BackgroundTaskKind::FolderTreeMutation,
            STORAGE_POLICY_TEMP_CLEANUP: super::StoragePolicyTempCleanupTask => aster_drive_model::types::BackgroundTaskKind::StoragePolicyTempCleanup,
            STORAGE_POLICY_MIGRATION: super::StoragePolicyMigrationTask => aster_drive_model::types::BackgroundTaskKind::StoragePolicyMigration,
            STORAGE_POLICY_FORCED_PURGE: super::StoragePolicyForcedPurgeTask => aster_drive_model::types::BackgroundTaskKind::StoragePolicyForcedPurge,
            BLOB_MAINTENANCE: super::BlobMaintenanceTask => aster_drive_model::types::BackgroundTaskKind::BlobMaintenance,
            OFFLINE_DOWNLOAD: super::OfflineDownloadTask => aster_drive_model::types::BackgroundTaskKind::OfflineDownload,
            SYSTEM_RUNTIME: super::SystemRuntimeTask => aster_drive_model::types::BackgroundTaskKind::SystemRuntime,
        }
        lanes {
            crate::services::task::dispatch::TaskLane::Archive => [
                aster_drive_model::types::BackgroundTaskKind::ArchiveCompress,
                aster_drive_model::types::BackgroundTaskKind::ArchiveExtract,
                aster_drive_model::types::BackgroundTaskKind::ArchivePreviewGenerate,
            ],
            crate::services::task::dispatch::TaskLane::Thumbnail => [
                aster_drive_model::types::BackgroundTaskKind::ThumbnailGenerate,
                aster_drive_model::types::BackgroundTaskKind::ImagePreviewGenerate,
                aster_drive_model::types::BackgroundTaskKind::MediaMetadataExtract,
            ],
            crate::services::task::dispatch::TaskLane::OfflineDownload => [
                aster_drive_model::types::BackgroundTaskKind::OfflineDownload,
            ],
            crate::services::task::dispatch::TaskLane::StorageMigration => [
                aster_drive_model::types::BackgroundTaskKind::StoragePolicyMigration,
                aster_drive_model::types::BackgroundTaskKind::StoragePolicyForcedPurge,
            ],
            crate::services::task::dispatch::TaskLane::Fallback => [
                aster_drive_model::types::BackgroundTaskKind::SystemRuntime,
                aster_drive_model::types::BackgroundTaskKind::StoragePolicyTempCleanup,
                aster_drive_model::types::BackgroundTaskKind::TrashPurgeAll,
                aster_drive_model::types::BackgroundTaskKind::FolderTreeMutation,
                aster_drive_model::types::BackgroundTaskKind::BlobMaintenance,
            ],
        }
    }
}

pub(super) fn spec_for_kind(kind: BackgroundTaskKind) -> &'static ErasedBackgroundTaskSpec {
    registered::spec_for_kind(kind)
}

pub(super) fn decode_task_payload(task: &background_task::Model) -> Result<TaskPayload> {
    spec_for_kind(task.kind)
        .decode_payload(task)
        .map_err(AsterError::from)
}

pub(super) fn decode_task_result(task: &background_task::Model) -> Result<Option<TaskResult>> {
    spec_for_kind(task.kind)
        .decode_result(task)
        .map_err(AsterError::from)
}

pub(super) fn build_task_presentation(
    payload: &TaskPayload,
    result: Option<&TaskResult>,
    status: BackgroundTaskStatus,
    context: TaskPresentationContext,
) -> Result<Option<TaskPresentation>> {
    Ok(super::presentation::build_task_presentation(
        payload, result, status, context,
    ))
}

pub(super) fn task_retry_class(kind: BackgroundTaskKind, error: &AsterError) -> TaskRetryClass {
    spec_for_kind(kind).retry_class(error)
}

pub(super) fn process_task<'a>(
    state: &'a PrimaryAppState,
    task: &'a background_task::Model,
    context: TaskExecutionContext,
) -> TaskProcessFuture<'a> {
    spec_for_kind(task.kind).process(state, task, context)
}

pub(super) fn initial_task_steps(
    kind: BackgroundTaskKind,
    clock: &dyn aster_forge_utils::time::Clock,
) -> Vec<TaskStepInfo> {
    initial_task_steps_from_specs(spec_for_kind(kind).step_specs(), clock)
}

pub(super) fn max_attempts(runtime_config: &RuntimeConfig, kind: BackgroundTaskKind) -> i32 {
    spec_for_kind(kind).max_attempts(runtime_config)
}

pub(in crate::services::task) fn task_lane(kind: BackgroundTaskKind) -> TaskLane {
    spec_for_kind(kind).lane()
}

pub(in crate::services::task) fn task_lane_kinds(lane: TaskLane) -> &'static [BackgroundTaskKind] {
    registered::task_lane_kinds(lane)
}

#[cfg(test)]
mod tests {
    use super::*;
    use aster_drive_model::types::{StoredTaskPayload, StoredTaskResult};
    use aster_forge_utils::time::{Clock as _, SystemClock};
    use chrono::{Duration, Utc};

    #[test]
    fn registry_covers_every_background_task_kind() {
        for kind in [
            BackgroundTaskKind::ArchiveCompress,
            BackgroundTaskKind::ArchiveExtract,
            BackgroundTaskKind::ArchivePreviewGenerate,
            BackgroundTaskKind::ThumbnailGenerate,
            BackgroundTaskKind::ImagePreviewGenerate,
            BackgroundTaskKind::MediaMetadataExtract,
            BackgroundTaskKind::TrashPurgeAll,
            BackgroundTaskKind::FolderTreeMutation,
            BackgroundTaskKind::StoragePolicyTempCleanup,
            BackgroundTaskKind::StoragePolicyMigration,
            BackgroundTaskKind::StoragePolicyForcedPurge,
            BackgroundTaskKind::BlobMaintenance,
            BackgroundTaskKind::OfflineDownload,
            BackgroundTaskKind::SystemRuntime,
        ] {
            let _ = spec_for_kind(kind);
        }
    }

    #[test]
    fn task_lane_mapping_is_bidirectionally_consistent() {
        let kinds = [
            BackgroundTaskKind::ArchiveCompress,
            BackgroundTaskKind::ArchiveExtract,
            BackgroundTaskKind::ArchivePreviewGenerate,
            BackgroundTaskKind::ThumbnailGenerate,
            BackgroundTaskKind::ImagePreviewGenerate,
            BackgroundTaskKind::MediaMetadataExtract,
            BackgroundTaskKind::TrashPurgeAll,
            BackgroundTaskKind::FolderTreeMutation,
            BackgroundTaskKind::StoragePolicyTempCleanup,
            BackgroundTaskKind::StoragePolicyMigration,
            BackgroundTaskKind::StoragePolicyForcedPurge,
            BackgroundTaskKind::BlobMaintenance,
            BackgroundTaskKind::OfflineDownload,
            BackgroundTaskKind::SystemRuntime,
        ];

        for kind in kinds {
            let lane = task_lane(kind);
            assert!(
                task_lane_kinds(lane).contains(&kind),
                "lane {lane:?} does not list task kind {kind:?}"
            );
        }

        for lane in [
            TaskLane::Archive,
            TaskLane::Thumbnail,
            TaskLane::OfflineDownload,
            TaskLane::StorageMigration,
            TaskLane::Fallback,
        ] {
            for &kind in task_lane_kinds(lane) {
                assert_eq!(
                    task_lane(kind),
                    lane,
                    "task kind {kind:?} resolves to a different lane than {lane:?}"
                );
            }
        }
    }

    fn task_model(
        kind: BackgroundTaskKind,
        payload_json: serde_json::Value,
        result_json: Option<serde_json::Value>,
    ) -> background_task::Model {
        let now = SystemClock.now();
        background_task::Model {
            id: 9001,
            kind,
            status: BackgroundTaskStatus::Succeeded,
            creator_user_id: None,
            team_id: None,
            share_id: None,
            display_name: "registry test".to_string(),
            dedupe_key: None,
            payload_json: StoredTaskPayload(payload_json.to_string()),
            result_json: result_json.map(|value| StoredTaskResult(value.to_string())),
            runtime_json: None,
            steps_json: None,
            progress_current: 1,
            progress_total: 1,
            status_text: None,
            attempt_count: 0,
            max_attempts: 1,
            next_run_at: now,
            processing_token: 0,
            processing_started_at: None,
            last_heartbeat_at: None,
            lease_expires_at: None,
            started_at: Some(now - Duration::milliseconds(1)),
            finished_at: Some(now),
            last_error: None,
            failure_can_retry: None,
            expires_at: now + Duration::hours(1),
            created_at: now,
            updated_at: now,
        }
    }

    #[test]
    fn decode_runtime_payload_and_absent_result_through_registry() {
        let task = task_model(
            BackgroundTaskKind::SystemRuntime,
            serde_json::json!({"task_name": "system-health-check"}),
            None,
        );

        let payload = decode_task_payload(&task).expect("runtime payload should decode");
        assert!(matches!(payload, TaskPayload::SystemRuntime(_)));
        let result = decode_task_result(&task).expect("missing result should decode");
        assert!(result.is_none());
    }

    #[test]
    fn decode_runtime_result_rejects_missing_required_duration() {
        let task = task_model(
            BackgroundTaskKind::SystemRuntime,
            serde_json::json!({"task_name": "system-health-check"}),
            Some(serde_json::json!({"summary": "legacy partial result"})),
        );

        let error = decode_task_result(&task).expect_err("duration_ms is required");
        assert!(
            error
                .message()
                .contains("parsing the stored result of a system_runtime task failed"),
            "{error}"
        );
    }

    #[test]
    fn decode_payload_uses_task_kind_not_json_shape_guessing() {
        let task = task_model(
            BackgroundTaskKind::ThumbnailGenerate,
            serde_json::json!({"task_name": "system-health-check"}),
            None,
        );

        let error = decode_task_payload(&task).expect_err("wrong payload shape should fail");
        assert!(
            error
                .message()
                .contains("parsing the stored payload of a thumbnail_generate task failed"),
            "{error}"
        );
    }
}
