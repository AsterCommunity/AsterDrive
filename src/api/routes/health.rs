//! API 路由：`health`。

use crate::api::api_error_code::ApiErrorCode;
#[cfg(all(debug_assertions, feature = "openapi"))]
use crate::api::response::ApiResponse;
use crate::api::response::{HealthResponse, MemoryStatsResponse, SystemInfoResponse};
use crate::runtime::{FollowerAppState, PrimaryAppState, SharedRuntimeState};
use crate::services::ops::health;
use actix_web::{HttpResponse, web};
use aster_forge_logging::SinkHealth;
use aster_forge_metrics::ObservabilityConfig;
use aster_forge_runtime::HealthStatus;
use std::sync::Arc;

/// The Basic realm of the Prometheus scrape route.
#[cfg(feature = "metrics")]
pub const METRICS_REALM: aster_forge_middleware::basic_auth::actix::BasicRealm =
    aster_forge_middleware::basic_auth::actix::BasicRealm::new("AsterDrive metrics");

const READY_DB_UNAVAILABLE_MESSAGE: &str = "Database unavailable";
const READY_CACHE_UNAVAILABLE_MESSAGE: &str = "Cache unavailable";
const READY_STORAGE_UNAVAILABLE_MESSAGE: &str = "Storage unavailable";
const READY_LOGGING_UNAVAILABLE_MESSAGE: &str = "Log output sink degraded";

/// Reads the cumulative log-sink counters from the process logging guard. It is a boxed
/// closure because the guard exists only after logging is initialized in the process entrypoint:
/// the closure owns the `Arc<LoggingGuard>` it reads from, which a bare function pointer cannot
/// capture.
pub type LoggingHealth = Arc<dyn Fn() -> SinkHealth + Send + Sync>;

/// The process entrypoint's reader, for readiness probes that run outside the app-data
/// registration (the runtime state carries no logging handle). Installing once is enough: the
/// closure reads the guard's live counters on every call.
static PROCESS_LOGGING_HEALTH: std::sync::OnceLock<LoggingHealth> = std::sync::OnceLock::new();

/// Makes `health` the process-wide logging health reader for readiness probes.
pub fn install_process_logging_health(health: LoggingHealth) {
    let _ = PROCESS_LOGGING_HEALTH.set(health);
}

/// Checks the process log outputs' health: zero dropped lines and zero refused writes is
/// healthy; any non-zero counter is degraded and readiness fails.
fn check_logging_health(logging: Option<&LoggingHealth>) -> Result<(), SinkHealth> {
    let Some(logging) = logging.or_else(|| PROCESS_LOGGING_HEALTH.get()) else {
        return Ok(());
    };
    let health = logging();
    if health.dropped_lines == 0 && health.write_errors == 0 {
        Ok(())
    } else {
        Err(health)
    }
}

/// Builds the primary-node `/health` scope: liveness, readiness, and optional
/// memory/metrics routes depending on feature flags and configuration.
pub fn primary_routes(config: &ObservabilityConfig) -> actix_web::Scope {
    let scope = web::scope("/health")
        .route("", web::get().to(health))
        .route("", web::head().to(health))
        .route("/ready", web::get().to(primary_ready))
        .route("/ready", web::head().to(primary_ready));

    attach_optional_routes(scope, config)
}

/// Builds the follower-node `/health` scope; same surface as the primary scope but
/// readiness uses follower-specific checks.
pub fn follower_routes(config: &ObservabilityConfig) -> actix_web::Scope {
    let scope = web::scope("/health")
        .route("", web::get().to(health))
        .route("", web::head().to(health))
        .route("/ready", web::get().to(follower_ready))
        .route("/ready", web::head().to(follower_ready));

    attach_optional_routes(scope, config)
}

fn attach_optional_routes(
    scope: actix_web::Scope,
    config: &ObservabilityConfig,
) -> actix_web::Scope {
    #[cfg(all(debug_assertions, feature = "openapi"))]
    let scope = scope.route("/memory", web::get().to(memory));

    #[cfg(feature = "metrics")]
    {
        if !config.prometheus.enabled {
            return scope;
        }
        scope.service(
            aster_forge_observability::actix::prometheus_resource("/metrics")
                .wrap(aster_forge_middleware::metrics_auth::actix::MetricsBasicAuthMiddleware),
        )
    }
    #[cfg(not(feature = "metrics"))]
    {
        let _ = config;
        scope
    }
}

/// Liveness probe: reports whether this role is running and its local task workers
/// are alive.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/health",
    tag = "health",
    operation_id = "health",
    responses(
        (status = 200, description = "Service is healthy", body = inline(crate::api::response::HealthResponse)),
        (status = 503, description = "Role is initializing or a local task worker stopped", body = inline(crate::api::response::HealthResponse)),
    ),
)]
pub async fn health(role: Option<web::Data<crate::runtime::role::RoleHealth>>) -> HttpResponse {
    if role.as_ref().is_some_and(|role| !role.live()) {
        return HttpResponse::ServiceUnavailable()
            .json(status_response("initializing_or_worker_stopped"));
    }
    HttpResponse::Ok().json(status_response("ok"))
}

/// Primary readiness probe: checks database, cache, role state, and storage before
/// reporting ready (or the setup state still needed, such as `needs_admin`).
#[aster_forge_api_docs_macros::path(
    get,
    path = "/health/ready",
    tag = "health",
    operation_id = "ready",
    responses(
        (status = 200, description = "Service is ready", body = inline(ApiResponse<crate::api::response::HealthResponse>)),
        (status = 503, description = "Service unavailable"),
    ),
)]
pub async fn primary_ready(
    state: web::Data<PrimaryAppState>,
    role: Option<web::Data<crate::runtime::role::RoleHealth>>,
    logging: Option<web::Data<LoggingHealth>>,
) -> HttpResponse {
    if let Err(error) = state
        .get_ref()
        .writer_db()
        .ping()
        .await
        .map_err(crate::errors::AsterError::from)
    {
        state
            .metrics
            .forge_recorder()
            .role_readiness(aster_forge_metrics::RoleReadiness::NotReady);
        return ready_database_error(error);
    }
    if let Err(error) = check_cache_ready(state.get_ref()).await {
        state
            .metrics
            .forge_recorder()
            .role_readiness(aster_forge_metrics::RoleReadiness::NotReady);
        return ready_cache_error(error);
    }
    if let Err(health) = check_logging_health(logging.as_deref().map(|data| data.as_ref())) {
        state
            .metrics
            .forge_recorder()
            .role_readiness(aster_forge_metrics::RoleReadiness::NotReady);
        return ready_logging_error(health);
    }

    if role.as_ref().is_some_and(|health| !health.ready()) {
        state
            .metrics
            .forge_recorder()
            .role_readiness(aster_forge_metrics::RoleReadiness::NotReady);
        return HttpResponse::ServiceUnavailable().json(crate::api::response::failure(
            ApiErrorCode::ConfigError,
            "Role is initializing, unavailable, or draining",
        ));
    }
    let result = health::check_primary_ready(state.get_ref()).await;
    state
        .metrics
        .forge_recorder()
        .role_readiness(if result.is_ok() {
            aster_forge_metrics::RoleReadiness::Ready
        } else {
            aster_forge_metrics::RoleReadiness::NotReady
        });
    match result {
        Ok(setup_state) => HttpResponse::Ok().json(crate::api::response::success(status_response(
            setup_state.as_str(),
        ))),
        Err(error) => ready_storage_error(error),
    }
}

/// Follower readiness probe: checks database, cache, and the follower storage
/// binding before reporting ready.
pub async fn follower_ready(
    state: web::Data<FollowerAppState>,
    logging: Option<web::Data<LoggingHealth>>,
) -> HttpResponse {
    if let Err(error) = state
        .get_ref()
        .writer_db()
        .ping()
        .await
        .map_err(crate::errors::AsterError::from)
    {
        state
            .metrics
            .forge_recorder()
            .role_readiness(aster_forge_metrics::RoleReadiness::NotReady);
        return ready_database_error(error);
    }
    if let Err(error) = check_cache_ready(state.get_ref()).await {
        state
            .metrics
            .forge_recorder()
            .role_readiness(aster_forge_metrics::RoleReadiness::NotReady);
        return ready_cache_error(error);
    }
    if let Err(health) = check_logging_health(logging.as_deref().map(|data| data.as_ref())) {
        state
            .metrics
            .forge_recorder()
            .role_readiness(aster_forge_metrics::RoleReadiness::NotReady);
        return ready_logging_error(health);
    }

    let result = health::check_follower_ready(state.get_ref()).await;
    state
        .metrics
        .forge_recorder()
        .role_readiness(if result.is_ok() {
            aster_forge_metrics::RoleReadiness::Ready
        } else {
            aster_forge_metrics::RoleReadiness::NotReady
        });
    match result {
        Ok(status) => {
            HttpResponse::Ok().json(crate::api::response::success(status_response(status)))
        }
        Err(error) => ready_storage_error(error),
    }
}

async fn check_cache_ready<S: SharedRuntimeState>(state: &S) -> Result<(), String> {
    if state.config().deployment.requires_shared_runtime()
        && state.config().cache.normalized_backend() != "redis"
    {
        return Err(format!(
            "cluster profile requires redis cache, configured backend is {}",
            state.config().cache.normalized_backend()
        ));
    }

    let report = aster_forge_cache::check_cache_component(state.cache().as_ref()).await;
    match report.status {
        HealthStatus::Healthy => Ok(()),
        HealthStatus::Degraded if !state.config().deployment.requires_shared_runtime() => {
            tracing::warn!(
                message = %report.message,
                "single-profile readiness accepted degraded cache backend"
            );
            Ok(())
        }
        HealthStatus::Degraded | HealthStatus::Unhealthy => Err(report.message),
    }
}

fn ready_database_error(error: impl std::fmt::Display) -> HttpResponse {
    tracing::error!(error = %error, "health readiness database ping failed");
    HttpResponse::ServiceUnavailable().json(crate::api::response::failure(
        ApiErrorCode::DatabaseError,
        READY_DB_UNAVAILABLE_MESSAGE,
    ))
}

fn ready_cache_error(error: impl std::fmt::Display) -> HttpResponse {
    tracing::error!(error = %error, "health readiness cache check failed");
    HttpResponse::ServiceUnavailable().json(crate::api::response::failure(
        ApiErrorCode::ConfigError,
        READY_CACHE_UNAVAILABLE_MESSAGE,
    ))
}

fn ready_logging_error(health: SinkHealth) -> HttpResponse {
    tracing::error!(
        dropped_lines = health.dropped_lines,
        write_errors = health.write_errors,
        "health readiness logging sink check failed"
    );
    HttpResponse::ServiceUnavailable().json(crate::api::response::failure(
        ApiErrorCode::ConfigError,
        READY_LOGGING_UNAVAILABLE_MESSAGE,
    ))
}

fn ready_storage_error(error: crate::errors::AsterError) -> HttpResponse {
    tracing::error!(error = %error, "health readiness storage probe failed");
    HttpResponse::ServiceUnavailable().json(crate::api::response::failure_with_details(
        error.api_error_code(),
        READY_STORAGE_UNAVAILABLE_MESSAGE,
        None,
    ))
}

/// Convenience wrapper around `primary_ready` without a role-health handle, used by
/// tests and in-process checks.
pub async fn ready(state: web::Data<PrimaryAppState>) -> HttpResponse {
    primary_ready(state, None, None).await
}

/// Returns heap allocation statistics (allocated and peak, in MB) for diagnostics.
pub async fn memory() -> HttpResponse {
    let stats = aster_forge_alloc::stats();
    HttpResponse::Ok().json(crate::api::response::success(MemoryStatsResponse {
        heap_allocated_mb: mib_string(stats.allocated_bytes),
        heap_peak_mb: mib_string(stats.peak_bytes),
    }))
}

/// Formats a byte count as MiB with two decimals; a counter the allocator build does
/// not provide reads as `0.00`, as before the stats fields became optional.
fn mib_string(bytes: Option<u64>) -> String {
    let mib = bytes.map_or(0.0, |bytes| bytes as f64 / 1_048_576.0);
    format!("{mib:.2}")
}

/// Builds the system info payload with the crate version and build timestamp.
pub fn system_info_response() -> SystemInfoResponse {
    SystemInfoResponse {
        version: env!("CARGO_PKG_VERSION").to_string(),
        build_time: env!("ASTER_BUILD_TIME").to_string(),
    }
}

fn status_response(status: &str) -> HealthResponse {
    HealthResponse {
        status: status.to_string(),
    }
}

#[cfg(test)]
#[path = "health/tests.rs"]
mod tests;
