//! AsterDrive runtime component assembly.
//!
//! This module turns prepared primary or follower state into the concrete
//! Forge runtime graph. Product entrypoints choose a node mode and prepare its
//! state; component ownership and shutdown dependencies stay centralized here.

use std::io;

use actix_web::web;

/// Assembles and runs the primary Forge runtime.
pub async fn run_primary(
    state: crate::runtime::PrimaryAppState,
    role: crate::runtime::role::ServeRole,
) -> io::Result<()> {
    let host = state.config.server.host.clone();
    let port = state.config.server.port;
    let workers = http_worker_count(state.config.server.workers, role.serves_api());
    tracing::info!(mode = "primary", role = role.as_str(), host = %host, port, workers, "starting HTTP service");

    let db_handles = state.db_handles.clone();
    let audit_state = state.clone();
    let consumers = if role.consumes_tasks() {
        crate::services::task::dispatch::consumer_statuses()
    } else {
        Vec::new()
    };
    let scheduler_status = aster_forge_tasks::TaskRuntimeStatus::default();
    let mut health = consumers.clone();
    if role.consumes_tasks() {
        health.push(scheduler_status.clone());
    }
    let state = web::Data::new(state);
    let telemetry_provider = state.metrics.forge_recorder().provider();
    let metrics =
        web::Data::<dyn aster_forge_metrics::MetricsRecorder>::from(state.metrics.forge_recorder());
    let initialized = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let initialization = initialized.clone();
    let maintenance_state = state.clone();
    let runtime = aster_forge_runtime::AsterRuntime::builder()
        .component(crate::runtime::components::primary_http_component(
            host,
            port,
            workers,
            state.clone(),
            metrics,
            super::role::RoleHealth {
                role,
                consumers: health,
                shutdown: Default::default(),
                initialized,
            },
        ))?
        .component(
            aster_forge_tasks::background_task_component_with_definitions_from_shutdown(
                crate::services::task::registered_system_runtime_tasks(),
                move |stop| {
                    crate::runtime::tasks::spawn_primary_background_tasks(maintenance_state, stop)
                },
            )
            .after_service()
            .with_definition_filter(|kind| {
                *kind == crate::services::task::SystemRuntimeTaskKind::TaskCleanup
            }),
        );
    let runtime = if role.consumes_tasks() {
        let consumer_state = state.clone();
        let scheduler_state = state.clone();
        runtime
            .component(
                aster_forge_tasks::background_task_component_with_definitions_from_shutdown(
                    crate::services::task::registered_system_runtime_tasks(),
                    move |stop| {
                        crate::runtime::tasks::spawn_task_consumers(consumer_state, consumers, stop)
                    },
                )
                .named("task_consumers")
                .with_definition_filter(|kind| {
                    *kind == crate::services::task::SystemRuntimeTaskKind::BackgroundTaskDispatch
                }),
            )
            .component(
                aster_forge_tasks::background_task_component_with_definitions_from_shutdown(
                    crate::services::task::registered_system_runtime_tasks(),
                    move |stop| {
                        crate::runtime::tasks::spawn_scheduler(
                            scheduler_state,
                            scheduler_status,
                            stop,
                        )
                    },
                )
                .named("task_scheduler")
                .with_definition_filter(|kind| {
                    !matches!(
                        kind,
                        crate::services::task::SystemRuntimeTaskKind::BackgroundTaskDispatch
                            | crate::services::task::SystemRuntimeTaskKind::TaskCleanup
                    )
                }),
            )
    } else {
        runtime
    };
    let dependencies: &'static [&'static str] = if role.consumes_tasks() {
        &[
            aster_forge_tasks::BACKGROUND_TASKS_COMPONENT,
            "task_consumers",
            "task_scheduler",
        ]
    } else {
        &[aster_forge_tasks::BACKGROUND_TASKS_COMPONENT]
    };
    let runtime = runtime
        .component(aster_forge_audit::audit_component_with_writer(
            audit_state.clone(),
            audit_state.audit_writer.clone(),
            std::time::Duration::from_secs(5),
            dependencies,
            |state| async move {
                crate::runtime::startup::record_server_start(&state).await;
                Ok(())
            },
            |state| async move {
                crate::runtime::shutdown::record_server_shutdown(&state).await;
                Ok(())
            },
        ))
        .component(aster_forge_runtime::database_component_after(
            db_handles,
            &[aster_forge_audit::AUDIT_MANAGER_COMPONENT],
        ))
        .component(aster_forge_runtime::runtime_component(
            move |registry: &mut aster_forge_runtime::RuntimeComponentRegistry| {
                let initialization = initialization.clone();
                registry.component_startup(
                    "process_role",
                    aster_forge_runtime::RuntimeComponentKind::Core,
                    "role_initialized",
                    aster_forge_runtime::StartupPhaseFailurePolicy::Required,
                    move || {
                        let initialization = initialization.clone();
                        async move {
                            initialization.store(true, std::sync::atomic::Ordering::Release);
                            Ok(())
                        }
                    },
                );
            },
        ));

    let result = runtime
        .run()
        .await
        .map_err(runtime_failure)
        .and_then(std::convert::identity);
    let result = super::audit_recovery::finish_audit(
        result,
        &audit_state.audit_writer,
        std::path::Path::new("data/audit-recovery"),
    )
    .await;
    finish_metrics(result, telemetry_provider).await
}

/// Assembles and runs the follower Forge runtime.
pub async fn run_follower(
    prepared: crate::runtime::startup::PreparedFollowerRuntime,
) -> io::Result<()> {
    let state = prepared.state;
    let host = state.config.server.host.clone();
    let port = state.config.server.port;
    let workers = http_worker_count(state.config.server.workers, true);
    tracing::info!(mode = "follower", host = %host, port, workers, "starting HTTP service");

    let db_handles = state.db_handles.clone();
    let audit_state = state.clone();
    let state = web::Data::new(state);
    let telemetry_provider = state.metrics.forge_recorder().provider();
    let metrics =
        web::Data::<dyn aster_forge_metrics::MetricsRecorder>::from(state.metrics.forge_recorder());

    let runtime = aster_forge_runtime::AsterRuntime::builder()
        .component(crate::runtime::components::follower_http_component(
            host,
            port,
            workers,
            state.clone(),
            metrics,
        ))?
        .component(
            aster_forge_tasks::background_task_component_with_definitions_from_shutdown(
                crate::services::task::registered_system_runtime_tasks(),
                move |shutdown_token| {
                    crate::runtime::tasks::spawn_follower_background_tasks(state, shutdown_token)
                },
            ),
        )
        .component(aster_forge_audit::audit_component_with_writer(
            audit_state.clone(),
            audit_state.audit_writer.clone(),
            std::time::Duration::from_secs(5),
            &[aster_forge_tasks::BACKGROUND_TASKS_COMPONENT],
            |state| async move {
                crate::runtime::startup::record_server_start(&state).await;
                Ok(())
            },
            |state| async move {
                crate::runtime::shutdown::record_server_shutdown(&state).await;
                Ok(())
            },
        ))
        .component(aster_forge_runtime::database_component_after(
            db_handles,
            &[aster_forge_audit::AUDIT_MANAGER_COMPONENT],
        ));

    let result = runtime
        .run()
        .await
        .map_err(runtime_failure)
        .and_then(std::convert::identity);
    let result = super::audit_recovery::finish_audit(
        result,
        &audit_state.audit_writer,
        std::path::Path::new("data/audit-recovery"),
    )
    .await;
    finish_metrics(result, telemetry_provider).await
}

async fn finish_metrics(
    result: io::Result<()>,
    provider: Option<aster_forge_metrics::MetricsProvider>,
) -> io::Result<()> {
    if let Some(provider) = provider {
        let shutdown = provider
            .shutdown(std::time::Duration::from_secs(10))
            .await
            .map_err(io::Error::other);
        if let Err(error) = &shutdown {
            tracing::warn!(%error, "metrics shutdown failed");
        }
        if result.is_ok() {
            shutdown?;
        }
    }
    result
}

fn http_worker_count(configured_workers: usize, serves_api: bool) -> usize {
    if configured_workers == 0 && !serves_api {
        1
    } else if configured_workers == 0 {
        std::thread::available_parallelism().map_or(1, |n| n.get())
    } else {
        configured_workers
    }
}

/// Logs the runtime failure with its cause chain and returns it as the process error. The failed
/// phase's own error stays the `source()` with its original type, never flattened to text.
fn runtime_failure(error: aster_forge_runtime::AsterRuntimeError) -> io::Error {
    tracing::error!(error = &error as &dyn std::error::Error, "runtime failed");
    io::Error::other(error)
}

#[cfg(test)]
mod tests {
    use super::http_worker_count;

    #[tokio::test]
    async fn a_failed_startup_phase_keeps_its_product_error_as_the_source() {
        use aster_forge_runtime::{
            AsterRuntime, AsterRuntimeError, RuntimeComponentKind, RuntimeServiceComponent,
            StartupPhaseFailurePolicy, runtime_component, runtime_component_with_shutdown,
        };

        let result = AsterRuntime::builder()
            .component(runtime_component_with_shutdown(|shutdown| {
                RuntimeServiceComponent::new(
                    "http",
                    RuntimeComponentKind::Core,
                    async { std::io::Result::Ok(()) },
                    shutdown,
                    || async {},
                )
            }))
            .component(runtime_component(
                |registry: &mut aster_forge_runtime::RuntimeComponentRegistry| {
                    registry.component_startup(
                        "process_role",
                        RuntimeComponentKind::Core,
                        "role_initialized",
                        StartupPhaseFailurePolicy::Required,
                        || async {
                            Err(crate::errors::AsterError::config_error("role refused").into())
                        },
                    );
                },
            ))
            .run()
            .await
            .map_err(super::runtime_failure)
            .and_then(std::convert::identity);

        let error = result.expect_err("a required startup phase failed");
        let runtime_error = error
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<AsterRuntimeError>())
            .expect("the io error wraps the runtime error, not its text");
        assert!(matches!(
            runtime_error,
            AsterRuntimeError::Startup {
                phase: "role_initialized",
                ..
            }
        ));
        let cause = std::error::Error::source(runtime_error)
            .and_then(|source| source.downcast_ref::<crate::errors::AsterError>())
            .expect("the phase's product error is the source");
        assert_eq!(cause.code(), "E003");
        assert_eq!(cause.message(), "role refused");
    }

    #[tokio::test]
    async fn final_metrics_shutdown_preserves_runtime_error_and_closes_provider() {
        use super::finish_metrics;
        let provider = aster_forge_metrics::MetricsProvider::builder()
            .build()
            .unwrap();
        let error = finish_metrics(
            Err(std::io::Error::other("runtime failed")),
            Some(provider.clone()),
        )
        .await
        .unwrap_err();
        assert_eq!(error.to_string(), "runtime failed");
        assert!(matches!(provider.shutdown_result(), Some(Ok(()))));
        assert!(!provider.enabled());
        finish_metrics(Ok(()), Some(provider)).await.unwrap();
        finish_metrics(Ok(()), None).await.unwrap();
        assert_eq!(
            finish_metrics(Err(std::io::Error::other("original")), None)
                .await
                .unwrap_err()
                .to_string(),
            "original"
        );
    }

    #[test]
    fn worker_count_uses_cpu_count_when_configured_zero() {
        assert_eq!(
            http_worker_count(0, true),
            std::thread::available_parallelism().map_or(1, |n| n.get())
        );
    }

    #[test]
    fn worker_count_uses_explicit_value() {
        assert_eq!(http_worker_count(4, true), 4);
    }

    #[test]
    fn worker_operational_http_defaults_to_one_thread() {
        assert_eq!(http_worker_count(0, false), 1);
        assert_eq!(http_worker_count(3, false), 3);
    }
}
