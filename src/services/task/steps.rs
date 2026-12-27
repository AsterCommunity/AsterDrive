//! Stable step keys stored in a task's `steps_json`. Forge owns the step state
//! transitions (`set_task_step_*`) and the JSON snapshot.

use std::future::Future;

use aster_forge_db::transaction::TransactionRef;
use aster_forge_tasks::{
    TaskContext, TaskEnd, TaskFailure, TaskHandler, TaskKind, TaskKindName, TaskProgress, TaskRun,
    TaskStepSpec, TaskView, mark_active_step_failed,
};

use crate::errors::AsterError;

/// A Drive task handler that records the active step as failed before returning a handler error.
///
/// Forge's `TaskChange::Fail` keeps the stored steps; without this wrapper a failing archive,
/// media or maintenance task leaves its active step `active` forever. Queue stops (lease loss,
/// shutdown, cancellation) keep Forge's own handling and do not rewrite steps.
pub(crate) struct StepFailureReporting<H> {
    state: crate::runtime::PrimaryAppState,
    inner: H,
}

impl<H> StepFailureReporting<H> {
    pub(crate) const fn new(state: crate::runtime::PrimaryAppState, inner: H) -> Self {
        Self { state, inner }
    }
}

impl<H: TaskHandler<Error = AsterError>> TaskKind for StepFailureReporting<H> {
    const KIND: TaskKindName = H::KIND;
    const STEPS: &'static [TaskStepSpec] = H::STEPS;
    type Payload = H::Payload;
    type Output = H::Output;
}

impl<H: TaskHandler<Error = AsterError>> TaskHandler for StepFailureReporting<H> {
    const LANE: aster_forge_tasks::TaskLaneName = H::LANE;
    const MAX_ATTEMPTS: std::num::NonZeroU32 = H::MAX_ATTEMPTS;
    type Error = AsterError;

    fn run(
        &self,
        task: TaskRun<'_, Self::Payload>,
        ctx: &TaskContext,
    ) -> impl Future<Output = Result<Self::Output, Self::Error>> + Send {
        let view = task.task().clone();
        async move {
            match self.inner.run(task, ctx).await {
                Ok(output) => Ok(output),
                Err(error) => {
                    if error.task_stop().is_none() {
                        // The handler's own progress writes persist its active step; read the
                        // stored task back so the failed step is the one actually running.
                        let fresh = self.state.task_queue().find(view.id()).await.ok().flatten();
                        let latest = fresh.as_ref().unwrap_or(&view);
                        if let Ok(mut steps) = latest.steps() {
                            let now = self
                                .state
                                .clock()
                                .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)
                                .map_err(|clock_error| {
                                    AsterError::internal_error(clock_error.to_string())
                                })?;
                            mark_active_step_failed(&mut steps, Some(&error.to_string()), now);
                            let (current, total) = latest.progress();
                            ctx.progress(TaskProgress {
                                current,
                                total,
                                text: latest.status_text(),
                                steps: Some(&steps),
                            })
                            .await
                            .map_err(AsterError::from)?;
                        }
                    }
                    Err(error)
                }
            }
        }
    }

    fn failure(&self, error: &Self::Error) -> TaskFailure {
        self.inner.failure(error)
    }

    fn on_finished_in(
        &self,
        txn: TransactionRef<'_>,
        task: &TaskView,
        end: TaskEnd<'_, Self::Output>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send {
        self.inner.on_finished_in(txn, task, end)
    }
}

pub(super) const TASK_STEP_WAITING: &str = "waiting";
pub(super) const TASK_STEP_PREPARE_SOURCES: &str = "prepare_sources";
pub(super) const TASK_STEP_BUILD_ARCHIVE: &str = "build_archive";
pub(super) const TASK_STEP_STORE_RESULT: &str = "store_result";
pub(super) const TASK_STEP_VALIDATE_SOURCE: &str = "validate_source";
pub(super) const TASK_STEP_DOWNLOAD_SOURCE: &str = "download_source";
pub(super) const TASK_STEP_VERIFY_SOURCE: &str = "verify_source";
pub(super) const TASK_STEP_EXTRACT_ARCHIVE: &str = "extract_archive";
pub(super) const TASK_STEP_IMPORT_RESULT: &str = "import_result";
pub(super) const TASK_STEP_SCAN_ARCHIVE: &str = "scan_archive";
pub(super) const TASK_STEP_PERSIST_MANIFEST: &str = "persist_manifest";
pub(super) const TASK_STEP_INSPECT_SOURCE: &str = "inspect_source";
pub(super) const TASK_STEP_RENDER_THUMBNAIL: &str = "render_thumbnail";
pub(super) const TASK_STEP_PERSIST_THUMBNAIL: &str = "persist_thumbnail";
pub(super) const TASK_STEP_EXTRACT_METADATA: &str = "extract_metadata";
pub(super) const TASK_STEP_PERSIST_METADATA: &str = "persist_metadata";
pub(super) const TASK_STEP_CLEANUP_OBJECTS: &str = "cleanup_objects";
pub(super) const TASK_STEP_PURGE_TRASH: &str = "purge_trash";
pub(super) const TASK_STEP_FOLDER_TREE: &str = "folder_tree";
pub(super) const TASK_STEP_SCAN_BLOBS: &str = "scan_blobs";
pub(super) const TASK_STEP_MIGRATE_BLOBS: &str = "migrate_blobs";
pub(super) const TASK_STEP_PURGE_FILES: &str = "purge_files";
pub(super) const TASK_STEP_CHECK_BLOBS: &str = "check_blobs";
pub(super) const TASK_STEP_RECONCILE_REFS: &str = "reconcile_refs";
pub(super) const TASK_STEP_FINISH: &str = "finish";
