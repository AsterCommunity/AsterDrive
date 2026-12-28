//! AsterDrive rate-limit policy on Forge's deployment-wide GCRA tiers.
//!
//! Forge owns client-address resolution, the GCRA limiter and the Actix middleware.
//! Drive names its four tiers, their explicit outage fallback, and the `429` envelope:
//! on a Redis cache one tier enforces one limit across every instance; on the memory
//! cache each instance keeps its own buckets.

use std::sync::Arc;

use actix_web::HttpResponseBuilder;
use actix_web::middleware::Condition;
use aster_forge_cache::{
    CacheBackend, GcraFallback, GcraLimitConfig, GcraLimiter, RedisEvictionPolicy,
};
use aster_forge_middleware::rate_limit::actix::{
    ClientAddressKeyExtractor, RateLimit, RateLimitTierHandle, RateLimits as ForgeRateLimits,
};
use aster_forge_middleware::rate_limit::{
    RateLimitClientMetrics, RateLimitEnforcement, RateLimitMetrics, RateLimitRejection,
    RateLimitTier,
};
use aster_forge_utils::reverse_dns::ReverseDns;
use aster_forge_utils::time::TimeSource;

use crate::api::api_error_code::ApiErrorCode;
use crate::errors::{AsterError, Result};

/// Forwarded request limiter installed per worker app.
///
/// `Condition` is not `Clone`: ask a [`RateLimits`] accessor once per scope and install
/// the returned value. Values built from the same tier share one quota state.
pub type RateLimitMiddleware = Condition<RateLimit<ClientAddressKeyExtractor>>;

// One reverse-DNS id per tier: a shared cache keys buckets by it, so two tiers with
// the same id would share quota.
const AUTH_TIER_ID: ReverseDns = ReverseDns::new("com.astercosm.drive.rate-limit.auth");
const PUBLIC_TIER_ID: ReverseDns = ReverseDns::new("com.astercosm.drive.rate-limit.public");
const API_TIER_ID: ReverseDns = ReverseDns::new("com.astercosm.drive.rate-limit.api");
const WRITE_TIER_ID: ReverseDns = ReverseDns::new("com.astercosm.drive.rate-limit.write");

/// The process's one GCRA limiter on its cache, past the startup checks.
///
/// The checks run even while every tier's `enabled` switch is off, because the cache may
/// be shared across instances.
///
/// # Errors
///
/// A configuration error when the cache's GCRA startup checks fail (Redis version
/// or eviction policy); the node refuses to start.
pub async fn start_rate_limiter(
    cache: Arc<dyn CacheBackend>,
    eviction: RedisEvictionPolicy,
    time_source: Arc<dyn TimeSource>,
) -> Result<GcraLimiter> {
    let limiter = GcraLimiter::new(cache, eviction, time_source)
        .await
        .map_err(|error| {
            AsterError::config_error(format!(
                "the shared rate limiter cannot start (its checks run even with \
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

/// The rate-limit decision metrics on `recorder`'s Forge provider, or none without one.
///
/// # Errors
///
/// The provider refused the instruments (registered twice).
pub fn rate_limit_metrics(
    recorder: &aster_drive_metrics::SharedMetricsRecorder,
) -> Result<RateLimitMetrics> {
    Ok(match recorder.forge_recorder().provider() {
        Some(provider) => RateLimitMetrics::new(Arc::new(
            RateLimitClientMetrics::new(&provider)
                .map_err(|error| AsterError::config_error(error.to_string()))?,
        )),
        None => RateLimitMetrics::disabled(),
    })
}

/// Drive's four request tiers built once in Forge's multi-tier set on the process's
/// [`GcraLimiter`].
///
/// Every HTTP worker installs middleware from the same handle, so on a shared cache the
/// tiers enforce one limit across the deployment and on a memory cache per process. Each
/// tier names its own fallback while the shared cache is unavailable: the `auth` tier
/// guards credentials and refuses, while `public`, `api` and `write` keep serving on
/// this instance's local buckets.
pub struct RateLimits {
    auth: RateLimitTierHandle<ClientAddressKeyExtractor>,
    public: RateLimitTierHandle<ClientAddressKeyExtractor>,
    api: RateLimitTierHandle<ClientAddressKeyExtractor>,
    write: RateLimitTierHandle<ClientAddressKeyExtractor>,
}

impl RateLimits {
    /// Builds every tier on `limiter` from Drive's static rate-limit configuration.
    ///
    /// # Errors
    ///
    /// A configuration error when a tier's parameters are outside Forge's GCRA span.
    pub fn new(
        limiter: &GcraLimiter,
        config: &crate::config::RateLimitConfig,
        metrics: &RateLimitMetrics,
    ) -> Result<Self> {
        let mut limits = ForgeRateLimits::new(limiter);
        Ok(Self {
            auth: add_tier(
                &mut limits,
                AUTH_TIER_ID,
                &config.auth,
                GcraFallback::Refuse,
                metrics,
            )?,
            public: add_tier(
                &mut limits,
                PUBLIC_TIER_ID,
                &config.public,
                GcraFallback::Local,
                metrics,
            )?,
            api: add_tier(
                &mut limits,
                API_TIER_ID,
                &config.api,
                GcraFallback::Local,
                metrics,
            )?,
            write: add_tier(
                &mut limits,
                WRITE_TIER_ID,
                &config.write,
                GcraFallback::Local,
                metrics,
            )?,
        })
    }

    /// Middleware for credential and auth-flow endpoints.
    pub fn auth(&self) -> RateLimitMiddleware {
        self.auth.middleware()
    }

    /// Middleware for anonymous public endpoints.
    pub fn public(&self) -> RateLimitMiddleware {
        self.public.middleware()
    }

    /// Middleware for authenticated reads and writes.
    pub fn api(&self) -> RateLimitMiddleware {
        self.api.middleware()
    }

    /// Middleware for expensive bulk and admin write operations.
    pub fn write(&self) -> RateLimitMiddleware {
        self.write.middleware()
    }
}

fn add_tier(
    limits: &mut ForgeRateLimits,
    id: ReverseDns,
    tier: &crate::config::RateLimitTier,
    fallback: GcraFallback,
    metrics: &RateLimitMetrics,
) -> Result<RateLimitTierHandle<ClientAddressKeyExtractor>> {
    let limit =
        GcraLimitConfig::new(tier.seconds_per_request, tier.burst_size).map_err(|error| {
            AsterError::config_error(format!("invalid rate limit tier {id}: {error}"))
        })?;
    let enforcement = if tier.enabled {
        RateLimitEnforcement::Enforced
    } else {
        RateLimitEnforcement::Disabled
    };
    limits
        .add(
            RateLimitTier::new(id, limit, fallback, metrics.clone()),
            enforcement,
            ClientAddressKeyExtractor::new(rate_limit_response, missing_address_response),
        )
        .map_err(|error| AsterError::config_error(error.to_string()))
}

/// Drive's standard internal-error envelope, as `AsterError::internal_error` renders it.
fn missing_address_response(mut response: HttpResponseBuilder) -> actix_web::HttpResponse {
    response.json(crate::api::response::failure(
        ApiErrorCode::InternalServerError,
        "Internal Server Error",
    ))
}

fn rate_limit_response(
    rejection: RateLimitRejection,
    mut response: HttpResponseBuilder,
) -> actix_web::HttpResponse {
    let wait_time = rejection.retry_after_seconds();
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
pub(crate) mod test_support;
#[cfg(test)]
mod tests;
