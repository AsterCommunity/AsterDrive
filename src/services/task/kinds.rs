//! The mapping between Drive's task kinds, their Forge wire names, and the
//! typed payload/result of each kind's handler.

use aster_drive_model::types::BackgroundTaskKind;
use aster_forge_tasks::{TaskHandler, TaskKind, TaskKindName, TaskView};
use url::Url;

use super::archive::{ArchiveCompressHandler, ArchiveExtractHandler, ArchivePreviewHandler};
use super::blob_maintenance::BlobMaintenanceHandler;
use super::folder_tree::FolderTreeMutationHandler;
use super::media_metadata::MediaMetadataHandler;
use super::offline_download::{
    OfflineDownloadHandler, OfflineDownloadRuntimeState, redact_url_for_display,
};
use super::presentation::TaskPresentationContext;
use super::storage_migration::StoragePolicyMigrationHandler;
use super::storage_policy_cleanup::StoragePolicyTempCleanupHandler;
use super::storage_policy_forced_purge::StoragePolicyForcedPurgeHandler;
use super::thumbnail::{ImagePreviewGenerateHandler, ThumbnailGenerateHandler};
use super::trash::TrashPurgeAllHandler;
use super::types::{
    OfflineDownloadTaskPayload, OfflineDownloadTaskPayloadInfo, TaskPayload, TaskResult,
};

/// The Forge wire name of `kind`, or `None` for the retired `system_runtime`
/// kind (skipped by the legacy import and never queued).
pub(super) fn kind_name(kind: BackgroundTaskKind) -> Option<TaskKindName> {
    Some(match kind {
        BackgroundTaskKind::ArchiveCompress => ArchiveCompressHandler::KIND,
        BackgroundTaskKind::ArchiveExtract => ArchiveExtractHandler::KIND,
        BackgroundTaskKind::ArchivePreviewGenerate => ArchivePreviewHandler::KIND,
        BackgroundTaskKind::ThumbnailGenerate => ThumbnailGenerateHandler::KIND,
        BackgroundTaskKind::ImagePreviewGenerate => ImagePreviewGenerateHandler::KIND,
        BackgroundTaskKind::MediaMetadataExtract => MediaMetadataHandler::KIND,
        BackgroundTaskKind::TrashPurgeAll => TrashPurgeAllHandler::KIND,
        BackgroundTaskKind::FolderTreeMutation => FolderTreeMutationHandler::KIND,
        BackgroundTaskKind::StoragePolicyTempCleanup => StoragePolicyTempCleanupHandler::KIND,
        BackgroundTaskKind::StoragePolicyMigration => StoragePolicyMigrationHandler::KIND,
        BackgroundTaskKind::StoragePolicyForcedPurge => StoragePolicyForcedPurgeHandler::KIND,
        BackgroundTaskKind::BlobMaintenance => BlobMaintenanceHandler::KIND,
        BackgroundTaskKind::OfflineDownload => OfflineDownloadHandler::KIND,
        BackgroundTaskKind::SystemRuntime => return None,
    })
}

/// The Drive kind stored under the Forge wire name `wire`, when Drive runs it.
pub(super) fn kind_from_wire(wire: &str) -> Option<BackgroundTaskKind> {
    BackgroundTaskKind::ALL
        .into_iter()
        .find(|kind| kind_name(*kind).is_some_and(|name| name.as_str() == wire))
}

/// A stored task decoded as its kind's typed payload and result.
pub(super) struct DecodedTask {
    pub(super) kind: BackgroundTaskKind,
    pub(super) payload: TaskPayload,
    pub(super) result: Option<TaskResult>,
    pub(super) max_attempts: i32,
    pub(super) presentation_context: TaskPresentationContext,
}

/// Decodes `view` as its kind's typed payload and result; `None` when the kind
/// is unknown or any stored value does not decode.
pub(super) fn decode(view: &TaskView) -> Option<DecodedTask> {
    let kind = kind_from_wire(view.kind())?;
    view.steps().ok()?;
    let context = TaskPresentationContext::default();
    match kind {
        BackgroundTaskKind::ArchiveCompress => decode_kind::<ArchiveCompressHandler>(
            view,
            kind,
            TaskPayload::ArchiveCompress,
            TaskResult::ArchiveCompress,
            context,
        ),
        BackgroundTaskKind::ArchiveExtract => decode_kind::<ArchiveExtractHandler>(
            view,
            kind,
            TaskPayload::ArchiveExtract,
            TaskResult::ArchiveExtract,
            context,
        ),
        BackgroundTaskKind::ArchivePreviewGenerate => decode_kind::<ArchivePreviewHandler>(
            view,
            kind,
            TaskPayload::ArchivePreviewGenerate,
            TaskResult::ArchivePreviewGenerate,
            context,
        ),
        BackgroundTaskKind::ThumbnailGenerate => decode_kind::<ThumbnailGenerateHandler>(
            view,
            kind,
            TaskPayload::ThumbnailGenerate,
            TaskResult::ThumbnailGenerate,
            context,
        ),
        BackgroundTaskKind::ImagePreviewGenerate => decode_kind::<ImagePreviewGenerateHandler>(
            view,
            kind,
            TaskPayload::ImagePreviewGenerate,
            TaskResult::ImagePreviewGenerate,
            context,
        ),
        BackgroundTaskKind::MediaMetadataExtract => decode_kind::<MediaMetadataHandler>(
            view,
            kind,
            TaskPayload::MediaMetadataExtract,
            TaskResult::MediaMetadataExtract,
            context,
        ),
        BackgroundTaskKind::TrashPurgeAll => decode_kind::<TrashPurgeAllHandler>(
            view,
            kind,
            TaskPayload::TrashPurgeAll,
            TaskResult::TrashPurgeAll,
            context,
        ),
        BackgroundTaskKind::FolderTreeMutation => decode_kind::<FolderTreeMutationHandler>(
            view,
            kind,
            TaskPayload::FolderTreeMutation,
            TaskResult::FolderTreeMutation,
            context,
        ),
        BackgroundTaskKind::StoragePolicyTempCleanup => {
            decode_kind::<StoragePolicyTempCleanupHandler>(
                view,
                kind,
                |payload| TaskPayload::StoragePolicyTempCleanup(payload.into()),
                TaskResult::StoragePolicyTempCleanup,
                context,
            )
        }
        BackgroundTaskKind::StoragePolicyMigration => decode_kind::<StoragePolicyMigrationHandler>(
            view,
            kind,
            TaskPayload::StoragePolicyMigration,
            TaskResult::StoragePolicyMigration,
            context,
        ),
        BackgroundTaskKind::StoragePolicyForcedPurge => {
            decode_kind::<StoragePolicyForcedPurgeHandler>(
                view,
                kind,
                TaskPayload::StoragePolicyForcedPurge,
                TaskResult::StoragePolicyForcedPurge,
                context,
            )
        }
        BackgroundTaskKind::BlobMaintenance => decode_kind::<BlobMaintenanceHandler>(
            view,
            kind,
            TaskPayload::BlobMaintenance,
            TaskResult::BlobMaintenance,
            context,
        ),
        BackgroundTaskKind::OfflineDownload => {
            let engine = offline_download_engine(view);
            decode_kind::<OfflineDownloadHandler>(
                view,
                kind,
                offline_payload_info,
                TaskResult::OfflineDownload,
                TaskPresentationContext {
                    selected_offline_download_engine: engine,
                },
            )
        }
        BackgroundTaskKind::SystemRuntime => None,
    }
}

fn decode_kind<H: TaskHandler>(
    view: &TaskView,
    kind: BackgroundTaskKind,
    wrap_payload: impl FnOnce(H::Payload) -> TaskPayload,
    wrap_result: impl FnOnce(H::Output) -> TaskResult,
    presentation_context: TaskPresentationContext,
) -> Option<DecodedTask> {
    let payload = view.payload::<H>().ok()??;
    let result = view.output::<H>().ok()?.map(wrap_result);
    let max_attempts = i32::try_from(H::MAX_ATTEMPTS.get()).unwrap_or(i32::MAX);
    Some(DecodedTask {
        kind,
        payload: wrap_payload(payload),
        result,
        max_attempts,
        presentation_context,
    })
}

fn offline_download_engine(
    view: &TaskView,
) -> Option<crate::config::operations::OfflineDownloadEngine> {
    match view.saved_state::<OfflineDownloadRuntimeState>() {
        Ok(state) => state.and_then(|state| state.engine),
        Err(error) => {
            tracing::warn!(
                task_id = view.id(),
                %error,
                "failed to decode offline download saved state; continuing without engine"
            );
            None
        }
    }
}

fn offline_payload_info(payload: OfflineDownloadTaskPayload) -> TaskPayload {
    let source_display_url = payload.source_display_url.unwrap_or_else(|| {
        Url::parse(&payload.url)
            .map(|url| redact_url_for_display(&url))
            .unwrap_or_else(|_| "external link".to_string())
    });
    TaskPayload::OfflineDownload(OfflineDownloadTaskPayloadInfo {
        filename: payload.filename,
        target_folder_id: payload.target_folder_id,
        expected_sha256: payload.expected_sha256,
        source_display_url,
    })
}
