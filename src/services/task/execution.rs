//! The narrow views of a running task that Drive's blocking copy loops and
//! stream adapters check for cancellation.
//!
//! Forge's `TaskContext` implements both; unit tests that drive blocking helpers
//! without a database queue substitute [`TestTaskExecution`].
//! [`TaskExecution`] is object-safe (`&dyn TaskExecution`) for helpers shared
//! with non-task callers (streaming archive downloads pass no context);
//! [`TaskStopAware`] keeps the per-chunk shutdown listener unboxed for the copy
//! loops whose allocation budget is measured.

use aster_forge_tasks::{TaskContext, TaskStop};

pub(super) trait TaskExecution: Send + Sync + 'static {
    fn ensure_active(&self) -> Result<(), TaskStop>;
}

impl TaskExecution for TaskContext {
    fn ensure_active(&self) -> Result<(), TaskStop> {
        TaskContext::ensure_active(self)
    }
}

/// Cooperative stop checks used by Drive's copy loops: a shutdown signal or a
/// lost lease ends the loop.
pub(super) trait TaskStopAware: Send + Sync {
    fn ensure_active(&self) -> Result<(), TaskStop>;
    fn stop_requested(&self) -> impl Future<Output = TaskStop> + Send;
}

impl TaskStopAware for TaskContext {
    fn ensure_active(&self) -> Result<(), TaskStop> {
        TaskContext::ensure_active(self)
    }

    fn stop_requested(&self) -> impl Future<Output = TaskStop> + Send {
        TaskContext::stop_requested(self)
    }
}

/// A task context stub for unit tests of blocking helpers: active unless it was
/// created stopping, records progress, and never reports a shutdown request.
#[cfg(test)]
#[derive(Clone)]
pub(super) struct TestTaskExecution {
    stop: Option<TaskStop>,
}

#[cfg(test)]
impl TestTaskExecution {
    pub(super) const fn new(_task_id: i64) -> Self {
        Self { stop: None }
    }

    pub(super) const fn stopping(_task_id: i64, stop: TaskStop) -> Self {
        Self { stop: Some(stop) }
    }
}

#[cfg(test)]
impl TaskExecution for TestTaskExecution {
    fn ensure_active(&self) -> Result<(), TaskStop> {
        match self.stop {
            Some(stop) => Err(stop),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
impl TaskStopAware for TestTaskExecution {
    fn ensure_active(&self) -> Result<(), TaskStop> {
        match self.stop {
            Some(stop) => Err(stop),
            None => Ok(()),
        }
    }

    fn stop_requested(&self) -> impl Future<Output = TaskStop> + Send {
        std::future::pending()
    }
}
