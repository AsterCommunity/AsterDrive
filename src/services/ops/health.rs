//! 服务模块：`ops::health`。

use crate::errors::{AsterError, Result};
use crate::runtime::{FollowerRuntimeState, RemoteProtocolRuntimeState, SharedRuntimeState};
use crate::services::{remote::remote_node, task};
use aster_forge_runtime::{
    HealthCheckOptions, HealthCheckScope, HealthCheckScopes, HealthComponentReport, HealthStatus,
    RuntimeComponentBundle, RuntimeComponentBundleRegistration, RuntimeComponentKind,
    RuntimeComponentRegistry, SystemHealthReport,
};

const REMOTE_NODES_HEALTH_COMPONENT: &str = "remote_nodes";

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

/// Runs the primary diagnostics health checks (database, cache, remote nodes)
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

/// Builds the primary instance's health component bundle: the Forge database
/// and cache probes plus the product-level remote node diagnostics component.
pub fn primary_health_component<S>(
    state: S,
) -> RuntimeComponentBundleRegistration<impl RuntimeComponentBundle + use<S>>
where
    S: RemoteProtocolRuntimeState + Clone + Send + Sync + 'static,
{
    let database = aster_forge_runtime::database_health_component(state.writer_db().clone());
    let cache = aster_forge_cache::cache_health_component(
        state.config().cache.clone(),
        state.cache().clone(),
    );

    aster_forge_runtime::runtime_component(move |registry: &mut RuntimeComponentRegistry| {
        registry.register_bundle(database).register_bundle(cache);
        registry.component_health_with_options(
            REMOTE_NODES_HEALTH_COMPONENT,
            RuntimeComponentKind::Product,
            REMOTE_NODES_HEALTH_COMPONENT,
            HealthCheckOptions::required(None).with_scopes(HealthCheckScopes::diagnostics()),
            move || {
                let state = state.clone();
                async move { check_remote_nodes_component(&state).await }
            },
        );
    })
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
    use aster_forge_runtime::{
        HealthCheckScope, HealthComponentDetailValue, RuntimeComponentBundle,
    };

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
        primary_health_component(state.get_ref().clone()).register(&mut registry);

        let component_names = registry
            .descriptors()
            .iter()
            .map(|component| component.name)
            .collect::<Vec<_>>();
        assert_eq!(component_names, vec!["database", "cache", "remote_nodes"]);

        let report = registry.run_health(HealthCheckScope::Diagnostics).await;
        assert_eq!(report.status(), HealthStatus::Healthy);
        assert_eq!(report.components.len(), 3);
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
    async fn primary_health_component_readiness_scope_only_runs_database() {
        let state = crate::runtime::tasks::test_support::setup_primary_state().await;
        let mut registry = aster_forge_runtime::RuntimeComponentRegistry::new();
        primary_health_component(state.get_ref().clone()).register(&mut registry);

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
