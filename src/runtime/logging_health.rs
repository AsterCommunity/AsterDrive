//! Process log-sink health reading shared by readiness probes and diagnostics checks.

use std::sync::{Arc, Mutex};

use aster_forge_logging::SinkHealth;

/// Reads the cumulative log-sink counters from the process logging guard.
///
/// The guard exists only after logging is initialized in the process entrypoint, so the runtime
/// state carries this reader instead of a process-wide static and tests can inject their own.
#[derive(Clone)]
pub struct LoggingHealth(Arc<dyn Fn() -> SinkHealth + Send + Sync>);

impl LoggingHealth {
    /// Builds a reader from the closure that reads the process guard's counters.
    #[must_use = "a logging health reader does nothing unless stored on the runtime state"]
    pub fn new(reader: impl Fn() -> SinkHealth + Send + Sync + 'static) -> Self {
        Self(Arc::new(reader))
    }

    /// Reads the current cumulative dropped-line and refused-write counters.
    #[must_use]
    pub fn read(&self) -> SinkHealth {
        (self.0)()
    }
}

impl Default for LoggingHealth {
    fn default() -> Self {
        Self::new(SinkHealth::default)
    }
}

/// Previous log-sink counters the diagnostics check diffs against across runs.
pub type LoggingSinkBaseline = Arc<Mutex<SinkHealth>>;

/// Runtime state carrying the process log outputs' health reader and diagnostics baseline.
pub trait LoggingHealthRuntimeState {
    /// Reads the process log outputs' cumulative dropped-line and refused-write counters.
    fn logging_health(&self) -> &LoggingHealth;

    /// Previous log-sink counters the diagnostics check diffs against.
    fn logging_sink_baseline(&self) -> &LoggingSinkBaseline;
}

impl LoggingHealthRuntimeState for crate::runtime::PrimaryAppState {
    fn logging_health(&self) -> &LoggingHealth {
        &self.logging_health
    }

    fn logging_sink_baseline(&self) -> &LoggingSinkBaseline {
        &self.logging_sink_baseline
    }
}

impl LoggingHealthRuntimeState for crate::runtime::FollowerAppState {
    fn logging_health(&self) -> &LoggingHealth {
        &self.logging_health
    }

    fn logging_sink_baseline(&self) -> &LoggingSinkBaseline {
        &self.logging_sink_baseline
    }
}
