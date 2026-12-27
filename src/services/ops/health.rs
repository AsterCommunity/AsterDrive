//! 服务模块：`ops::health`。

use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::errors::{AsterError, Result};
use crate::runtime::{FollowerRuntimeState, RemoteProtocolRuntimeState, SharedRuntimeState};
use crate::services::{remote::remote_node, task};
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

impl From<SystemHealthReport> for task::RuntimeTaskRunOutcome {
    fn from(report: SystemHealthReport) -> Self {
        let has_issues = report.has_issues();
        let summary = if has_issues {
            report.issue_summary()
        } else {
            "system healthy".to_string()
        };
        let system_health = (&report).into();

        if has_issues {
            Self::failed_with_system_health(Some(summary), report.issue_details(), system_health)
        } else {
            Self::succeeded_with_system_health(Some(summary), system_health)
        }
    }
}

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

/// Runs the primary diagnostics health checks (database, cache, audit writer, remote nodes)
/// and records the resulting report in metrics.
pub async fn run_primary_system_health_checks<S>(state: &S) -> SystemHealthReport
where
    S: RemoteProtocolRuntimeState + Clone + Send + Sync + 'static,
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
/// the audit writer's refusal/failure health check, and the product-level remote node
/// diagnostics component.
pub fn primary_health_component<S>(state: S) -> impl RuntimeComponentBundle + use<S>
where
    S: RemoteProtocolRuntimeState + Clone + Send + Sync + 'static,
{
    let database = DatabaseHealthComponent::new(state.writer_db().clone());
    let cache = aster_forge_cache::CacheHealthComponent::new(state.cache().clone());
    let audit_writer = AuditWriterHealthComponent::new(
        state.audit_writer().clone(),
        state.audit_health_checkpoint().clone(),
    );

    move |registry: &mut RuntimeComponentRegistry| {
        registry
            .register_bundle(database)
            .register_bundle(cache)
            .register_bundle(audit_writer);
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
    fn register(self, registry: &mut RuntimeComponentRegistry, _: aster_forge_runtime::Registration) {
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
    let message = format!(
        "persisted {}, queued {}, refused_full {}, refused_not_running {}{}{}",
        buffered.persisted,
        buffered.queued,
        buffered.refused.full,
        buffered.refused.not_running,
        if snapshot.refused_invalid > 0 {
            format!(", refused_invalid {}", snapshot.refused_invalid)
        } else {
            String::new()
        },
        if snapshot.refused_clock > 0 {
            format!(", refused_clock {}", snapshot.refused_clock)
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
    let refusals_grew = delta.refused_full > 0
        || delta.refused_not_running > 0
        || delta.refused_invalid > 0
        || delta.refused_clock > 0;
    let degraded = delta.state == BufferedWriterState::Stopped
        || refusals_grew
        || delta.batch_failure.is_some()
        || delta.direct_failure.is_some();
    if degraded {
        return HealthComponentReport::degraded(AUDIT_HEALTH_CHECK, message);
    }
    HealthComponentReport::healthy(AUDIT_HEALTH_CHECK, message)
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
    use super::{
        HealthComponentReport, HealthStatus, SystemHealthReport, primary_health_component,
    };
    use crate::services::task::{RuntimeTaskRunOutcome, types::RuntimeSystemHealthStatus};
    use aster_forge_runtime::{HealthCheckScope, HealthComponentDetailValue};

    #[test]
    fn runtime_outcome_uses_compact_summary_when_system_is_healthy() {
        let report = SystemHealthReport::new(vec![
            HealthComponentReport {
                name: "database",
                status: HealthStatus::Healthy,
                message: "database ping succeeded".to_string(),
                duration: None,
                details: Vec::new(),
            },
            HealthComponentReport::healthy("cache", "cache probe succeeded")
                .with_detail("active_backend", "memory"),
        ]);

        let outcome: RuntimeTaskRunOutcome = report.into();

        match outcome {
            RuntimeTaskRunOutcome::Succeeded {
                summary,
                system_health,
            } => {
                assert_eq!(summary, Some("system healthy".to_string()));
                let system_health = system_health.expect("system health metadata should exist");
                assert_eq!(system_health.status, RuntimeSystemHealthStatus::Healthy);
                assert_eq!(system_health.components.len(), 2);
                assert_eq!(system_health.components[1].details.len(), 1);
            }
            other => panic!("expected succeeded system health outcome, got {other:?}"),
        }
    }

    #[test]
    fn runtime_outcome_reports_only_problem_components() {
        let report = SystemHealthReport::new(vec![
            HealthComponentReport::healthy("database", "database ping succeeded"),
            HealthComponentReport::degraded("cache", "fallback active")
                .with_detail("active_backend", "memory"),
        ]);

        let outcome: RuntimeTaskRunOutcome = report.into();

        match outcome {
            RuntimeTaskRunOutcome::Failed {
                summary,
                error,
                system_health,
            } => {
                assert_eq!(summary, Some("cache degraded".to_string()));
                assert_eq!(error, "cache=degraded: fallback active");
                let system_health = system_health.expect("system health metadata should exist");
                assert_eq!(system_health.status, RuntimeSystemHealthStatus::Degraded);
                assert_eq!(system_health.components[1].name, "cache");
                assert_eq!(
                    system_health.components[1].status,
                    RuntimeSystemHealthStatus::Degraded
                );
                assert_eq!(
                    system_health.components[1].details[0].value.as_text(),
                    Some("memory")
                );
            }
            other => panic!("expected failed system health outcome, got {other:?}"),
        }
    }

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
        assert_eq!(component_names, vec!["database", "cache", "audit", "remote_nodes"]);

        let report = registry.run_health(HealthCheckScope::Diagnostics).await;
        assert_eq!(report.status(), HealthStatus::Healthy);
        assert_eq!(report.components.len(), 4);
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
        use aster_forge_audit::AuditLogCreate;
        use aster_forge_utils::idempotency_key::IdempotencyKey;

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
            .record(AuditLogCreate {
                idempotency_key: IdempotencyKey::parse("health-refusal").unwrap(),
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
