//! 服务模块：`ops::health`。

use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::errors::{AsterError, Result};
use crate::runtime::{
    FollowerRuntimeState, LoggingHealth, LoggingHealthRuntimeState, LoggingSinkBaseline,
    RemoteProtocolRuntimeState, SharedRuntimeState,
};
use crate::services::remote::remote_node;
use aster_forge_audit::{AuditWriter, AuditWriterCheckpoint};
use aster_forge_runtime::{
    BufferedWriterState, DatabaseHealthComponent, HealthCheckOptions, HealthCheckScope,
    HealthCheckScopes, HealthComponentReport, HealthStatus, RuntimeComponentBundle,
    RuntimeComponentKind, RuntimeComponentRegistry, SystemHealthReport,
};

const REMOTE_NODES_HEALTH_COMPONENT: &str = "remote_nodes";
/// Health-report name of the audit writer check, matching the runtime assembly's audit
/// component identity.
pub const AUDIT_HEALTH_CHECK: &str = aster_forge_audit::AUDIT_COMPONENT;
const AUDIT_HEALTH_CHECK_TIMEOUT: Duration = Duration::from_secs(5);
/// Health-report name of the process log outputs' check.
pub const LOGGING_HEALTH_CHECK: &str = "logging";
const LOGGING_HEALTH_CHECK_TIMEOUT: Duration = Duration::from_secs(5);

/// Readiness probe for a primary process: deployment topology, system setup
/// state, and the system default storage policy's driver must all be usable.
pub async fn check_primary_ready<S: SharedRuntimeState>(
    state: &S,
) -> Result<crate::services::system_setup::SystemSetupState> {
    crate::services::ops::deployment::validate_primary_topology(
        state.driver_registry().connectors(),
        state.reader_db(),
        state.config(),
    )
    .await?;
    let setup_state = crate::services::system_setup::state(state.writer_db()).await?;
    if !setup_state.is_ready() {
        return Ok(setup_state);
    }
    let policy = state
        .policy_snapshot()
        .system_default_policy()
        .ok_or_else(|| {
            AsterError::storage_policy_not_found("system default storage policy not found")
        })?;
    let driver = state.driver_registry().get_driver(&policy)?;
    driver.readiness_check().await?;
    Ok(setup_state)
}

/// Disabled bindings are intentionally offline and do not participate in readiness.
/// A newly started process must observe successful communication before becoming ready.
pub async fn check_follower_ready<S: FollowerRuntimeState>(state: &S) -> Result<&'static str> {
    let bindings = crate::db::repository::master_binding_repo::find_all(state.writer_db()).await?;
    let enabled: Vec<_> = bindings
        .iter()
        .filter(|binding| binding.is_enabled)
        .collect();
    if enabled.is_empty() {
        tracing::debug!(
            status = "needs_binding",
            "follower awaiting an enabled master binding"
        );
        return Ok("needs_binding");
    }
    let configured_max_age = state
        .config()
        .server
        .follower
        .master_readiness_timeout_secs
        .get();
    let effective_max_age = configured_max_age
        .max(crate::config::node_mode::follower_master_readiness_min_secs(bindings.len()));
    let max_age = std::time::Duration::from_secs(effective_max_age);
    for binding in enabled {
        if !state.binding_health().is_fresh(binding.id, max_age) {
            return Err(crate::errors::storage_driver_error(
                aster_drive_storage::StorageErrorKind::Transient,
                format!(
                    "master communication unavailable or stale for binding {}",
                    binding.id
                ),
            ));
        }
    }
    Ok("ready")
}

/// Runs the primary diagnostics health checks (database, cache, audit writer, log outputs,
/// remote nodes) and records the resulting report in metrics.
pub async fn run_primary_system_health_checks<S>(state: &S) -> SystemHealthReport
where
    S: RemoteProtocolRuntimeState + LoggingHealthRuntimeState + Clone + Send + Sync + 'static,
{
    tracing::debug!("running primary system health checks");
    let mut registry = RuntimeComponentRegistry::new();
    registry.register_bundle(primary_health_component(state.clone()));
    let report = registry.run_health(HealthCheckScope::Diagnostics).await;
    aster_drive_metrics::record_health_report(
        state.metrics(),
        HealthCheckScope::Diagnostics,
        &report,
    );
    tracing::debug!(
        component_count = report.components.len(),
        unhealthy_count = report
            .components
            .iter()
            .filter(|component| matches!(component.status, HealthStatus::Unhealthy))
            .count(),
        degraded_count = report
            .components
            .iter()
            .filter(|component| matches!(component.status, HealthStatus::Degraded))
            .count(),
        "completed primary system health checks"
    );
    report
}

/// Builds the primary instance's health component bundle: the Forge database and cache probes,
/// the audit writer's refusal/failure health check, the process log outputs' counters, and the
/// product-level remote node diagnostics component.
pub fn primary_health_component<S>(state: S) -> impl RuntimeComponentBundle + use<S>
where
    S: RemoteProtocolRuntimeState + LoggingHealthRuntimeState + Clone + Send + Sync + 'static,
{
    let database = DatabaseHealthComponent::new(state.writer_db().clone());
    let cache = aster_forge_cache::CacheHealthComponent::new(state.cache().clone());
    let audit_writer = AuditWriterHealthComponent::new(
        state.audit_writer().clone(),
        state.audit_health_checkpoint().clone(),
    );
    let logging = LoggingHealthComponent::new(
        state.logging_health().clone(),
        state.logging_sink_baseline().clone(),
    );

    move |registry: &mut RuntimeComponentRegistry| {
        registry
            .register_bundle(database)
            .register_bundle(cache)
            .register_bundle(audit_writer)
            .register_bundle(logging);
        registry
            .component(REMOTE_NODES_HEALTH_COMPONENT)
            .kind(RuntimeComponentKind::Product)
            .health(
                REMOTE_NODES_HEALTH_COMPONENT,
                HealthCheckOptions::required(None).with_scopes(HealthCheckScopes::diagnostics()),
                move || {
                    let state = state.clone();
                    async move { check_remote_nodes_component(&state).await }
                },
            );
    }
}

/// The diagnostics bundle for the product's audit writer: one `audit` health check that
/// reports the writer's cumulative counters and degrades while admission refusals or lane
/// failures keep happening since the previous run.
#[must_use = "a component does nothing until it is registered"]
pub struct AuditWriterHealthComponent {
    writer: Arc<AuditWriter>,
    checkpoint: Arc<Mutex<AuditWriterCheckpoint>>,
}

impl AuditWriterHealthComponent {
    /// Builds the audit writer health check from the process's writer and the checkpoint the
    /// runtime state carries across diagnostics runs.
    pub const fn new(
        writer: Arc<AuditWriter>,
        checkpoint: Arc<Mutex<AuditWriterCheckpoint>>,
    ) -> Self {
        Self { writer, checkpoint }
    }
}

impl RuntimeComponentBundle for AuditWriterHealthComponent {
    fn register(
        self,
        registry: &mut RuntimeComponentRegistry,
        _: aster_forge_runtime::Registration,
    ) {
        // The checkpoint lives on the runtime state, not in this registration: every
        // diagnostics run rebuilds the registry and must advance the same baseline.
        registry
            .component(AUDIT_HEALTH_CHECK)
            .kind(RuntimeComponentKind::Product)
            .health(
                AUDIT_HEALTH_CHECK,
                HealthCheckOptions::required(Some(AUDIT_HEALTH_CHECK_TIMEOUT))
                    .with_scopes(HealthCheckScopes::diagnostics()),
                move || {
                    let writer = Arc::clone(&self.writer);
                    let checkpoint = Arc::clone(&self.checkpoint);
                    async move { audit_writer_health_report(&writer, &checkpoint) }
                },
            );
    }
}

/// Builds the `audit` report from the writer's own counters. The component degrades while
/// admission refusals keep happening (captured through the delta since the held checkpoint),
/// the writer stopped, or either write lane is failing, and recovers once they stop; the
/// cumulative counters stay named in the message.
fn audit_writer_health_report(
    writer: &AuditWriter,
    checkpoint: &Mutex<AuditWriterCheckpoint>,
) -> HealthComponentReport {
    let snapshot = writer.snapshot();
    let buffered = &snapshot.writer;
    let refusals = snapshot.refusals();
    let message = format!(
        "persisted {}, queued {}, refused_full {}, refused_not_running {}{}{}",
        buffered.persisted,
        buffered.queued,
        refusals.full,
        refusals.not_running,
        if refusals.invalid > 0 {
            format!(", refused_invalid {}", refusals.invalid)
        } else {
            String::new()
        },
        if refusals.clock > 0 {
            format!(", refused_clock {}", refusals.clock)
        } else {
            String::new()
        },
    );

    let delta = {
        let mut checkpoint = checkpoint
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        writer.snapshot_since(&mut checkpoint)
    };
    let refusals_grew = delta.refused.any();
    let degraded = delta.state == BufferedWriterState::Stopped
        || refusals_grew
        || delta.batch_failure.is_some()
        || delta.direct_failure.is_some();
    if degraded {
        return HealthComponentReport::degraded(AUDIT_HEALTH_CHECK, message);
    }
    HealthComponentReport::healthy(AUDIT_HEALTH_CHECK, message)
}

/// The diagnostics bundle for the process log outputs: one `logging` health check that reports
/// the cumulative dropped-line and refused-write counters and degrades while either grows since
/// the previous run. Readiness checks the cumulative counters directly; this component never
/// gates readiness.
#[must_use = "a component does nothing until it is registered"]
pub struct LoggingHealthComponent {
    health: LoggingHealth,
    baseline: LoggingSinkBaseline,
}

impl LoggingHealthComponent {
    /// Builds the logging health check from the reader of the process guard's counters and the
    /// baseline the runtime state carries across diagnostics runs.
    pub const fn new(health: LoggingHealth, baseline: LoggingSinkBaseline) -> Self {
        Self { health, baseline }
    }
}

impl RuntimeComponentBundle for LoggingHealthComponent {
    fn register(
        self,
        registry: &mut RuntimeComponentRegistry,
        _: aster_forge_runtime::Registration,
    ) {
        // The baseline lives on the runtime state, not in this registration: every diagnostics
        // run rebuilds the registry and must compare against the previous run's counters.
        registry
            .component(LOGGING_HEALTH_CHECK)
            .kind(RuntimeComponentKind::Product)
            .health(
                LOGGING_HEALTH_CHECK,
                HealthCheckOptions::required(Some(LOGGING_HEALTH_CHECK_TIMEOUT))
                    .with_scopes(HealthCheckScopes::diagnostics()),
                move || {
                    let health = self.health.clone();
                    let baseline = Arc::clone(&self.baseline);
                    async move { logging_health_report(&health, &baseline) }
                },
            );
    }
}

/// Builds the `logging` report from the guard's cumulative counters: the component degrades on
/// growth since the previous check and recovers once no further line is lost, while the
/// cumulative counters stay named either way.
fn logging_health_report(
    health: &LoggingHealth,
    baseline: &Mutex<aster_forge_logging::SinkHealth>,
) -> HealthComponentReport {
    let sink = health.read();
    let grew = {
        let mut baseline = baseline
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let grew = sink.dropped_lines > baseline.dropped_lines
            || sink.write_errors > baseline.write_errors;
        *baseline = sink;
        grew
    };
    let message = format!(
        "dropped_lines {}, write_errors {}",
        sink.dropped_lines, sink.write_errors
    );
    if grew {
        HealthComponentReport::degraded(LOGGING_HEALTH_CHECK, message)
    } else {
        HealthComponentReport::healthy(LOGGING_HEALTH_CHECK, message)
    }
}

async fn check_remote_nodes_component<S: RemoteProtocolRuntimeState>(
    state: &S,
) -> HealthComponentReport {
    match remote_node::run_health_tests(state).await {
        Ok(stats) => {
            let message = if stats.checked > 0 {
                format!(
                    "checked {} remote nodes: {} healthy, {} failed, {} skipped",
                    stats.checked, stats.healthy, stats.failed, stats.skipped
                )
            } else {
                format!(
                    "no eligible remote nodes checked, {} skipped",
                    stats.skipped
                )
            };
            let report = if stats.failed > 0 {
                HealthComponentReport::unhealthy(REMOTE_NODES_HEALTH_COMPONENT, message)
            } else {
                HealthComponentReport::healthy(REMOTE_NODES_HEALTH_COMPONENT, message)
            };

            report
                .with_detail("checked", stats.checked)
                .with_detail("healthy", stats.healthy)
                .with_detail("failed", stats.failed)
                .with_detail("skipped", stats.skipped)
        }
        Err(error) => HealthComponentReport::unhealthy(
            REMOTE_NODES_HEALTH_COMPONENT,
            format!("remote node health tests failed: {error}"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::{HealthComponentReport, HealthStatus, primary_health_component};
    use aster_forge_runtime::{HealthCheckScope, HealthComponentDetailValue};
    use std::sync::{Arc, Mutex};

    #[tokio::test]
    async fn primary_health_component_registers_complete_drive_diagnostics() {
        let state = crate::runtime::tasks::test_support::setup_primary_state().await;
        let mut registry = aster_forge_runtime::RuntimeComponentRegistry::new();
        registry.register_bundle(primary_health_component(state.get_ref().clone()));

        let component_names = registry
            .descriptors()
            .iter()
            .map(|component| component.name)
            .collect::<Vec<_>>();
        assert_eq!(
            component_names,
            vec!["database", "cache", "audit", "logging", "remote_nodes"]
        );

        let report = registry.run_health(HealthCheckScope::Diagnostics).await;
        assert_eq!(report.status(), HealthStatus::Healthy);
        assert_eq!(report.components.len(), 5);
        let logging = report
            .components
            .iter()
            .find(|component| component.name == "logging")
            .expect("logging health component should run");
        assert!(
            logging.message.contains("dropped_lines 0")
                && logging.message.contains("write_errors 0"),
            "the log sink counters stay readable when healthy: {}",
            logging.message
        );
        let remote_nodes = report
            .components
            .iter()
            .find(|component| component.name == "remote_nodes")
            .expect("remote node health component should run");
        assert_eq!(
            remote_nodes.detail("checked"),
            Some(&HealthComponentDetailValue::Unsigned(0))
        );
        assert_eq!(
            remote_nodes.detail("skipped"),
            Some(&HealthComponentDetailValue::Unsigned(0))
        );
    }

    #[tokio::test]
    async fn audit_health_check_degrades_on_refusal_and_recovers() {
        use crate::runtime::SharedRuntimeState as _;
        use aster_forge_audit::AuditLogDraft;

        async fn run_health(
            state: actix_web::web::Data<crate::runtime::PrimaryAppState>,
        ) -> HealthComponentReport {
            let mut registry = aster_forge_runtime::RuntimeComponentRegistry::new();
            registry.register_bundle(primary_health_component(state.get_ref().clone()));
            let report = registry
                .run_health(aster_forge_runtime::HealthCheckScope::Diagnostics)
                .await;
            report
                .components
                .into_iter()
                .find(|component| component.name == super::AUDIT_HEALTH_CHECK)
                .expect("audit health component should run")
        }

        let state = crate::runtime::tasks::test_support::setup_primary_state().await;

        assert_eq!(
            run_health(state.clone()).await.status,
            HealthStatus::Healthy
        );

        state.audit_writer().begin_drain();
        state
            .audit_writer()
            .record(AuditLogDraft {
                user_id: 0,
                action: "server_shutdown".into(),
                entity_type: "system".into(),
                entity_id: None,
                entity_name: None,
                details: None,
                ip_address: None,
                user_agent: None,
            })
            .await
            .expect_err("a record after begin_drain is refused as NotRunning");
        let degraded = run_health(state.clone()).await;
        assert_eq!(degraded.status, HealthStatus::Degraded);
        assert!(
            degraded.message.contains("refused_not_running 1"),
            "the refusal counter must be visible: {}",
            degraded.message
        );

        // The delta counts only what changed since the previous run, so the component
        // recovers once no further refusal happens even though the cumulative count stays.
        let recovered = run_health(state.clone()).await;
        assert_eq!(recovered.status, HealthStatus::Healthy);
        assert!(recovered.message.contains("refused_not_running 1"));
    }

    #[tokio::test]
    async fn logging_health_check_degrades_on_growth_and_recovers() {
        use crate::runtime::LoggingHealth;
        use aster_forge_logging::SinkHealth;

        async fn run_health(state: crate::runtime::PrimaryAppState) -> HealthComponentReport {
            let mut registry = aster_forge_runtime::RuntimeComponentRegistry::new();
            registry.register_bundle(primary_health_component(state));
            let report = registry
                .run_health(aster_forge_runtime::HealthCheckScope::Diagnostics)
                .await;
            report
                .components
                .into_iter()
                .find(|component| component.name == super::LOGGING_HEALTH_CHECK)
                .expect("logging health component should run")
        }

        let counter = Arc::new(Mutex::new(SinkHealth::default()));
        let source = Arc::clone(&counter);
        let mut state = crate::runtime::tasks::test_support::setup_primary_state()
            .await
            .get_ref()
            .clone();
        state.logging_health = LoggingHealth::new(move || {
            *source
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        });

        let healthy = run_health(state.clone()).await;
        assert_eq!(healthy.status, HealthStatus::Healthy);

        *counter
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = SinkHealth {
            dropped_lines: 2,
            write_errors: 0,
        };
        let degraded = run_health(state.clone()).await;
        assert_eq!(degraded.status, HealthStatus::Degraded);
        assert!(
            degraded.message.contains("dropped_lines 2")
                && degraded.message.contains("write_errors 0"),
            "the dropped-line count must be visible: {}",
            degraded.message
        );

        // No further drop: the cumulative counter stays named and the component recovers.
        let recovered = run_health(state.clone()).await;
        assert_eq!(recovered.status, HealthStatus::Healthy);
        assert!(recovered.message.contains("dropped_lines 2"));

        *counter
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = SinkHealth {
            dropped_lines: 2,
            write_errors: 1,
        };
        let wrote = run_health(state).await;
        assert_eq!(wrote.status, HealthStatus::Degraded);
        assert!(
            wrote.message.contains("dropped_lines 2") && wrote.message.contains("write_errors 1"),
            "the refused-write count must be visible: {}",
            wrote.message
        );
    }

    #[tokio::test]
    async fn primary_health_component_readiness_scope_only_runs_database() {
        let state = crate::runtime::tasks::test_support::setup_primary_state().await;
        let mut registry = aster_forge_runtime::RuntimeComponentRegistry::new();
        registry.register_bundle(primary_health_component(state.get_ref().clone()));

        let report = registry.run_health(HealthCheckScope::Readiness).await;
        assert_eq!(report.status(), HealthStatus::Healthy);
        assert_eq!(
            report
                .components
                .iter()
                .map(|component| component.name)
                .collect::<Vec<_>>(),
            vec!["database"]
        );
    }
}
