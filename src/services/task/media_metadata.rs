//! 后台任务服务子模块：`media_metadata`。

use std::num::NonZeroU32;

use aster_forge_tasks::{
    NewTask, TaskContext, TaskFailure, TaskHandler, TaskKind, TaskKindName, TaskLaneName,
    TaskProgress, TaskRetryClass, TaskRun, TaskStepSpec, set_task_step_active,
    set_task_step_succeeded,
};

use crate::errors::{AsterError, Result};
use crate::runtime::{PrimaryAppState, TaskRuntimeState};
use crate::services::media::metadata;
use aster_drive_model::entities::{file, file_blob};
use aster_drive_model::types::{MediaMetadataKind, MediaMetadataStatus};
use aster_drive_storage::StorageErrorKind;

use super::retry::TaskRetryPolicy;
use super::steps::{
    TASK_STEP_EXTRACT_METADATA, TASK_STEP_INSPECT_SOURCE, TASK_STEP_PERSIST_METADATA,
    TASK_STEP_WAITING,
};
use super::types::{MediaMetadataExtractTaskPayload, MediaMetadataExtractTaskResult};

pub(super) const MEDIA_METADATA_STEPS: &[TaskStepSpec] = &[
    TaskStepSpec {
        key: TASK_STEP_WAITING,
        title: "Waiting",
    },
    TaskStepSpec {
        key: TASK_STEP_INSPECT_SOURCE,
        title: "Inspect source blob",
    },
    TaskStepSpec {
        key: TASK_STEP_EXTRACT_METADATA,
        title: "Extract metadata",
    },
    TaskStepSpec {
        key: TASK_STEP_PERSIST_METADATA,
        title: "Persist metadata",
    },
];

pub(super) struct MediaMetadataRetryPolicy;

impl TaskRetryPolicy for MediaMetadataRetryPolicy {
    fn retry_class(error: &AsterError) -> TaskRetryClass {
        match error {
            AsterError::DatabaseConnection(_) | AsterError::DatabaseOperation(_) => {
                TaskRetryClass::Auto
            }
            AsterError::StorageDriverError(_) => match error.storage_error_kind() {
                Some(StorageErrorKind::Transient | StorageErrorKind::RateLimited) => {
                    TaskRetryClass::Auto
                }
                _ => TaskRetryClass::Never,
            },
            AsterError::ConfigError(_)
            | AsterError::InternalError(_)
            | AsterError::ValidationError(_)
            | AsterError::RecordNotFound(_)
            | AsterError::RateLimited(_)
            | AsterError::MailNotConfigured(_)
            | AsterError::MailDeliveryFailed(_)
            | AsterError::AuthInvalidCredentials(_)
            | AsterError::AuthTokenExpired(_)
            | AsterError::AuthTokenInvalid(_)
            | AsterError::AuthForbidden(_)
            | AsterError::AuthPendingActivation(_)
            | AsterError::ContactVerificationInvalid(_)
            | AsterError::ContactVerificationExpired(_)
            | AsterError::AuthTokenMissing(_)
            | AsterError::AuthMfaFailed(_)
            | AsterError::AuthRefreshTokenStale(_)
            | AsterError::FileNotFound(_)
            | AsterError::FileTooLarge(_)
            | AsterError::FileTypeNotAllowed(_)
            | AsterError::FileUploadFailed(_)
            | AsterError::PayloadTooLarge(_)
            | AsterError::StoragePolicyNotFound(_)
            | AsterError::StorageQuotaExceeded(_)
            | AsterError::UnsupportedDriver(_)
            | AsterError::FolderNotFound(_)
            | AsterError::ShareNotFound(_)
            | AsterError::ShareExpired(_)
            | AsterError::SharePasswordRequired(_)
            | AsterError::ShareDownloadLimit(_)
            | AsterError::UploadSessionNotFound(_)
            | AsterError::UploadSessionExpired(_)
            | AsterError::ChunkUploadFailed(_)
            | AsterError::UploadAssemblyFailed(_)
            | AsterError::ThumbnailGenerationFailed(_)
            | AsterError::ResourceLocked(_)
            | AsterError::PreconditionFailed(_)
            | AsterError::UploadAssembling(_)
            | AsterError::AuthRefreshTokenReuseDetected(_)
            | AsterError::OperationResourceLimitExceeded(_)
            | AsterError::Conflict(_)
            | AsterError::UploadTargetCapacityInsufficient(_)
            | AsterError::UploadStagingCapacityInsufficient(_)
            | AsterError::ExternalAuthProviderUnavailable(_)
            | AsterError::ExternalAuthProviderInvalid(_)
            | AsterError::TaskInterrupted(_)
            | AsterError::ServiceUnavailable(_) => TaskRetryClass::Never,
        }
    }
}

pub(crate) struct MediaMetadataHandler {
    state: PrimaryAppState,
}

impl MediaMetadataHandler {
    pub(in crate::services::task) fn new(state: PrimaryAppState) -> Self {
        Self { state }
    }
}

impl TaskKind for MediaMetadataHandler {
    const KIND: TaskKindName = TaskKindName::new("media_metadata_extract");
    const STEPS: &'static [TaskStepSpec] = MEDIA_METADATA_STEPS;
    type Payload = MediaMetadataExtractTaskPayload;
    type Output = MediaMetadataExtractTaskResult;
}

impl TaskHandler for MediaMetadataHandler {
    const LANE: TaskLaneName = super::LANE_THUMBNAIL;
    const MAX_ATTEMPTS: NonZeroU32 = super::THREE_ATTEMPTS;
    type Error = AsterError;

    async fn run(
        &self,
        task: TaskRun<'_, Self::Payload>,
        ctx: &TaskContext,
    ) -> Result<Self::Output> {
        let state = &self.state;
        let payload = task.payload();
        let view = task.task();
        let mut steps = view.steps()?;
        let at = state
            .clock()
            .now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
                "a task progress update",
            ))?;
        set_task_step_succeeded(
            &mut steps,
            TASK_STEP_WAITING,
            Some("Worker claimed task"),
            Some((1, 4)),
            at,
        )?;
        set_task_step_active(
            &mut steps,
            TASK_STEP_INSPECT_SOURCE,
            Some("Loading source blob"),
            Some((1, 4)),
            at,
        )?;
        ctx.progress(TaskProgress {
            current: 1,
            total: 4,
            text: Some("Loading source blob"),
            steps: Some(&steps),
        })
        .await?;

        let blob =
            crate::db::repository::file_repo::find_blob_by_id(state.writer_db(), payload.blob_id)
                .await?;
        if blob.hash != payload.blob_hash {
            return Err(AsterError::validation_error("source blob hash changed"));
        }
        ctx.ensure_active()?;

        let at = state
            .clock()
            .now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
                "a task progress update",
            ))?;
        set_task_step_succeeded(
            &mut steps,
            TASK_STEP_INSPECT_SOURCE,
            Some("Source blob is ready"),
            Some((2, 4)),
            at,
        )?;
        set_task_step_active(
            &mut steps,
            TASK_STEP_EXTRACT_METADATA,
            Some("Extracting media metadata"),
            Some((2, 4)),
            at,
        )?;
        ctx.progress(TaskProgress {
            current: 2,
            total: 4,
            text: Some("Extracting media metadata"),
            steps: Some(&steps),
        })
        .await?;

        let extracted = match metadata::extract_for_blob(
            state,
            &blob,
            &payload.source_file_name,
            &payload.source_mime_type,
            payload.media_kind,
        )
        .await
        {
            Ok(extracted) => extracted,
            Err(error) => metadata::ExtractedMediaMetadata {
                kind: payload.media_kind,
                status: MediaMetadataStatus::Failed,
                metadata: None,
                error_message: Some(metadata::cache_error_message(&error)),
                parser: parser_name_for_kind(payload.media_kind).to_string(),
                parser_version: "1".to_string(),
            },
        };
        ctx.ensure_active()?;

        let at = state
            .clock()
            .now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
                "a task progress update",
            ))?;
        set_task_step_succeeded(
            &mut steps,
            TASK_STEP_EXTRACT_METADATA,
            Some(metadata::result_status_text(extracted.status)),
            Some((3, 4)),
            at,
        )?;
        set_task_step_active(
            &mut steps,
            TASK_STEP_PERSIST_METADATA,
            Some("Persisting media metadata"),
            Some((3, 4)),
            at,
        )?;
        ctx.progress(TaskProgress {
            current: 3,
            total: 4,
            text: Some("Persisting media metadata"),
            steps: Some(&steps),
        })
        .await?;

        let record = metadata::persist_extracted(state, &blob, extracted).await?;
        ctx.ensure_active()?;
        set_task_step_succeeded(
            &mut steps,
            TASK_STEP_PERSIST_METADATA,
            Some("Media metadata cached"),
            Some((4, 4)),
            state
                .clock()
                .now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
                    "a task progress update",
                ))?,
        )?;

        let result = MediaMetadataExtractTaskResult {
            blob_id: blob.id,
            media_kind: record.kind,
            status: record.status,
            parser: record.parser.clone(),
        };
        ctx.progress(TaskProgress {
            current: 4,
            total: 4,
            text: Some(metadata::result_status_text(record.status)),
            steps: Some(&steps),
        })
        .await?;
        Ok(result)
    }

    fn failure(&self, error: &AsterError) -> TaskFailure {
        TaskFailure::new(
            MediaMetadataRetryPolicy::retry_class(error),
            error.code(),
            error,
        )
    }
}

pub(crate) async fn ensure_media_metadata_task(
    state: &PrimaryAppState,
    blob: &file_blob::Model,
    source_file: &file::Model,
    kind: MediaMetadataKind,
) -> Result<()> {
    let display_name = metadata::task_display_name(blob.id, kind);
    let payload = MediaMetadataExtractTaskPayload {
        blob_id: blob.id,
        blob_hash: blob.hash.clone(),
        source_file_name: source_file.name.clone(),
        source_mime_type: source_file.mime_type.clone(),
        media_kind: kind,
    };
    let task = NewTask::<MediaMetadataHandler>::new(display_name, payload).target(format!(
        "media_metadata:{}:{}",
        blob.id,
        kind.as_str()
    ));
    let ensured = TaskRuntimeState::task_queue(state).ensure(task).await?;
    tracing::debug!(
        task_id = ensured.task().id(),
        outcome = ensured.as_str(),
        "media metadata task ensured"
    );
    // A failed extraction is not re-created by request traffic: the endpoint keeps
    // reporting pending until the cached metadata row is refreshed or an operator
    // retries the task, matching the pre-Forge behavior.
    Ok(())
}

fn parser_name_for_kind(kind: MediaMetadataKind) -> &'static str {
    match kind {
        MediaMetadataKind::Image => "image",
        MediaMetadataKind::Audio => "lofty",
        MediaMetadataKind::Video => "ffprobe",
    }
}
