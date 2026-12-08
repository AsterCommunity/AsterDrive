//! 回收站后台任务。

use crate::errors::Result;
use crate::runtime::{PrimaryAppState, TaskRuntimeState};
use crate::services::workspace::storage::WorkspaceStorageScope;
use aster_drive_model::entities::background_task;
use aster_forge_db::clock::WaitBound;
use aster_forge_tasks::TaskExecutionContext;
use aster_forge_tasks::{set_task_step_active, set_task_step_succeeded};

use super::spec::{self, TrashPurgeAllTask, decode_payload_as};
use super::steps::{TASK_STEP_PURGE_TRASH, TASK_STEP_WAITING, parse_task_steps_json};
use super::types::{TaskInfo, TrashPurgeAllTaskPayload, TrashPurgeAllTaskResult};
use super::{
    TypedTaskCreate, insert_typed_task_record, mark_task_progress, mark_task_succeeded, task_scope,
};

pub(crate) async fn create_trash_purge_all_task_in_scope(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
) -> Result<TaskInfo> {
    crate::services::workspace::scope::authorize_workspace_on(
        state.writer_db(),
        scope,
        crate::services::workspace::scope::WorkspaceOperation::ReadMetadata,
        &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
        &state.forge_stores.clock,
    )
    .await?;
    let payload = TrashPurgeAllTaskPayload {};
    let task = aster_forge_db::transaction::with_transaction(state.writer_db(), async |txn| {
        let scope_lock = crate::services::files::trash::coordination::lock_scope_on(
            txn,
            scope.into(),
            &state.forge_stores.clock,
        )
        .await?;
        insert_typed_task_record(
            state,
            txn,
            TypedTaskCreate::<TrashPurgeAllTask>::new(
                "Empty trash",
                payload,
                state.forge_stores.clock.now(&scope_lock)?,
            )
            .in_scope(scope),
        )
        .await
    })
    .await?;
    tracing::debug!(
        task_id = task.id,
        kind = task.kind.as_str(),
        event = "enqueue_committed",
        "background task enqueue committed"
    );
    state.task_wakeup().notify();
    super::get_task_in_scope(state, scope, task.id).await
}

pub(super) async fn process_trash_purge_all_task(
    state: &PrimaryAppState,
    task: &background_task::Model,
    context: TaskExecutionContext,
) -> Result<()> {
    let clock = &state.forge_stores.clock;
    let lease_guard = context.lease_guard().clone();
    let scope = task_scope(task)?;
    let _payload = decode_payload_as::<TrashPurgeAllTask>(task)?;
    let mut steps = parse_task_steps_json(task.steps_json.as_ref().map(|raw| raw.as_ref()))?;
    set_task_step_succeeded(
        &mut steps,
        TASK_STEP_WAITING,
        Some("Worker claimed task"),
        None,
        clock.now_unlocked(WaitBound::NoLock)?,
    )?;
    context.ensure_active()?;
    set_task_step_active(
        &mut steps,
        TASK_STEP_PURGE_TRASH,
        Some("Purging trash contents"),
        None,
        clock.now_unlocked(WaitBound::NoLock)?,
    )?;
    mark_task_progress(state, &lease_guard, 0, 0, Some("Purging trash"), &steps).await?;

    let purge_summary = crate::services::files::trash::purge_all_in_scope_silent(
        state,
        scope,
        Some(lease_guard.lease()),
    )
    .await?;
    let purged = purge_summary.purged;
    let progress = i64::from(purged);
    set_task_step_succeeded(
        &mut steps,
        TASK_STEP_PURGE_TRASH,
        Some("Trash purged"),
        Some((progress, progress)),
        clock.now_unlocked(WaitBound::NoLock)?,
    )?;
    let result_json =
        spec::serialize_result::<TrashPurgeAllTask>(&TrashPurgeAllTaskResult { purged })?;
    mark_task_succeeded(
        state,
        &lease_guard,
        Some(&result_json),
        progress,
        progress,
        Some("Trash purged"),
        &steps,
    )
    .await?;
    crate::services::files::trash::publish_purge_all_storage_change(state, scope, &purge_summary);
    Ok(())
}
