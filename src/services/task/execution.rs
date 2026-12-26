//! The narrow views of a running task that Drive's blocking copy loops and
//! stream adapters check and report progress through.
//!
//! Forge's `TaskContext` implements both; unit tests that drive blocking helpers
//! without a database queue substitute [`TestTaskExecution`].
//! [`TaskExecution`] is object-safe (`&dyn TaskExecution`) for helpers shared
//! with non-task callers (streaming archive downloads pass no context);
//! [`TaskStopAware`] keeps the per-chunk shutdown listener unboxed for the copy
//! loops whose allocation budget is measured.

use std::future::Future;
use std::pin::Pin;

use aster_forge_tasks::{TaskContext, TaskProgress, TaskStop};

pub(super) trait TaskExecution: Send + Sync + 'static {
    fn task_id(&self) -> i64;
    fn ensure_active(&self) -> Result<(), TaskStop>;
    fn progress<'a>(
        &'a self,
        progress: TaskProgress<'a>,
    ) -> Pin<Box<dyn Future<Output = Result<(), TaskStop>> + Send + 'a>>;
}

impl TaskExecution for TaskContext {
    fn task_id(&self) -> i64 {
        TaskContext::task_id(self)
    }

    fn ensure_active(&self) -> Result<(), TaskStop> {
        TaskContext::ensure_active(self)
    }

    fn progress<'a>(
        &'a self,
        progress: TaskProgress<'a>,
    ) -> Pin<Box<dyn Future<Output = Result<(), TaskStop>> + Send + 'a>> {
        Box::pin(TaskContext::progress(self, progress))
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
    task_id: i64,
    stop: Option<TaskStop>,
}

#[cfg(test)]
impl TestTaskExecution {
    pub(super) const fn new(task_id: i64) -> Self {
        Self {
            task_id,
            stop: None,
        }
    }

    pub(super) const fn stopping(task_id: i64, stop: TaskStop) -> Self {
        Self {
            task_id,
            stop: Some(stop),
        }
    }
}

#[cfg(test)]
impl TaskExecution for TestTaskExecution {
    fn task_id(&self) -> i64 {
        self.task_id
    }

    fn ensure_active(&self) -> Result<(), TaskStop> {
        match self.stop {
            Some(stop) => Err(stop),
            None => Ok(()),
        }
    }

    fn progress<'a>(
        &'a self,
        _progress: TaskProgress<'a>,
    ) -> Pin<Box<dyn Future<Output = Result<(), TaskStop>> + Send + 'a>> {
        Box::pin(async { Ok(()) })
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
