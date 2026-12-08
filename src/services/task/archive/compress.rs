//! 归档任务子模块：`compress`。

use aster_forge_db::clock::WaitBound;
use aster_forge_tasks::TaskExecutionContext;
use std::path::Path;

use aster_forge_tasks::{TaskStepInfo, set_task_step_active, set_task_step_succeeded};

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
        cleanup_task_temp_dir_for_lease, create_typed_task_record, get_task_in_scope,
        mark_task_progress, mark_task_succeeded,
        spec::{self, ArchiveCompressTask, decode_payload_as},
        steps::{
            TASK_STEP_BUILD_ARCHIVE, TASK_STEP_PREPARE_SOURCES, TASK_STEP_STORE_RESULT,
            TASK_STEP_WAITING, parse_task_steps_json,
        },
        task_scope,
        types::{
            ArchiveCompressTaskPayload, ArchiveCompressTaskResult, CreateArchiveCompressTaskParams,
            CreateArchiveTaskParams, TaskInfo,
        },
        update_task_progress_db,
    },
    workspace::storage::{self, WorkspaceStorageScope},
};
use aster_drive_model::entities::background_task;

const EMIT_ARCHIVE_STORAGE_EVENT: bool = true;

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
        create_typed_task_record::<ArchiveCompressTask>(state, scope, &display_name, &payload)
            .await?;
    get_task_in_scope(state, scope, task.id).await
}

pub(super) async fn process_archive_compress_task(
    state: &PrimaryAppState,
    task: &background_task::Model,
    context: TaskExecutionContext,
) -> Result<()> {
    let clock = &state.forge_stores.clock;
    let lease_guard = context.lease_guard().clone();
    context.ensure_active()?;
    let publication =
        crate::db::repository::task_resource_publication_repo::TaskResourcePublication::new(
            lease_guard.lease(),
            "archive",
        );
    if let Some(stored) = publication.find_file(state.writer_db()).await? {
        crate::services::events::storage_change::publish(
            state,
            crate::services::events::storage_change::StorageChangeEvent::new(
                crate::services::events::storage_change::StorageChangeKind::FileCreated,
                task_scope(task)?,
                vec![stored.id],
                vec![],
                vec![stored.folder_id],
            )
            .with_quota_refresh(),
        );
        let mut steps = parse_task_steps_json(task.steps_json.as_ref().map(|raw| raw.as_ref()))?;
        for step in [
            TASK_STEP_WAITING,
            TASK_STEP_PREPARE_SOURCES,
            TASK_STEP_BUILD_ARCHIVE,
        ] {
            set_task_step_succeeded(
                &mut steps,
                step,
                Some("Archive is ready"),
                None,
                clock.now_unlocked(WaitBound::NoLock)?,
            )?;
        }
        return finish_archive_result(
            state,
            &lease_guard,
            stored,
            &mut steps,
            task.progress_total.max(0),
        )
        .await;
    }

    let result = async {
        let scope = task_scope(task)?;
        let payload = decode_payload_as::<ArchiveCompressTask>(task)?;
        let mut steps = parse_task_steps_json(task.steps_json.as_ref().map(|raw| raw.as_ref()))?;
        set_task_step_succeeded(
            &mut steps,
            TASK_STEP_WAITING,
            Some("Worker claimed task"),
            None,
            clock.now_unlocked(WaitBound::NoLock)?,
        )?;
        set_task_step_active(
            &mut steps,
            TASK_STEP_PREPARE_SOURCES,
            Some("Validating archive selection"),
            None,
            clock.now_unlocked(WaitBound::NoLock)?,
        )?;
        mark_task_progress(
            state,
            &lease_guard,
            0,
            0,
            Some("Validating archive selection"),
            &steps,
        )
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
        set_task_step_succeeded(
            &mut steps,
            TASK_STEP_PREPARE_SOURCES,
            Some("Archive sources are ready"),
            None,
            clock.now_unlocked(WaitBound::NoLock)?,
        )?;
        set_task_step_active(
            &mut steps,
            TASK_STEP_BUILD_ARCHIVE,
            Some("Packing archive"),
            Some((0, progress_total)),
            clock.now_unlocked(WaitBound::NoLock)?,
        )?;
        mark_task_progress(
            state,
            &lease_guard,
            0,
            progress_total,
            Some("Preparing archive"),
            &steps,
        )
        .await?;

        let task_temp_dir = aster_forge_tasks::prepare_task_temp_dir_in_root(
            &state.config().server.temp_dir,
            lease_guard.lease(),
        )
        .await?;
        let archive_temp_path = Path::new(&task_temp_dir).join(&payload.archive_name);
        let archive_temp_path_string = archive_temp_path.to_string_lossy().into_owned();
        let archive_temp_path_for_worker = archive_temp_path.clone();
        let handle = tokio::runtime::Handle::current();
        let db = state.writer_db().clone();
        let driver_registry = state.driver_registry().clone();
        let policy_snapshot = state.policy_snapshot().clone();
        let context_for_worker = context.clone();
        let steps_for_worker = steps.clone();
        let clock_for_worker = state.forge_stores.clock.clone();

        let (archive_size, mut steps) =
            tokio::task::spawn_blocking(move || -> Result<(i64, Vec<TaskStepInfo>)> {
                let file = std::fs::File::create(&archive_temp_path_for_worker).map_aster_err_ctx(
                    "create archive temp file",
                    AsterError::storage_driver_error,
                )?;
                let writer = std::io::BufWriter::new(file);
                let mut steps = steps_for_worker;
                let clock = &clock_for_worker;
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
                            clock.now_unlocked(WaitBound::NoLock)?,
                        )?;
                        handle.block_on(async {
                            update_task_progress_db(
                                &db,
                                context_for_worker.lease_guard(),
                                current,
                                progress_total,
                                Some(&status_text),
                                &steps, clock,
                            )
                            .await
                        })
                    },
                )?;
                set_task_step_succeeded(
                    &mut steps,
                    TASK_STEP_BUILD_ARCHIVE,
                    Some("Archive file created"),
                    Some((progress_total, progress_total)),
                    clock.now_unlocked(WaitBound::NoLock)?,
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

        context.ensure_active()?;
        set_task_step_active(
            &mut steps,
            TASK_STEP_STORE_RESULT,
            Some("Saving archive to workspace"),
            None,
            clock.now_unlocked(WaitBound::NoLock)?,
        )?;
        mark_task_progress(
            state,
            &lease_guard,
            progress_total,
            progress_total,
            Some("Saving archive"),
            &steps,
        )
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
                        lease_guard.lease(),
                        "archive",
                    ),
                ),
                operation_context: storage::StorageOperationContext::new(context.clone()),
                ..Default::default()
            },
            storage::NewFileMode::ResolveUnique,
            EMIT_ARCHIVE_STORAGE_EVENT,
        )
        .await?;
        cleanup_task_temp_dir_for_lease(&[&state.config().server.temp_dir], lease_guard.lease()).await?;
        finish_archive_result(state, &lease_guard, stored, &mut steps, progress_total).await
    }
    .await;

    if result.is_err()
        && let Err(cleanup_error) =
            cleanup_task_temp_dir_for_lease(&[&state.config().server.temp_dir], lease_guard.lease())
                .await
    {
        tracing::warn!(
            task_id = task.id,
            "failed to cleanup archive compress temp dir after error: {cleanup_error}"
        );
    }
    result
}

async fn finish_archive_result(
    state: &PrimaryAppState,
    lease_guard: &aster_forge_tasks::TaskLeaseGuard,
    stored: aster_drive_model::entities::file::Model,
    steps: &mut [TaskStepInfo],
    progress_total: i64,
) -> Result<()> {
    let clock = &state.forge_stores.clock;
    set_task_step_succeeded(
        steps,
        TASK_STEP_STORE_RESULT,
        Some("Archive is ready"),
        None,
        clock.now_unlocked(WaitBound::NoLock)?,
    )?;
    let result = ArchiveCompressTaskResult {
        target_file_id: stored.id,
        target_file_name: stored.name.clone(),
        target_folder_id: stored.folder_id,
        target_path: build_file_display_path(state.writer_db(), stored.folder_id, &stored.name)
            .await?,
    };
    let result_json = spec::serialize_result::<ArchiveCompressTask>(&result)?;
    mark_task_succeeded(
        state,
        lease_guard,
        Some(&result_json),
        progress_total,
        progress_total,
        Some(&format!("Archive ready: {}", stored.name)),
        steps,
    )
    .await
}
