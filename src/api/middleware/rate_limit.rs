//! AsterDrive rate-limit tiers and their response adapter.
//!
//! Every tier runs on the process's one [`GcraLimiter`]: on a Redis cache one limit holds across
//! every instance, on the memory cache (or a Redis configuration that fell back to memory at
//! startup) each instance keeps its own buckets.

use actix_web::{HttpResponse, HttpResponseBuilder};
use aster_forge_cache::{GcraFallback, GcraLimitConfig, GcraLimiter};
use aster_forge_middleware::actix::rate_limit::{
    RateLimitTier, RateLimiterConfig, TrustedProxyIpKeyExtractor,
    build_ip_rate_limit_config_with_rejection_response,
};
use aster_forge_middleware::shared::rate_limit::{
    NormalizedStringRateLimiter, RateLimitClientMetrics, RateLimitMetrics,
};
use aster_forge_utils::reverse_dns::ReverseDns;

use crate::api::api_error_code::ApiErrorCode;
use crate::errors::{AsterError, Result};

const AUTH_TIER: ReverseDns = ReverseDns::new("com.astercosm.drive.rate-limit.auth");
const PUBLIC_TIER: ReverseDns = ReverseDns::new("com.astercosm.drive.rate-limit.public");
const API_TIER: ReverseDns = ReverseDns::new("com.astercosm.drive.rate-limit.api");
const WRITE_TIER: ReverseDns = ReverseDns::new("com.astercosm.drive.rate-limit.write");
const WEBDAV_AUTH_TIER: ReverseDns = ReverseDns::new("com.astercosm.drive.rate-limit.webdav-auth");

/// The rate-limit tiers of the HTTP routes, built once per server and cloned into every worker,
/// so all workers (and, on a shared cache, all instances) consume the same allowance.
#[derive(Clone)]
pub struct RouteLimiters {
    /// Whether the tiers are enforced (`[rate_limit] enabled`).
    pub enabled: bool,
    /// Authentication and password verification. Refuses while the shared store is unavailable:
    /// it guards credentials, and a per-instance fallback would multiply the guessing budget by
    /// the number of instances.
    pub auth: RateLimiterConfig<TrustedProxyIpKeyExtractor>,
    /// Anonymous public share access. Falls back to per-instance buckets: it is abuse protection,
    /// and refusing would take every public share offline while the shared store is unavailable.
    pub public: RateLimiterConfig<TrustedProxyIpKeyExtractor>,
    /// Authenticated general API traffic. Falls back to per-instance buckets (abuse protection).
    pub api: RateLimiterConfig<TrustedProxyIpKeyExtractor>,
    /// Expensive bulk and admin writes by authenticated users. Falls back to per-instance
    /// buckets: abuse protection behind authentication, not a credential guard.
    pub write: RateLimiterConfig<TrustedProxyIpKeyExtractor>,
    /// WebDAV Basic Auth password checks per client address, with the `auth` tier's quota in
    /// its own buckets. Refuses while the shared store is unavailable, like `auth`.
    pub webdav_auth: NormalizedStringRateLimiter,
    /// The trusted proxies client addresses are resolved through.
    pub trusted_proxies: aster_forge_utils::net::TrustedProxies,
}

impl RouteLimiters {
    /// Builds every tier from the configured limits and trusted proxies on `limiter`.
    ///
    /// # Errors
    ///
    /// A configured limit GCRA cannot represent.
    pub fn new(
        limiter: &GcraLimiter,
        config: &crate::config::RateLimitConfig,
        trust: &crate::config::NetworkTrustConfig,
        metrics: &RateLimitMetrics,
    ) -> Result<Self> {
        let tier = |id, tier: &crate::config::RateLimitTier, fallback| {
            let limit = GcraLimitConfig::new(tier.seconds_per_request, tier.burst_size)
                .map_err(|error| AsterError::config_error(format!("rate limit {id}: {error}")))?;
            Ok::<_, AsterError>(build_ip_rate_limit_config_with_rejection_response(
                limiter,
                RateLimitTier::new(id, limit, fallback, metrics.clone()),
                trust.trusted_proxies.clone(),
                rate_limit_response,
            ))
        };
        let webdav_auth_limit =
            GcraLimitConfig::new(config.auth.seconds_per_request, config.auth.burst_size).map_err(
                |error| AsterError::config_error(format!("rate limit {WEBDAV_AUTH_TIER}: {error}")),
            )?;
        Ok(Self {
            enabled: config.enabled,
            webdav_auth: NormalizedStringRateLimiter::new(
                config.enabled,
                limiter,
                RateLimitTier::new(
                    WEBDAV_AUTH_TIER,
                    webdav_auth_limit,
                    GcraFallback::Refuse,
                    metrics.clone(),
                ),
            ),
            trusted_proxies: trust.trusted_proxies.clone(),
            auth: tier(AUTH_TIER, &config.auth, GcraFallback::Refuse)?,
            public: tier(PUBLIC_TIER, &config.public, GcraFallback::Local)?,
            api: tier(API_TIER, &config.api, GcraFallback::Local)?,
            write: tier(WRITE_TIER, &config.write, GcraFallback::Local)?,
        })
    }
}

/// Builds the process's one limiter on `cache`, running its GCRA startup checks once: on Redis,
/// the server version and the eviction setting `config.redis_eviction` accepts. A Redis
/// configuration that fell back to the memory cache at startup yields an in-process limiter
/// (`CacheScope::Process`), logged here so per-instance limits are visible. `time_source` is the
/// process's one time source.
///
/// # Errors
///
/// A configuration error when a check fails: the server refuses to start.
pub async fn start_rate_limiter(
    cache: std::sync::Arc<dyn aster_forge_cache::CacheBackend>,
    config: &crate::config::RateLimitConfig,
    time_source: std::sync::Arc<dyn aster_forge_utils::time::TimeSource>,
) -> Result<GcraLimiter> {
    let limiter = GcraLimiter::new(cache, config.redis_eviction, time_source)
        .await
        .map_err(|error| {
            AsterError::config_error(format!(
                "the shared rate limiter cannot start (these checks run even with \
                 [rate_limit] enabled = false): {error}"
            ))
        })?;
    tracing::info!(
        scope = limiter.scope().as_str(),
        backend = limiter.backend_name(),
        "rate limiting started"
    );
    Ok(limiter)
}

/// The rate-limit decision metrics of `recorder`'s provider, or none without one.
///
/// # Errors
///
/// The provider refused the instruments (registered twice).
pub fn route_limit_metrics(
    recorder: &aster_drive_metrics::SharedMetricsRecorder,
) -> Result<RateLimitMetrics> {
    Ok(match recorder.forge_recorder().provider() {
        Some(provider) => RateLimitMetrics::new(std::sync::Arc::new(
            RateLimitClientMetrics::new(&provider)
                .map_err(|error| AsterError::config_error(error.to_string()))?,
        )),
        None => RateLimitMetrics::disabled(),
    })
}

fn rate_limit_response(wait_time: u64, mut response: HttpResponseBuilder) -> HttpResponse {
    let message = format!("Too Many Requests, retry after {wait_time}s");
    response
        // Forge sets Retry-After. Preserve Drive's other rejection header with the same delay.
        .insert_header(("X-RateLimit-After", wait_time.to_string()))
        .json(crate::api::response::failure(
            ApiErrorCode::RateLimited,
            &message,
        ))
}

#[cfg(test)]
mod tests;
