//! AsterDrive runtime component assembly.
//!
//! This module turns prepared primary or follower state into the concrete
//! Forge runtime graph. Product entrypoints choose a node mode and prepare its
//! state; component ownership and shutdown dependencies stay centralized here.

use std::io;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use actix_web::web;
use aster_forge_runtime::{
    AsterRuntime, DatabaseRuntimeComponent, Registration, RuntimeComponentBundle,
    RuntimeComponentRegistry,
};
use aster_forge_tasks::{BackgroundTaskComponent, TaskRuntimeStatus};

use super::components::{
    MAIL_OUTBOX_AFTER, TASK_CONSUMERS_COMPONENT, TASK_SCHEDULER_COMPONENT, server_lifecycle_audit,
};
use super::role::ServeRole;

const DB_DEPS_CONSUMING: &[&str] = &[
    aster_forge_tasks::BACKGROUND_TASKS_COMPONENT,
    TASK_CONSUMERS_COMPONENT,
    TASK_SCHEDULER_COMPONENT,
    aster_forge_mail::MAIL_OUTBOX_COMPONENT,
    super::components::ACCOUNT_FLOWS_COMPONENT,
    aster_forge_audit::AUDIT_COMPONENT,
];
const DB_DEPS_API: &[&str] = &[
    aster_forge_tasks::BACKGROUND_TASKS_COMPONENT,
    super::components::ACCOUNT_FLOWS_COMPONENT,
    aster_forge_audit::AUDIT_COMPONENT,
];
const DB_DEPS_FOLLOWER: &[&str] = &[
    aster_forge_tasks::BACKGROUND_TASKS_COMPONENT,
    super::components::ACCOUNT_FLOWS_COMPONENT,
    aster_forge_audit::AUDIT_COMPONENT,
];

/// Assembles and runs the primary Forge runtime.
pub async fn run_primary(
    state: crate::runtime::PrimaryAppState,
    flow_worker: crate::services::auth::kernel::FlowWorker,
    role: ServeRole,
) -> io::Result<()> {
    let host = state.config.server.host.clone();
    let port = state.config.server.port;
    let workers = http_worker_count(state.config.server.workers, role.serves_api());
    tracing::info!(mode = "primary", role = role.as_str(), host = %host, port, workers, "starting HTTP service");

    let rate_limits = super::components::primary_rate_limits(&state)
        .await
        .map_err(to_io_error)?;
    let db_handles = state.db_handles.clone();
    let audit_state = state.clone();
    let state = web::Data::new(state);
    let consumers = role
        .consumes_tasks()
        .then(|| crate::services::task::task_consumers_component(state.get_ref()))
        .transpose()
        .map_err(to_io_error)?;
    let (scheduler_component, scheduler_status) = if role.consumes_tasks() {
        let (component, status) =
            super::tasks::scheduled_tasks_component(state.clone()).map_err(to_io_error)?;
        (Some(component), Some(status))
    } else {
        (None, None)
    };
    let mail_component = role.consumes_tasks().then(|| {
        state
            .mail_outbox()
            .component(state.config.worker.consumer_config(), MAIL_OUTBOX_AFTER)
    });
    let mut consumer_statuses = consumers
        .as_ref()
        .map(BackgroundTaskComponent::consumer_statuses)
        .unwrap_or_default();
    consumer_statuses.extend(
        mail_component
            .as_ref()
            .map(aster_forge_mail::MailOutboxComponent::status),
    );
    let scheduled_statuses: Vec<TaskRuntimeStatus> = scheduler_status.into_iter().collect();
    let telemetry_provider = state.metrics.forge_recorder().provider();
    let metrics =
        web::Data::<dyn aster_forge_metrics::MetricsRecorder>::from(state.metrics.forge_recorder());
    let initialized = Arc::new(AtomicBool::new(false));
    let maintenance_state = state.clone();
    let app_state = state.clone();

    let mut runtime = AsterRuntime::builder()
        .component(super::components::primary_http_component(
            host,
            port,
            workers,
            app_state,
            metrics,
            super::role::RoleHealth {
                role,
                consumers: consumer_statuses,
                scheduled: scheduled_statuses,
                shutdown: Default::default(),
                initialized: Arc::clone(&initialized),
            },
            rate_limits,
        ))?
        .component(
            BackgroundTaskComponent::new(aster_forge_tasks::BACKGROUND_TASKS_COMPONENT).spawn(
                move |stop| super::tasks::spawn_primary_background_tasks(maintenance_state, stop),
            ),
        );
    if let Some(consumers) = consumers {
        runtime = runtime.component(consumers);
    }
    if let Some(scheduler) = scheduler_component {
        runtime = runtime.component(scheduler);
    }
    let audit_after: &'static [&'static str] = if mail_component.is_some() {
        &[aster_forge_mail::MAIL_OUTBOX_COMPONENT]
    } else {
        &[]
    };
    let runtime = runtime.component(aster_forge_audit::AuditComponent::new(
        audit_state.audit_writer.clone(),
        audit_after,
        audit_state.clone(),
        server_lifecycle_audit,
    ));
    let runtime = if let Some(mail) = mail_component {
        runtime.component(mail)
    } else {
        runtime
    };
    let runtime = runtime.component(super::components::flow_worker_component(flow_worker));
    let db_dependencies = if role.consumes_tasks() {
        DB_DEPS_CONSUMING
    } else {
        DB_DEPS_API
    };
    let runtime = runtime
        .component(DatabaseRuntimeComponent::new(db_handles, db_dependencies))
        .component(RoleMarker { initialized });

    let result = runtime
        .run()
        .await
        .map_err(to_io_error)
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
    let crate::runtime::startup::PreparedFollowerRuntime {
        state,
        flow_worker,
    } = prepared;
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
    let follower_state = state.clone();

    let runtime = AsterRuntime::builder()
        .component(super::components::follower_http_component(
            host,
            port,
            workers,
            state.clone(),
            metrics,
        ))?
        .component(
            BackgroundTaskComponent::new(aster_forge_tasks::BACKGROUND_TASKS_COMPONENT).spawn(
                move |stop| super::tasks::spawn_follower_background_tasks(follower_state, stop),
            ),
        )
        .component(super::components::flow_worker_component(flow_worker))
        .component(aster_forge_audit::AuditComponent::new(
            audit_state.audit_writer.clone(),
            &[],
            audit_state.clone(),
            server_lifecycle_audit,
        ))
        .component(DatabaseRuntimeComponent::new(db_handles, DB_DEPS_FOLLOWER))
        .component(RoleMarker {
            initialized: Arc::new(AtomicBool::new(false)),
        });

    let result = runtime
        .run()
        .await
        .map_err(to_io_error)
        .and_then(std::convert::identity);
    let result = super::audit_recovery::finish_audit(
        result,
        &audit_state.audit_writer,
        std::path::Path::new("data/audit-recovery"),
    )
    .await;
    finish_metrics(result, telemetry_provider).await
}

/// Registers the role-initialized startup marker that flips [`RoleHealth`](super::role::RoleHealth)
/// to ready once every component has started.
struct RoleMarker {
    initialized: Arc<AtomicBool>,
}

impl RuntimeComponentBundle for RoleMarker {
    fn register(self, registry: &mut RuntimeComponentRegistry, _: Registration) {
        let initialized = self.initialized;
        registry
            .component("process_role")
            .kind(aster_forge_runtime::RuntimeComponentKind::Core)
            .startup(
                "role_initialized",
                aster_forge_runtime::StartupPhaseFailurePolicy::Required,
                move || {
                    let initialized = initialized.clone();
                    async move {
                        initialized.store(true, std::sync::atomic::Ordering::Release);
                        Ok(())
                    }
                },
            );
    }
}

async fn finish_metrics(
    result: io::Result<()>,
    provider: Option<aster_forge_metrics::MetricsProvider>,
) -> io::Result<()> {
    if let Some(provider) = provider {
        let shutdown = provider
            .shutdown(std::time::Duration::from_secs(10))
            .await
            .map_err(to_io_error);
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

fn to_io_error(error: impl std::fmt::Display) -> io::Error {
    io::Error::other(error.to_string())
}
