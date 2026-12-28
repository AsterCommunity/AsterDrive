//! 归档预览任务子模块。

use std::num::NonZeroU32;

use aster_forge_db::transaction;
use aster_forge_tasks::{
    EnsuredTask, NewTask, TaskContext, TaskFailure, TaskHandler, TaskKind, TaskKindName,
    TaskLaneName, TaskProgress, TaskRun, TaskStepSpec, set_task_step_active,
    set_task_step_succeeded,
};

use super::ArchivePreviewRetryPolicy;
use crate::api::api_error_code::ApiErrorCode;
use crate::db::repository::file_repo;
use crate::errors::{AsterError, Result};
use crate::runtime::{PrimaryAppState, SharedRuntimeState, TaskRuntimeState};
use crate::services::{
    files::archive::preview,
    task::{
        owner::{self, TaskOwner},
        steps::{
            TASK_STEP_DOWNLOAD_SOURCE, TASK_STEP_PERSIST_MANIFEST, TASK_STEP_SCAN_ARCHIVE,
            TASK_STEP_WAITING,
        },
        types::{ArchivePreviewTaskPayload, ArchivePreviewTaskResult},
    },
    workspace::storage::WorkspaceStorageScope,
};
use aster_drive_model::entities::{file, file_blob};

pub(super) const ARCHIVE_PREVIEW_STEPS: &[TaskStepSpec] = &[
    TaskStepSpec {
        key: TASK_STEP_WAITING,
        title: "Waiting",
    },
    TaskStepSpec {
        key: TASK_STEP_DOWNLOAD_SOURCE,
        title: "Download source archive",
    },
    TaskStepSpec {
        key: TASK_STEP_SCAN_ARCHIVE,
        title: "Scan archive manifest",
    },
    TaskStepSpec {
        key: TASK_STEP_PERSIST_MANIFEST,
        title: "Persist manifest",
    },
];

pub(crate) struct ArchivePreviewHandler {
    state: PrimaryAppState,
}

impl ArchivePreviewHandler {
    pub(in crate::services::task) fn new(state: PrimaryAppState) -> Self {
        Self { state }
    }
}

impl TaskKind for ArchivePreviewHandler {
    const KIND: TaskKindName = TaskKindName::new("archive_preview_generate");
    const STEPS: &'static [TaskStepSpec] = ARCHIVE_PREVIEW_STEPS;
    type Payload = ArchivePreviewTaskPayload;
    type Output = ArchivePreviewTaskResult;
}

impl TaskHandler for ArchivePreviewHandler {
    const LANE: TaskLaneName = super::super::LANE_ARCHIVE;
    const MAX_ATTEMPTS: NonZeroU32 = super::super::THREE_ATTEMPTS;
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
            None,
            at,
        )?;
        let source_file = file_repo::find_by_id(state.writer_db(), payload.file_id).await?;
        ensure_source_file_matches_payload(&source_file, payload)?;
        let archive_format = preview::ensure_archive_preview_source_supported(&source_file)?;
        let limits = preview::ArchivePreviewLimits::from_runtime_config(
            state.runtime_config(),
            aster_drive_model::types::ArchiveFilenameEncoding::Auto,
            archive_format,
        )?;
        if limits.task_signature != payload.limit_signature {
            return Err(preview::archive_preview_validation_error(
                ApiErrorCode::ArchivePreviewRejected,
                "archive preview limits changed before generation completed",
            ));
        }
        if source_file.size > limits.max_source_bytes {
            return Err(preview::archive_preview_validation_error(
                ApiErrorCode::ArchivePreviewSourceTooLarge,
                format!(
                    "source archive size {} exceeds archive preview limit {}",
                    source_file.size, limits.max_source_bytes
                ),
            ));
        }
        let blob = file_repo::find_blob_by_id(state.writer_db(), source_file.blob_id).await?;
        ensure_source_blob_matches_payload(&blob, payload)?;

        let policy = state.policy_snapshot().get_policy_or_err(blob.policy_id)?;
        let driver = state.driver_registry().get_driver(&policy)?;
        let use_range_scan = driver.supports_efficient_range();
        let source_archive_path = if use_range_scan {
            ctx.ensure_active()?;
            set_task_step_succeeded(
                &mut steps,
                TASK_STEP_DOWNLOAD_SOURCE,
                Some("Source archive range reader ready"),
                Some((1, 4)),
                state
                    .clock()
                    .now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
                        "a task progress update",
                    ))?,
            )?;
            None
        } else {
            ctx.ensure_active()?;
            set_task_step_active(
                &mut steps,
                TASK_STEP_DOWNLOAD_SOURCE,
                Some("Downloading source archive"),
                None,
                state
                    .clock()
                    .now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
                        "a task progress update",
                    ))?,
            )?;
            ctx.progress(TaskProgress {
                current: 0,
                total: 4,
                text: Some("Downloading source archive"),
                steps: Some(&steps),
            })
            .await?;
            let task_temp_dir = ctx.temp_dir().to_path_buf();
            std::fs::create_dir_all(&task_temp_dir).map_err(|error| {
                AsterError::storage_driver_error(format!(
                    "create archive preview task temp dir: {error}"
                ))
            })?;
            let source_archive_path = task_temp_dir.join(archive_format.temp_file_name());
            preview::download_blob_to_temp(state, ctx, &source_file, &blob, &source_archive_path)
                .await?;
            set_task_step_succeeded(
                &mut steps,
                TASK_STEP_DOWNLOAD_SOURCE,
                Some("Source archive downloaded"),
                Some((1, 4)),
                state
                    .clock()
                    .now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
                        "a task progress update",
                    ))?,
            )?;
            Some(source_archive_path)
        };
        ctx.ensure_active()?;
        let at = state
            .clock()
            .now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
                "a task progress update",
            ))?;
        set_task_step_active(
            &mut steps,
            TASK_STEP_SCAN_ARCHIVE,
            Some("Scanning archive manifest"),
            Some((1, 4)),
            at,
        )?;
        ctx.progress(TaskProgress {
            current: 1,
            total: 4,
            text: Some("Scanning archive manifest"),
            steps: Some(&steps),
        })
        .await?;
        let manifest = match source_archive_path {
            Some(source_archive_path) => {
                preview::scan_manifest_from_temp(&source_file, &blob, &source_archive_path, &limits)
                    .await?
            }
            None => {
                preview::scan_manifest_from_storage_range(&source_file, &blob, driver, &limits)
                    .await?
            }
        };
        ctx.ensure_active()?;
        let at = state
            .clock()
            .now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
                "a task progress update",
            ))?;
        set_task_step_succeeded(
            &mut steps,
            TASK_STEP_SCAN_ARCHIVE,
            Some("Archive manifest scanned"),
            Some((3, 4)),
            at,
        )?;
        set_task_step_active(
            &mut steps,
            TASK_STEP_PERSIST_MANIFEST,
            Some("Saving archive manifest"),
            Some((3, 4)),
            at,
        )?;
        ctx.progress(TaskProgress {
            current: 3,
            total: 4,
            text: Some("Saving archive manifest"),
            steps: Some(&steps),
        })
        .await?;

        preview::store_cached_manifest(state, &source_file, &blob, &limits, &manifest).await?;
        set_task_step_succeeded(
            &mut steps,
            TASK_STEP_PERSIST_MANIFEST,
            Some("Archive manifest ready"),
            Some((4, 4)),
            state
                .clock()
                .now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
                    "a task progress update",
                ))?,
        )?;

        let result = ArchivePreviewTaskResult {
            file_id: source_file.id,
            source_blob_id: blob.id,
            source_hash: blob.hash.clone(),
            entry_count: manifest.entry_count,
            file_count: manifest.file_count,
            directory_count: manifest.directory_count,
            truncated: manifest.entries_truncated(),
        };
        ctx.progress(TaskProgress {
            current: 4,
            total: 4,
            text: Some("Archive preview ready"),
            steps: Some(&steps),
        })
        .await?;
        Ok(result)
    }

    fn failure(&self, error: &AsterError) -> TaskFailure {
        TaskFailure::new(
            <ArchivePreviewRetryPolicy as crate::services::task::retry::TaskRetryPolicy>::retry_class(
                error,
            ),
            error.code(),
            error,
        )
    }
}

pub(crate) async fn ensure_archive_preview_task(
    state: &impl TaskRuntimeState,
    source_file: &file::Model,
    blob: &file_blob::Model,
    limit_signature: &str,
) -> Result<()> {
    let display_name =
        archive_preview_task_display_name(source_file.id, blob.id, &blob.hash, limit_signature);
    let payload = ArchivePreviewTaskPayload {
        file_id: source_file.id,
        source_file_name: source_file.name.clone(),
        source_blob_id: blob.id,
        source_hash: blob.hash.clone(),
        limit_signature: limit_signature.to_string(),
    };
    let owner = TaskOwner::from_scope(archive_preview_task_scope(source_file)?);
    let target = format!(
        "archive_preview:{}:{}:{}:{}",
        source_file.id, blob.id, blob.hash, limit_signature
    );
    let task = NewTask::<ArchivePreviewHandler>::new(display_name, payload).target(target);
    let task = match owner.subject() {
        Some(subject) => task.subject(subject),
        None => task,
    };
    let ensured = transaction::with_transaction(state.writer_db(), async |txn| {
        let ensured = state.task_queue().ensure_in(txn, task).await?;
        owner::ensure_on(txn, ensured.task().id(), owner).await?;
        Ok::<_, AsterError>(ensured)
    })
    .await?;
    if matches!(ensured, EnsuredTask::Enqueued(_)) {
        state.task_queue().wake();
    }
    tracing::debug!(
        task_id = ensured.task().id(),
        outcome = ensured.as_str(),
        "archive preview task ensured"
    );
    match ensured {
        EnsuredTask::Enqueued(_) | EnsuredTask::AlreadyActive(_) => Ok(()),
        EnsuredTask::PreviouslyFailed(view) => Err(preview::map_failed_task_error(
            view.error().map(|(_, message)| message),
        )),
        // No dedupe key is set, so Forge cannot answer `DedupeKeyHeld`; if that
        // ever changes, nothing was queued and nothing is running, so the
        // preview is reported unavailable instead of pending forever.
        EnsuredTask::DedupeKeyHeld(_) => Err(preview::map_failed_task_error(None)),
    }
}

fn archive_preview_task_scope(source_file: &file::Model) -> Result<WorkspaceStorageScope> {
    let actor_user_id = source_file
        .created_by_user_id
        .or(source_file.owner_user_id)
        .ok_or_else(|| {
            AsterError::internal_error(format!(
                "archive preview source file #{} has no actor user",
                source_file.id
            ))
        })?;
    Ok(match source_file.team_id {
        Some(team_id) => WorkspaceStorageScope::Team {
            team_id,
            actor_user_id,
        },
        None => WorkspaceStorageScope::Personal {
            user_id: source_file.owner_user_id.unwrap_or(actor_user_id),
        },
    })
}

fn archive_preview_task_display_name(
    file_id: i64,
    blob_id: i64,
    source_hash: &str,
    limit_signature: &str,
) -> String {
    let source_hash_short = source_hash.chars().take(12).collect::<String>();
    let limit_hash = aster_forge_crypto::sha256_hex(limit_signature.as_bytes());
    let limit_hash_short = limit_hash.chars().take(12).collect::<String>();
    format!(
        "Generate archive preview for file #{file_id} blob #{blob_id} {source_hash_short} {limit_hash_short}"
    )
}

fn ensure_source_file_matches_payload(
    source_file: &file::Model,
    payload: &ArchivePreviewTaskPayload,
) -> Result<()> {
    if source_file.deleted_at.is_some() {
        return Err(AsterError::file_not_found(format!(
            "archive preview source file #{} is deleted",
            source_file.id
        )));
    }
    if source_file.blob_id != payload.source_blob_id {
        return Err(preview::archive_preview_validation_error(
            ApiErrorCode::ArchivePreviewRejected,
            "archive preview source changed before generation completed",
        ));
    }
    Ok(())
}

fn ensure_source_blob_matches_payload(
    blob: &file_blob::Model,
    payload: &ArchivePreviewTaskPayload,
) -> Result<()> {
    if blob.id != payload.source_blob_id || blob.hash != payload.source_hash {
        return Err(preview::archive_preview_validation_error(
            ApiErrorCode::ArchivePreviewRejected,
            "archive preview source blob changed before generation completed",
        ));
    }
    Ok(())
}
