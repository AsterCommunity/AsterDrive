//! Test helpers that build Drive's rate-limit tiers on an in-memory limiter.

use std::sync::Arc;

use aster_forge_cache::{
    CacheBackendFailurePolicy, CacheConfig, CacheMetrics, GcraLimiter, RedisEvictionPolicy,
};
use aster_forge_middleware::rate_limit::RateLimitMetrics;
use aster_forge_utils::time::SystemClock;

use super::{RateLimits, start_rate_limiter};

/// An in-memory limiter for tests whose eviction checks need no Redis.
pub(crate) async fn memory_limiter() -> GcraLimiter {
    let cache = aster_forge_cache::create_cache(
        &CacheConfig::default(),
        CacheBackendFailurePolicy::ReturnError,
        CacheMetrics::disabled(),
    )
    .await
    .expect("the memory cache should build");
    start_rate_limiter(
        cache,
        RedisEvictionPolicy::RequireNoEviction,
        Arc::new(SystemClock),
    )
    .await
    .expect("a memory limiter should start")
}

/// Builds Drive's rate-limit tiers on an in-memory limiter with `config`'s switches.
pub(crate) async fn limits(config: &crate::config::RateLimitConfig) -> RateLimits {
    let limiter = memory_limiter().await;
    RateLimits::new(&limiter, config, &RateLimitMetrics::disabled())
        .expect("rate limits should build")
}
