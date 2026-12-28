//! 后台任务服务子模块：`thumbnail`。

use std::num::NonZeroU32;

use crate::errors::{AsterError, Result};
use crate::runtime::{PrimaryAppState, TaskRuntimeState};
use crate::services::media::processing;
use aster_drive_model::entities::file_blob;
use aster_drive_model::types::MediaProcessorKind;
use aster_drive_storage::StorageErrorKind;
use aster_forge_tasks::{
    EnsuredTask, NewTask, TaskContext, TaskFailure, TaskHandler, TaskKind, TaskKindName,
    TaskLaneName, TaskProgress, TaskRetryClass, TaskRun, TaskStepSpec, set_task_step_active,
    set_task_step_succeeded,
};
use aster_forge_utils::numbers::usize_to_i64;

use super::retry::TaskRetryPolicy;
use super::steps::{
    TASK_STEP_INSPECT_SOURCE, TASK_STEP_PERSIST_THUMBNAIL, TASK_STEP_RENDER_THUMBNAIL,
    TASK_STEP_WAITING,
};
use super::types::{
    ImagePreviewGenerateTaskPayload, ImagePreviewGenerateTaskResult, ThumbnailGenerateTaskPayload,
    ThumbnailGenerateTaskResult,
};

const THUMBNAIL_STEPS: &[TaskStepSpec] = &[
    TaskStepSpec {
        key: TASK_STEP_WAITING,
        title: "Waiting",
    },
    TaskStepSpec {
        key: TASK_STEP_INSPECT_SOURCE,
        title: "Inspect source blob",
    },
    TaskStepSpec {
        key: TASK_STEP_RENDER_THUMBNAIL,
        title: "Render thumbnail",
    },
    TaskStepSpec {
        key: TASK_STEP_PERSIST_THUMBNAIL,
        title: "Persist thumbnail",
    },
];

pub(super) struct ThumbnailRetryPolicy;

impl TaskRetryPolicy for ThumbnailRetryPolicy {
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

pub(crate) struct ThumbnailGenerateHandler {
    state: PrimaryAppState,
}

impl ThumbnailGenerateHandler {
    pub(in crate::services::task) fn new(state: PrimaryAppState) -> Self {
        Self { state }
    }
}

impl TaskKind for ThumbnailGenerateHandler {
    const KIND: TaskKindName = TaskKindName::new("thumbnail_generate");
    const STEPS: &'static [TaskStepSpec] = THUMBNAIL_STEPS;
    type Payload = ThumbnailGenerateTaskPayload;
    type Output = ThumbnailGenerateTaskResult;
}

impl TaskHandler for ThumbnailGenerateHandler {
    const LANE: TaskLaneName = super::LANE_THUMBNAIL;
    const MAX_ATTEMPTS: NonZeroU32 = super::ONE_ATTEMPT;
    type Error = AsterError;

    async fn run(
        &self,
        task: TaskRun<'_, Self::Payload>,
        ctx: &TaskContext,
    ) -> Result<Self::Output> {
        let payload = task.payload();
        let view = task.task();
        tracing::debug!(
            task_id = view.id(),
            blob_id = payload.blob_id,
            source_file_name = payload.source_file_name,
            processor = payload.processor.as_str(),
            source_mime_type = payload.source_mime_type,
            "processing thumbnail background task"
        );
        let mut steps = view.steps()?;
        let at = self
            .state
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

        let blob = crate::db::repository::file_repo::find_blob_by_id(
            self.state.writer_db(),
            payload.blob_id,
        )
        .await?;
        ctx.ensure_active()?;
        let at = self
            .state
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
            TASK_STEP_RENDER_THUMBNAIL,
            Some("Generating thumbnail"),
            Some((2, 4)),
            at,
        )?;
        ctx.progress(TaskProgress {
            current: 2,
            total: 4,
            text: Some("Generating thumbnail"),
            steps: Some(&steps),
        })
        .await?;

        let stored = processing::generate_and_store_thumbnail_with_processor(
            &self.state,
            &blob,
            &payload.source_file_name,
            &payload.source_mime_type,
            payload.processor,
        )
        .await?;
        tracing::debug!(
            task_id = view.id(),
            blob_id = blob.id,
            processor = payload.processor.as_str(),
            reused_existing_thumbnail = stored.reused_existing_thumbnail,
            thumbnail_processor = stored.thumbnail_processor,
            thumbnail_version = stored.thumbnail_version,
            thumbnail_path = stored.thumbnail_path,
            "thumbnail background task completed render phase"
        );
        ctx.ensure_active()?;

        let at = self
            .state
            .clock()
            .now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
                "a task progress update",
            ))?;
        if stored.reused_existing_thumbnail {
            set_task_step_succeeded(
                &mut steps,
                TASK_STEP_RENDER_THUMBNAIL,
                Some("Existing thumbnail reused"),
                Some((3, 4)),
                at,
            )?;
            set_task_step_succeeded(
                &mut steps,
                TASK_STEP_PERSIST_THUMBNAIL,
                Some("Existing thumbnail reused"),
                Some((4, 4)),
                at,
            )?;
        } else {
            set_task_step_succeeded(
                &mut steps,
                TASK_STEP_RENDER_THUMBNAIL,
                Some("Thumbnail rendered"),
                Some((3, 4)),
                at,
            )?;
            set_task_step_succeeded(
                &mut steps,
                TASK_STEP_PERSIST_THUMBNAIL,
                Some("Thumbnail stored"),
                Some((4, 4)),
                at,
            )?;
        }

        let result = ThumbnailGenerateTaskResult {
            blob_id: blob.id,
            thumbnail_path: stored.thumbnail_path.clone(),
            thumbnail_processor: stored.thumbnail_processor.clone(),
            thumbnail_version: stored.thumbnail_version.clone(),
            processor: payload.processor,
            reused_existing_thumbnail: stored.reused_existing_thumbnail,
        };
        let status_text = if stored.reused_existing_thumbnail {
            "Thumbnail already available"
        } else {
            "Thumbnail ready"
        };
        let step_count = thumbnail_step_count()?;
        ctx.progress(TaskProgress {
            current: step_count,
            total: step_count,
            text: Some(status_text),
            steps: Some(&steps),
        })
        .await?;
        Ok(result)
    }

    fn failure(&self, error: &AsterError) -> TaskFailure {
        TaskFailure::new(
            ThumbnailRetryPolicy::retry_class(error),
            error.code(),
            error,
        )
    }
}

pub(crate) struct ImagePreviewGenerateHandler {
    state: PrimaryAppState,
}

impl ImagePreviewGenerateHandler {
    pub(in crate::services::task) fn new(state: PrimaryAppState) -> Self {
        Self { state }
    }
}

impl TaskKind for ImagePreviewGenerateHandler {
    const KIND: TaskKindName = TaskKindName::new("image_preview_generate");
    const STEPS: &'static [TaskStepSpec] = THUMBNAIL_STEPS;
    type Payload = ImagePreviewGenerateTaskPayload;
    type Output = ImagePreviewGenerateTaskResult;
}

impl TaskHandler for ImagePreviewGenerateHandler {
    const LANE: TaskLaneName = super::LANE_THUMBNAIL;
    const MAX_ATTEMPTS: NonZeroU32 = super::ONE_ATTEMPT;
    type Error = AsterError;

    async fn run(
        &self,
        task: TaskRun<'_, Self::Payload>,
        ctx: &TaskContext,
    ) -> Result<Self::Output> {
        let payload = task.payload();
        let view = task.task();
        tracing::debug!(
            task_id = view.id(),
            blob_id = payload.blob_id,
            source_file_name = payload.source_file_name,
            processor = payload.processor.as_str(),
            source_mime_type = payload.source_mime_type,
            "processing image preview background task"
        );
        let mut steps = view.steps()?;
        let at = self
            .state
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

        let blob = crate::db::repository::file_repo::find_blob_by_id(
            self.state.writer_db(),
            payload.blob_id,
        )
        .await?;
        ctx.ensure_active()?;
        let at = self
            .state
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
            TASK_STEP_RENDER_THUMBNAIL,
            Some("Generating image preview"),
            Some((2, 4)),
            at,
        )?;
        ctx.progress(TaskProgress {
            current: 2,
            total: 4,
            text: Some("Generating image preview"),
            steps: Some(&steps),
        })
        .await?;

        let stored = processing::generate_and_store_image_preview_with_processor(
            &self.state,
            &blob,
            &payload.source_file_name,
            &payload.source_mime_type,
            payload.processor,
        )
        .await?;
        tracing::debug!(
            task_id = view.id(),
            blob_id = blob.id,
            processor = payload.processor.as_str(),
            reused_existing_preview = stored.reused_existing_preview,
            image_preview_processor = stored.image_preview_processor,
            image_preview_version = stored.image_preview_version,
            image_preview_path = stored.image_preview_path,
            "image preview background task completed render phase"
        );
        ctx.ensure_active()?;

        let at = self
            .state
            .clock()
            .now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
                "a task progress update",
            ))?;
        if stored.reused_existing_preview {
            set_task_step_succeeded(
                &mut steps,
                TASK_STEP_RENDER_THUMBNAIL,
                Some("Existing image preview reused"),
                Some((3, 4)),
                at,
            )?;
            set_task_step_succeeded(
                &mut steps,
                TASK_STEP_PERSIST_THUMBNAIL,
                Some("Existing image preview reused"),
                Some((4, 4)),
                at,
            )?;
        } else {
            set_task_step_succeeded(
                &mut steps,
                TASK_STEP_RENDER_THUMBNAIL,
                Some("Image preview rendered"),
                Some((3, 4)),
                at,
            )?;
            set_task_step_succeeded(
                &mut steps,
                TASK_STEP_PERSIST_THUMBNAIL,
                Some("Image preview stored"),
                Some((4, 4)),
                at,
            )?;
        }

        let result = ImagePreviewGenerateTaskResult {
            blob_id: blob.id,
            image_preview_path: stored.image_preview_path.clone(),
            image_preview_processor: stored.image_preview_processor.clone(),
            image_preview_version: stored.image_preview_version.clone(),
            processor: payload.processor,
            reused_existing_preview: stored.reused_existing_preview,
        };
        let status_text = if stored.reused_existing_preview {
            "Image preview already available"
        } else {
            "Image preview ready"
        };
        let step_count = thumbnail_step_count()?;
        ctx.progress(TaskProgress {
            current: step_count,
            total: step_count,
            text: Some(status_text),
            steps: Some(&steps),
        })
        .await?;
        Ok(result)
    }

    fn failure(&self, error: &AsterError) -> TaskFailure {
        TaskFailure::new(
            ThumbnailRetryPolicy::retry_class(error),
            error.code(),
            error,
        )
    }
}

fn thumbnail_step_count() -> Result<i64> {
    Ok(usize_to_i64(
        THUMBNAIL_STEPS.len(),
        "thumbnail task step count",
    )?)
}

pub(crate) async fn ensure_thumbnail_task(
    state: &PrimaryAppState,
    blob: &file_blob::Model,
    source_file_name: &str,
    source_mime_type: &str,
) -> Result<()> {
    let processor = processing::resolve_thumbnail_processor_for_blob(
        state,
        blob,
        source_file_name,
        source_mime_type,
    )?
    .kind();
    tracing::debug!(
        blob_id = blob.id,
        source_file_name,
        processor = processor.as_str(),
        source_mime_type,
        "ensuring thumbnail background task"
    );
    let payload = ThumbnailGenerateTaskPayload {
        blob_id: blob.id,
        blob_hash: blob.hash.clone(),
        source_file_name: source_file_name.to_string(),
        source_mime_type: source_mime_type.to_string(),
        processor,
    };
    let task = NewTask::<ThumbnailGenerateHandler>::new(
        thumbnail_task_display_name(blob.id, processor),
        payload,
    )
    .target(thumbnail_task_target(blob.id, processor));
    let ensured = TaskRuntimeState::task_queue(state).ensure(task).await?;
    tracing::debug!(
        task_id = ensured.task().id(),
        outcome = ensured.as_str(),
        "thumbnail task ensured"
    );
    thumbnail_ensured_outcome(&ensured, "thumbnail is unavailable for this file")
}

pub(crate) async fn ensure_image_preview_task(
    state: &PrimaryAppState,
    blob: &file_blob::Model,
    source_file_name: &str,
    source_mime_type: &str,
) -> Result<()> {
    let processor = processing::resolve_thumbnail_processor_for_blob(
        state,
        blob,
        source_file_name,
        source_mime_type,
    )?
    .kind();
    tracing::debug!(
        blob_id = blob.id,
        source_file_name,
        processor = processor.as_str(),
        source_mime_type,
        "ensuring image preview background task"
    );
    let payload = ImagePreviewGenerateTaskPayload {
        blob_id: blob.id,
        blob_hash: blob.hash.clone(),
        source_file_name: source_file_name.to_string(),
        source_mime_type: source_mime_type.to_string(),
        processor,
    };
    let task = NewTask::<ImagePreviewGenerateHandler>::new(
        image_preview_task_display_name(blob.id, processor),
        payload,
    )
    .target(image_preview_task_target(blob.id, processor));
    let ensured = TaskRuntimeState::task_queue(state).ensure(task).await?;
    tracing::debug!(
        task_id = ensured.task().id(),
        outcome = ensured.as_str(),
        "image preview task ensured"
    );
    thumbnail_ensured_outcome(&ensured, "image preview is unavailable for this file")
}

/// Maps every `TaskQueue::ensure` outcome for `thumbnail_generate` and
/// `image_preview_generate` (the request either waits for or is done by the task).
/// A failed task is not rebuilt by request traffic: the answer is a 404 instead of a
/// 202 clients would poll forever. No dedupe key is set for either kind, so Forge
/// cannot answer `DedupeKeyHeld`; should that change, nothing was queued and nothing
/// is running, so it maps as unavailable too.
fn thumbnail_ensured_outcome<T>(ensured: &EnsuredTask<T>, unavailable: &'static str) -> Result<()> {
    match ensured {
        EnsuredTask::Enqueued(_) | EnsuredTask::AlreadyActive(_) => Ok(()),
        EnsuredTask::PreviouslyFailed(_) | EnsuredTask::DedupeKeyHeld(_) => {
            Err(AsterError::record_not_found(unavailable))
        }
    }
}

fn thumbnail_task_target(blob_id: i64, processor: MediaProcessorKind) -> String {
    format!("thumbnail:{blob_id}:{}", processor.as_str())
}

fn image_preview_task_target(blob_id: i64, processor: MediaProcessorKind) -> String {
    format!("image_preview:{blob_id}:{}", processor.as_str())
}

fn thumbnail_task_display_name(blob_id: i64, processor: MediaProcessorKind) -> String {
    format!(
        "Generate thumbnail for blob #{blob_id} via {}",
        thumbnail_processor_display_name(processor)
    )
}

fn image_preview_task_display_name(blob_id: i64, processor: MediaProcessorKind) -> String {
    format!(
        "Generate image preview for blob #{blob_id} via {}",
        thumbnail_processor_display_name(processor)
    )
}

fn thumbnail_processor_display_name(processor: MediaProcessorKind) -> &'static str {
    match processor {
        MediaProcessorKind::Images => "AsterDrive built-in",
        MediaProcessorKind::Lofty => "AsterDrive built-in audio",
        MediaProcessorKind::VipsCli
        | MediaProcessorKind::FfmpegCli
        | MediaProcessorKind::FfprobeCli
        | MediaProcessorKind::StorageNative => processor.as_str(),
    }
}

#[cfg(test)]
mod tests {
    use super::thumbnail_ensured_outcome;
    use aster_forge_tasks::EnsuredTask;

    #[test]
    fn every_ensure_outcome_maps_to_the_request_answer() {
        // Enqueued / AlreadyActive: a task is queued or running, request waits (202).
        assert!(thumbnail_ensured_outcome(&EnsuredTask::Enqueued(()), "unavailable").is_ok());
        assert!(thumbnail_ensured_outcome(&EnsuredTask::AlreadyActive(()), "unavailable").is_ok());
        // Terminally failed: not rebuilt by request traffic, answer 404 (record_not_found).
        let failed = thumbnail_ensured_outcome(&EnsuredTask::PreviouslyFailed(()), "unavailable")
            .expect_err("a failed task is reported unavailable");
        assert!(failed.message().contains("unavailable"));
        // DedupeKeyHeld cannot happen today (no key is set); still maps unavailable, not 202.
        let held = thumbnail_ensured_outcome(&EnsuredTask::DedupeKeyHeld(()), "unavailable")
            .expect_err("a held dedupe key is reported unavailable");
        assert!(held.message().contains("unavailable"));
    }
}
