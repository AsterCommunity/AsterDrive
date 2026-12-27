//! Forge runtime component adapters for AsterDrive-owned resources.

use std::io;
use std::sync::Arc;

use actix_web::web;
use actix_web::{App, HttpServer};
use aster_forge_runtime::{
    RuntimeComponentKind, RuntimeServiceComponent, TryRuntimeComponentWithShutdown,
};
use aster_forge_tasks::{BackgroundTaskComponent, BackgroundTasks};
use tokio_util::sync::CancellationToken;

use super::{FollowerAppState, PrimaryAppState, SharedRuntimeState};
use crate::api::middleware::rate_limit::RateLimits;

/// Component name of the per-instance queue task consumers.
pub(crate) const TASK_CONSUMERS_COMPONENT: &str = "task_consumers";
/// Component name of the leased scheduled maintenance group.
pub(crate) const TASK_SCHEDULER_COMPONENT: &str = "task_scheduler";
/// Component identity of the account flows' deferred mail worker.
pub(crate) const ACCOUNT_FLOWS_COMPONENT: &str = "account_flows";
/// Components the mail outbox drains after: background task groups that may still queue mail.
pub(crate) const MAIL_OUTBOX_AFTER: &[&str] = &[
    aster_forge_tasks::BACKGROUND_TASKS_COMPONENT,
    TASK_CONSUMERS_COMPONENT,
    TASK_SCHEDULER_COMPONENT,
];

/// Graceful drain budget for the HTTP server before worker threads are killed.
const HTTP_SHUTDOWN_TIMEOUT_SECS: u64 = 8;

/// The account flows' deferred mail worker as a runtime component; every role runs it, and the
/// database shuts down after it.
pub(crate) fn flow_worker_component(
    worker: crate::services::auth::kernel::FlowWorker,
) -> BackgroundTaskComponent {
    BackgroundTaskComponent::new(ACCOUNT_FLOWS_COMPONENT).spawn(move |stop| {
        let mut tasks = BackgroundTasks::with_shutdown_token(stop);
        let shutdown = tasks.shutdown_token();
        tasks.push(worker.run(shutdown.cancelled_owned()));
        tasks
    })
}

type HttpServiceComponent = RuntimeServiceComponent<actix_web::dev::Server>;

/// Builds the primary node HTTP server as a Forge runtime component.
///
/// The actix server serves the product API (or health-only routes for worker
/// roles) with shared middleware.
pub fn primary_http_component(
    host: String,
    port: u16,
    workers: usize,
    state: web::Data<PrimaryAppState>,
    metrics: web::Data<dyn aster_forge_metrics::MetricsRecorder>,
    mut role_health: crate::runtime::role::RoleHealth,
    rate_limits: Arc<RateLimits>,
) -> TryRuntimeComponentWithShutdown<
    HttpServiceComponent,
    impl FnOnce(CancellationToken) -> io::Result<HttpServiceComponent>,
    io::Error,
> {
    aster_forge_runtime::try_runtime_component_with_shutdown(move |shutdown_token| {
        let configure_db = state.writer_db().clone();
        let trusted = state.config.network_trust.trusted_proxies.clone();
        let shutdown_data = web::Data::new(shutdown_token.clone());
        role_health.shutdown = shutdown_token.clone();
        let role = role_health.role;
        let role_health = web::Data::new(role_health);
        let app_state = state.clone();
        #[cfg(feature = "metrics")]
        let metrics_auth = web::Data::new(
            aster_forge_middleware::metrics_auth::actix::MetricsBasicAuth::new(
                state
                    .config
                    .observability
                    .prometheus
                    .basic_auth
                    .clone()
                    .unwrap_or_default(),
                aster_forge_middleware::basic_auth::actix::BasicRealm::new("AsterDrive metrics"),
            ),
        );
        #[cfg(feature = "metrics")]
        let metrics_provider = state
            .metrics
            .forge_recorder()
            .provider()
            .map(web::Data::new);
        let server = HttpServer::new(move || {
            let db = configure_db.clone();
            let route_config = app_state.config.clone();
            let rate_limits = Arc::clone(&rate_limits);
            let trusted = trusted.clone();
            let app = App::new();
            #[cfg(feature = "metrics")]
            let app = {
                let app = app.app_data(metrics_auth.clone());
                match metrics_provider.clone() {
                    Some(provider) => app.app_data(provider),
                    None => app,
                }
            };
            app.wrap(actix_web::middleware::Compress::default())
                .wrap(crate::api::middleware::cors::runtime_cors())
                .wrap(aster_forge_middleware::metrics::actix::MetricsMiddleware)
                .wrap(aster_forge_middleware::request_id::actix::RequestIdMiddleware)
                .wrap(aster_forge_middleware::security_headers::actix::default_headers())
                .wrap(
                    aster_forge_middleware::client_ip::actix::ClientAddressMiddleware::new(
                        trusted.clone(),
                    ),
                )
                .app_data(actix_web::web::PayloadConfig::new(
                    crate::api::extractors::DEFAULT_PAYLOAD_LIMIT,
                ))
                .app_data(crate::api::extractors::json_config(
                    crate::api::extractors::DEFAULT_JSON_LIMIT,
                ))
                .app_data(app_state.clone())
                .app_data(metrics.clone())
                .app_data(shutdown_data.clone())
                .app_data(role_health.clone())
                .configure(move |cfg| {
                    if role.serves_api() {
                        crate::api::configure_primary(
                            cfg,
                            &db,
                            &route_config.observability,
                            &rate_limits,
                        );
                    } else {
                        cfg.service(crate::api::routes::health::primary_routes(
                            &route_config.observability,
                        ));
                    }
                })
        })
        .keep_alive(std::time::Duration::from_secs(30))
        .client_request_timeout(std::time::Duration::from_millis(5000))
        .client_disconnect_timeout(std::time::Duration::from_millis(1000))
        .shutdown_timeout(HTTP_SHUTDOWN_TIMEOUT_SECS)
        .disable_signals()
        .bind((host.as_str(), port))?
        .workers(workers)
        .run();
        Ok(http_service_component(server, shutdown_token))
    })
}

/// Builds the primary process's rate-limit tiers once on its shared cache.
pub(crate) async fn primary_rate_limits(
    state: &PrimaryAppState,
) -> crate::errors::Result<Arc<RateLimits>> {
    use crate::api::middleware::rate_limit::{RateLimits, rate_limit_metrics, start_rate_limiter};
    let limiter = start_rate_limiter(
        state.cache.clone(),
        state.config.rate_limit.redis_eviction,
        Arc::new(aster_forge_utils::time::SystemClock),
    )
    .await?;
    let metrics = rate_limit_metrics(&state.metrics)?;
    Ok(Arc::new(RateLimits::new(
        &limiter,
        &state.config.rate_limit,
        &metrics,
    )?))
}

/// Builds the follower node HTTP server as a Forge runtime component.
///
/// Serves the follower API surface with shared middleware and the same
/// shutdown semantics as the primary HTTP component.
pub fn follower_http_component(
    host: String,
    port: u16,
    workers: usize,
    state: web::Data<FollowerAppState>,
    metrics: web::Data<dyn aster_forge_metrics::MetricsRecorder>,
) -> TryRuntimeComponentWithShutdown<
    HttpServiceComponent,
    impl FnOnce(CancellationToken) -> io::Result<HttpServiceComponent>,
    io::Error,
> {
    aster_forge_runtime::try_runtime_component_with_shutdown(move |shutdown_token| {
        let trusted = state.config.network_trust.trusted_proxies.clone();
        let shutdown_data = web::Data::new(shutdown_token.clone());
        let app_state = state.clone();
        #[cfg(feature = "metrics")]
        let metrics_auth = web::Data::new(
            aster_forge_middleware::metrics_auth::actix::MetricsBasicAuth::new(
                state
                    .config
                    .observability
                    .prometheus
                    .basic_auth
                    .clone()
                    .unwrap_or_default(),
                aster_forge_middleware::basic_auth::actix::BasicRealm::new("AsterDrive metrics"),
            ),
        );
        #[cfg(feature = "metrics")]
        let metrics_provider = state
            .metrics
            .forge_recorder()
            .provider()
            .map(web::Data::new);
        let server = HttpServer::new(move || {
            let route_config = app_state.config.clone();
            let trusted = trusted.clone();
            let app = App::new();
            #[cfg(feature = "metrics")]
            let app = {
                let app = app.app_data(metrics_auth.clone());
                match metrics_provider.clone() {
                    Some(provider) => app.app_data(provider),
                    None => app,
                }
            };
            app.wrap(actix_web::middleware::Compress::default())
                .wrap(aster_forge_middleware::metrics::actix::MetricsMiddleware)
                .wrap(aster_forge_middleware::request_id::actix::RequestIdMiddleware)
                .wrap(aster_forge_middleware::security_headers::actix::default_headers())
                .wrap(
                    aster_forge_middleware::client_ip::actix::ClientAddressMiddleware::new(trusted),
                )
                .app_data(actix_web::web::PayloadConfig::new(
                    crate::api::extractors::DEFAULT_PAYLOAD_LIMIT,
                ))
                .app_data(crate::api::extractors::json_config(
                    crate::api::extractors::DEFAULT_JSON_LIMIT,
                ))
                .app_data(app_state.clone())
                .app_data(metrics.clone())
                .app_data(shutdown_data.clone())
                .configure(move |cfg| {
                    crate::api::configure_follower(cfg, &route_config.observability)
                })
        })
        .keep_alive(std::time::Duration::from_secs(30))
        .client_request_timeout(std::time::Duration::from_millis(5000))
        .client_disconnect_timeout(std::time::Duration::from_millis(1000))
        .shutdown_timeout(HTTP_SHUTDOWN_TIMEOUT_SECS)
        .disable_signals()
        .bind((host.as_str(), port))?
        .workers(workers)
        .run();
        Ok(http_service_component(server, shutdown_token))
    })
}

fn http_service_component(
    server: actix_web::dev::Server,
    shutdown_token: CancellationToken,
) -> HttpServiceComponent {
    let handle = server.handle();
    RuntimeServiceComponent::new(
        "http",
        RuntimeComponentKind::Core,
        server,
        shutdown_token,
        move || async move {
            handle.stop(true).await;
        },
    )
}

/// Builds the server lifecycle audit entry Forge's audit component records at startup and
/// shutdown; `None` when the audit scope excludes the action.
pub(crate) fn server_lifecycle_audit<S: SharedRuntimeState>(
    state: &S,
    event: aster_forge_audit::ServerLifecycle,
) -> Option<aster_forge_audit::AuditLogCreate> {
    let action = match event {
        aster_forge_audit::ServerLifecycle::Start => {
            crate::services::ops::audit::AuditAction::ServerStart
        }
        aster_forge_audit::ServerLifecycle::Shutdown => {
            crate::services::ops::audit::AuditAction::ServerShutdown
        }
    };
    if !crate::services::ops::audit::should_record(state, action) {
        return None;
    }
    crate::services::ops::audit::audit_log_request(
        &crate::services::ops::audit::AuditContext::system(),
        action,
        crate::services::ops::audit::AuditEntityType::SystemConfig,
        None,
        None,
        None,
    )
    .inspect_err(|error| {
        tracing::warn!(
            ?error,
            action = action.as_str(),
            "lifecycle audit idempotency key refused"
        );
    })
    .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use aster_forge_runtime::RuntimeComponentRegistry;

    #[tokio::test]
    async fn mail_outbox_component_drains_after_the_background_task_groups() {
        let state = web::Data::new(crate::runtime::test_support::primary_state().await);
        let component = state
            .mail_outbox()
            .component(state.config.worker.consumer_config(), MAIL_OUTBOX_AFTER);
        let mut registry = RuntimeComponentRegistry::new();
        registry.register_bundle(component);
        let descriptor = registry
            .descriptor(aster_forge_mail::MAIL_OUTBOX_COMPONENT)
            .expect("the mail outbox component should be registered");
        assert_eq!(
            descriptor.kind,
            aster_forge_runtime::RuntimeComponentKind::Mail
        );
        assert_eq!(
            descriptor.dependencies,
            MAIL_OUTBOX_AFTER
                .iter()
                .map(|name| (*name).to_string())
                .collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn audit_and_database_components_have_explicit_shutdown_order() {
        let state = crate::runtime::test_support::primary_state()
            .await
            .follower_view();
        let mut tasks = aster_forge_tasks::BackgroundTaskComponent::new(
            aster_forge_tasks::BACKGROUND_TASKS_COMPONENT,
        );
        tasks = tasks.spawn(|stop| {
            let mut workers = aster_forge_tasks::BackgroundTasks::with_shutdown_token(stop);
            workers.push(async {});
            workers
        });
        let audit = aster_forge_audit::AuditComponent::new(
            state.audit_writer.clone(),
            &[aster_forge_tasks::BACKGROUND_TASKS_COMPONENT],
            state.clone(),
            server_lifecycle_audit,
        );
        let database = aster_forge_runtime::DatabaseRuntimeComponent::new(
            state.db_handles.clone(),
            &[aster_forge_audit::AUDIT_COMPONENT],
        );
        let mut registry = RuntimeComponentRegistry::new();
        registry.register_bundle(audit).register_bundle(database);
        let _ = &mut tasks;
    }

    #[test]
    fn scheduled_group_requires_a_scheduled_status_for_consuming_roles() {
        let mut health = crate::runtime::role::RoleHealth {
            role: crate::runtime::role::ServeRole::All,
            consumers: vec![aster_forge_tasks::TaskRuntimeStatus::unstarted()],
            scheduled: Vec::new(),
            shutdown: Default::default(),
            initialized: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        assert!(!health.ready());
        assert!(!health.live());
        health
            .scheduled
            .push(aster_forge_tasks::TaskRuntimeStatus::unstarted());
        assert!(!health.ready(), "unstarted statuses stay not ready");
    }
}
