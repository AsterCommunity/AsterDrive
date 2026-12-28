//! 归档任务子模块：`compress`。

use std::num::NonZeroU32;
use std::path::Path;

use aster_forge_tasks::{
    TaskContext, TaskFailure, TaskHandler, TaskKind, TaskKindName, TaskLaneName, TaskProgress,
    TaskRun, TaskStepInfo, TaskStepSpec, set_task_step_active, set_task_step_succeeded,
};

use super::ArchiveCompressRetryPolicy;
use super::common::{ArchiveSinkContext, build_file_display_path, write_archive_to_sink};
use super::selection::{
    ArchiveBuildLimits, collect_archive_entries_from_selection_in_scope,
    ensure_archive_selection_active, resolve_archive_compress_target_folder_id,
    resolve_archive_download_in_scope,
};
use crate::api::api_error_code::ApiErrorCode;
use crate::config::operations;
use crate::errors::{AsterError, MapAsterErr, Result, auth_forbidden_with_code};
use crate::runtime::{PrimaryAppState, SharedRuntimeState};
use crate::services::{
    files::batch,
    task::{
        create_drive_task, get_task_in_scope,
        steps::{
            TASK_STEP_BUILD_ARCHIVE, TASK_STEP_PREPARE_SOURCES, TASK_STEP_STORE_RESULT,
            TASK_STEP_WAITING,
        },
        task_scope,
        types::{
            ArchiveCompressTaskPayload, ArchiveCompressTaskResult, CreateArchiveCompressTaskParams,
            CreateArchiveTaskParams, TaskInfo,
        },
    },
    workspace::storage::{self, WorkspaceStorageScope},
};

pub(super) const ARCHIVE_COMPRESS_STEPS: &[TaskStepSpec] = &[
    TaskStepSpec {
        key: TASK_STEP_WAITING,
        title: "Waiting",
    },
    TaskStepSpec {
        key: TASK_STEP_PREPARE_SOURCES,
        title: "Prepare sources",
    },
    TaskStepSpec {
        key: TASK_STEP_BUILD_ARCHIVE,
        title: "Build archive",
    },
    TaskStepSpec {
        key: TASK_STEP_STORE_RESULT,
        title: "Save archive",
    },
];

const EMIT_ARCHIVE_STORAGE_EVENT: bool = true;

pub(crate) struct ArchiveCompressHandler {
    state: PrimaryAppState,
}

impl ArchiveCompressHandler {
    pub(in crate::services::task) fn new(state: PrimaryAppState) -> Self {
        Self { state }
    }
}

impl TaskKind for ArchiveCompressHandler {
    const KIND: TaskKindName = TaskKindName::new("archive_compress");
    const STEPS: &'static [TaskStepSpec] = ARCHIVE_COMPRESS_STEPS;
    type Payload = ArchiveCompressTaskPayload;
    type Output = ArchiveCompressTaskResult;
}

impl TaskHandler for ArchiveCompressHandler {
    const LANE: TaskLaneName = super::super::LANE_ARCHIVE;
    const MAX_ATTEMPTS: NonZeroU32 = super::super::THREE_ATTEMPTS;
    type Error = AsterError;

    async fn run(
        &self,
        task: TaskRun<'_, Self::Payload>,
        ctx: &TaskContext,
    ) -> Result<Self::Output> {
        let state = &self.state;
        let view = task.task();
        let payload = task.payload();
        ctx.ensure_active()?;
        let publication =
            crate::db::repository::task_resource_publication_repo::TaskResourcePublication::new(
                ctx, "archive",
            );
        if let Some(stored) = publication.find_file(state.writer_db()).await? {
            crate::services::events::storage_change::publish(
                state,
                crate::services::events::storage_change::StorageChangeEvent::new(
                    crate::services::events::storage_change::StorageChangeKind::FileCreated,
                    task_scope(state, view).await?,
                    vec![stored.id],
                    vec![],
                    vec![stored.folder_id],
                )
                .with_quota_refresh(),
            );
            let mut steps = view.steps()?;
            let at = state
                .clock()
                .now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
                    "a task progress update",
                ))?;
            for step in [
                TASK_STEP_WAITING,
                TASK_STEP_PREPARE_SOURCES,
                TASK_STEP_BUILD_ARCHIVE,
            ] {
                set_task_step_succeeded(&mut steps, step, Some("Archive is ready"), None, at)?;
            }
            return finish_archive_result(state, ctx, stored, &mut steps, view.progress().1.max(0))
                .await;
        }

        let scope = task_scope(state, view).await?;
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
        set_task_step_active(
            &mut steps,
            TASK_STEP_PREPARE_SOURCES,
            Some("Validating archive selection"),
            None,
            at,
        )?;
        ctx.progress(TaskProgress {
            current: 0,
            total: 0,
            text: Some("Validating archive selection"),
            steps: Some(&steps),
        })
        .await?;
        if let Some(target_folder_id) = payload.target_folder_id {
            storage::verify_folder_access(state, scope, target_folder_id).await?;
        }

        let selection = batch::load_normalized_selection_in_scope(
            state,
            scope,
            &payload.file_ids,
            &payload.folder_ids,
        )
        .await?;
        ensure_archive_selection_active(scope, &selection)?;
        let limits = ArchiveBuildLimits::from_runtime_config(state.runtime_config());
        let collected =
            collect_archive_entries_from_selection_in_scope(state, scope, &selection, limits)
                .await?;
        let total_bytes = collected.total_source_bytes();
        let estimated_output_bytes = collected.estimated_output_bytes();
        if estimated_output_bytes > 0 {
            storage::check_quota(state.writer_db(), scope, estimated_output_bytes).await?;
        }
        let entries = collected.into_entries();
        let progress_total = total_bytes.max(0);
        let at = state
            .clock()
            .now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
                "a task progress update",
            ))?;
        set_task_step_succeeded(
            &mut steps,
            TASK_STEP_PREPARE_SOURCES,
            Some("Archive sources are ready"),
            None,
            at,
        )?;
        set_task_step_active(
            &mut steps,
            TASK_STEP_BUILD_ARCHIVE,
            Some("Packing archive"),
            Some((0, progress_total)),
            at,
        )?;
        ctx.progress(TaskProgress {
            current: 0,
            total: progress_total,
            text: Some("Preparing archive"),
            steps: Some(&steps),
        })
        .await?;

        let task_temp_dir = ctx.temp_dir().to_path_buf();
        std::fs::create_dir_all(&task_temp_dir).map_aster_err_ctx(
            "create archive task temp dir",
            AsterError::storage_driver_error,
        )?;
        let archive_temp_path = Path::new(&task_temp_dir).join(&payload.archive_name);
        let archive_temp_path_string = archive_temp_path.to_string_lossy().into_owned();
        let archive_temp_path_for_worker = archive_temp_path.clone();
        let handle = tokio::runtime::Handle::current();
        let db = state.writer_db().clone();
        let driver_registry = state.driver_registry().clone();
        let policy_snapshot = state.policy_snapshot().clone();
        let context_for_worker = ctx.clone();
        let steps_for_worker = steps.clone();
        let clock_for_worker = state.clock().clone();

        let (archive_size, mut steps) =
            tokio::task::spawn_blocking(move || -> Result<(i64, Vec<TaskStepInfo>)> {
                let file = std::fs::File::create(&archive_temp_path_for_worker).map_aster_err_ctx(
                    "create archive temp file",
                    AsterError::storage_driver_error,
                )?;
                let writer = std::io::BufWriter::new(file);
                let mut steps = steps_for_worker;
                let (writer, _) = write_archive_to_sink(
                    ArchiveSinkContext {
                        handle: &handle,
                        db: &db,
                        driver_registry: driver_registry.as_ref(),
                        policy_snapshot: policy_snapshot.as_ref(),
                        execution: Some(&context_for_worker),
                    },
                    entries,
                    progress_total,
                    limits,
                    writer,
                    |current, entry_path| {
                        let status_text = format!("Packing {entry_path}");
                        set_task_step_active(
                            &mut steps,
                            TASK_STEP_BUILD_ARCHIVE,
                            Some(&status_text),
                            Some((current, progress_total)),
                            clock_for_worker.now_unlocked(
                                aster_forge_db::clock::WaitBound::RowLocksOf(
                                    "a task progress update",
                                ),
                            )?,
                        )?;
                        handle
                            .block_on(async {
                                context_for_worker
                                    .progress(TaskProgress {
                                        current,
                                        total: progress_total,
                                        text: Some(&status_text),
                                        steps: Some(&steps),
                                    })
                                    .await
                            })
                            .map_err(AsterError::from)
                    },
                )?;
                set_task_step_succeeded(
                    &mut steps,
                    TASK_STEP_BUILD_ARCHIVE,
                    Some("Archive file created"),
                    Some((progress_total, progress_total)),
                    clock_for_worker.now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
                        "a task progress update",
                    ))?,
                )?;
                writer
                    .into_inner()
                    .map_aster_err(AsterError::storage_driver_error)?;
                let metadata = std::fs::metadata(&archive_temp_path_for_worker).map_aster_err_ctx(
                    "read archive temp file metadata",
                    AsterError::storage_driver_error,
                )?;
                Ok((
                    i64::try_from(metadata.len()).map_aster_err_with(|| {
                        AsterError::internal_error("archive temp file exceeds i64 range")
                    })?,
                    steps,
                ))
            })
            .await
            .map_err(|error| {
                AsterError::internal_error(format!("archive compress worker failed: {error}"))
            })??;

        ctx.ensure_active()?;
        set_task_step_active(
            &mut steps,
            TASK_STEP_STORE_RESULT,
            Some("Saving archive to workspace"),
            None,
            state
                .clock()
                .now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
                    "a task progress update",
                ))?,
        )?;
        ctx.progress(TaskProgress {
            current: progress_total,
            total: progress_total,
            text: Some("Saving archive"),
            steps: Some(&steps),
        })
        .await?;
        let stored = storage::store_from_temp_internal(
            state,
            storage::StoreFromTempParams::new(
                scope,
                payload.target_folder_id,
                &payload.archive_name,
                &archive_temp_path_string,
                archive_size,
            ),
            storage::StoreFromTempHints {
                task_publication: Some(
                    crate::db::repository::task_resource_publication_repo::TaskResourcePublication::new(
                        ctx, "archive",
                    ),
                ),
                operation_context: storage::StorageOperationContext::new(ctx.clone()),
                ..Default::default()
            },
            storage::NewFileMode::ResolveUnique,
            EMIT_ARCHIVE_STORAGE_EVENT,
        )
        .await?;
        finish_archive_result(state, ctx, stored, &mut steps, progress_total).await
    }

    fn failure(&self, error: &AsterError) -> TaskFailure {
        TaskFailure::new(
            <ArchiveCompressRetryPolicy as crate::services::task::retry::TaskRetryPolicy>::retry_class(
                error,
            ),
            error.code(),
            error,
        )
    }
}

pub(crate) async fn create_archive_compress_task_in_scope(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    params: CreateArchiveCompressTaskParams,
) -> Result<TaskInfo> {
    if !operations::archive_compress_enabled(state.runtime_config()) {
        return Err(auth_forbidden_with_code(
            ApiErrorCode::ArchiveCompressDisabled,
            "online archive compression is disabled by the administrator",
        ));
    }

    let resolved = resolve_archive_download_in_scope(
        state,
        scope,
        &CreateArchiveTaskParams {
            file_ids: params.file_ids,
            folder_ids: params.folder_ids,
            archive_name: params.archive_name,
        },
    )
    .await?;
    let target_folder_id = resolve_archive_compress_target_folder_id(
        state,
        scope,
        &resolved.selection,
        params.target_folder_id,
    )
    .await?;
    let batch::NormalizedSelection {
        file_ids,
        folder_ids,
        ..
    } = resolved.selection;
    let payload = ArchiveCompressTaskPayload {
        file_ids,
        folder_ids,
        archive_name: resolved.archive_name,
        target_folder_id,
    };
    let display_name = format!("Compress {}", payload.archive_name);
    let task =
        create_drive_task::<ArchiveCompressHandler>(state, scope, &display_name, payload).await?;
    get_task_in_scope(state, scope, task.id()).await
}

async fn finish_archive_result(
    state: &PrimaryAppState,
    ctx: &TaskContext,
    stored: aster_drive_model::entities::file::Model,
    steps: &mut [TaskStepInfo],
    progress_total: i64,
) -> Result<ArchiveCompressTaskResult> {
    set_task_step_succeeded(
        steps,
        TASK_STEP_STORE_RESULT,
        Some("Archive is ready"),
        None,
        state
            .clock()
            .now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
                "a task progress update",
            ))?,
    )?;
    let result = ArchiveCompressTaskResult {
        target_file_id: stored.id,
        target_file_name: stored.name.clone(),
        target_folder_id: stored.folder_id,
        target_path: build_file_display_path(state.writer_db(), stored.folder_id, &stored.name)
            .await?,
    };
    ctx.progress(TaskProgress {
        current: progress_total,
        total: progress_total,
        text: Some(&format!("Archive ready: {}", stored.name)),
        steps: Some(steps),
    })
    .await?;
    Ok(result)
}
