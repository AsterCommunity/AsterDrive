//! 回收站后台任务。

use std::num::NonZeroU32;

use aster_forge_tasks::{
    TaskContext, TaskFailure, TaskHandler, TaskKind, TaskKindName, TaskLaneName, TaskProgress,
    TaskRun, TaskStepSpec, set_task_step_active, set_task_step_succeeded,
};

use crate::errors::{AsterError, Result};
use crate::runtime::{PrimaryAppState, TaskRuntimeState};
use crate::services::workspace::storage::WorkspaceStorageScope;

use super::retry::TaskRetryPolicy;
use super::steps::{TASK_STEP_PURGE_TRASH, TASK_STEP_WAITING};
use super::types::{TaskInfo, TrashPurgeAllTaskPayload, TrashPurgeAllTaskResult};
use super::{get_task_in_scope, task_scope};

pub(super) const TRASH_PURGE_STEPS: &[TaskStepSpec] = &[
    TaskStepSpec {
        key: TASK_STEP_WAITING,
        title: "Waiting",
    },
    TaskStepSpec {
        key: TASK_STEP_PURGE_TRASH,
        title: "Purge trash",
    },
];

pub(crate) struct TrashPurgeAllHandler {
    state: PrimaryAppState,
}

impl TrashPurgeAllHandler {
    pub(in crate::services::task) fn new(state: PrimaryAppState) -> Self {
        Self { state }
    }
}

impl TaskKind for TrashPurgeAllHandler {
    const KIND: TaskKindName = TaskKindName::new("trash_purge_all");
    const STEPS: &'static [TaskStepSpec] = TRASH_PURGE_STEPS;
    type Payload = TrashPurgeAllTaskPayload;
    type Output = TrashPurgeAllTaskResult;
}

impl TaskHandler for TrashPurgeAllHandler {
    const LANE: TaskLaneName = super::LANE_FALLBACK;
    const MAX_ATTEMPTS: NonZeroU32 = super::THREE_ATTEMPTS;
    type Error = AsterError;

    async fn run(
        &self,
        task: TaskRun<'_, Self::Payload>,
        ctx: &TaskContext,
    ) -> Result<Self::Output> {
        let state = &self.state;
        let view = task.task();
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
        ctx.ensure_active()?;
        set_task_step_active(
            &mut steps,
            TASK_STEP_PURGE_TRASH,
            Some("Purging trash contents"),
            None,
            at,
        )?;
        ctx.progress(TaskProgress {
            current: 0,
            total: 0,
            text: Some("Purging trash"),
            steps: Some(&steps),
        })
        .await?;

        let purge_summary = crate::services::files::trash::purge_all_in_scope_silent(
            state,
            scope,
            Some(ctx.clone()),
        )
        .await?;
        let purged = purge_summary.purged;
        let progress = i64::from(purged);
        set_task_step_succeeded(
            &mut steps,
            TASK_STEP_PURGE_TRASH,
            Some("Trash purged"),
            Some((progress, progress)),
            state
                .clock()
                .now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
                    "a task progress update",
                ))?,
        )?;
        let result = TrashPurgeAllTaskResult { purged };
        ctx.progress(TaskProgress {
            current: progress,
            total: progress,
            text: Some("Trash purged"),
            steps: Some(&steps),
        })
        .await?;
        crate::services::files::trash::publish_purge_all_storage_change(
            state,
            scope,
            &purge_summary,
        );
        Ok(result)
    }

    fn failure(&self, error: &AsterError) -> TaskFailure {
        TaskFailure::new(
            <super::retry::DefaultRetryPolicy as TaskRetryPolicy>::retry_class(error),
            error.code(),
            error,
        )
    }
}

pub(crate) async fn create_trash_purge_all_task_in_scope(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
) -> Result<TaskInfo> {
    crate::services::workspace::scope::authorize_workspace_on(
        state.writer_db(),
        scope,
        crate::services::workspace::scope::WorkspaceOperation::ReadMetadata,
        &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
    )
    .await?;
    let payload = TrashPurgeAllTaskPayload {};
    let task = aster_forge_db::transaction::with_transaction(state.writer_db(), async |txn| {
        crate::services::files::trash::coordination::lock_scope_on(txn, scope.into()).await?;
        super::enqueue::enqueue_drive_task_in_txn(
            state,
            txn,
            super::owner::TaskOwner::from_scope(scope),
            aster_forge_tasks::NewTask::<TrashPurgeAllHandler>::new("Empty trash", payload),
        )
        .await
    })
    .await?;
    TaskRuntimeState::task_queue(state).wake();
    tracing::debug!(
        task_id = task.0.id(),
        kind = task.0.kind(),
        event = "enqueue_committed",
        "background task enqueue committed"
    );
    get_task_in_scope(state, scope, task.0.id()).await
}
