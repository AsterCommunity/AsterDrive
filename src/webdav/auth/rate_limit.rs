//! The per-IP limit on WebDAV Basic Auth password checks.
//!
//! Only a password check (an authentication cache miss) consumes the limit: a cached credential
//! is never hashed again. The limit uses the `auth` tier's quota on the process's shared GCRA
//! limiter, in its own bucket namespace so WebDAV clients and web login do not drain each other,
//! and refuses while the shared store is unavailable, like every credential guard. The
//! per-identifier login failure backoff lives in the credential verifier
//! (`services::auth::credentials`).

use std::net::{IpAddr, Ipv4Addr};

use actix_web::HttpRequest;
use aster_forge_middleware::shared::rate_limit::NormalizedStringRateLimiter;

use crate::api::middleware::rate_limit::RouteLimiters;

/// The WebDAV Basic Auth limit and the trusted proxies client addresses are resolved through.
#[derive(Clone)]
pub(crate) struct WebdavAuthProtection {
    limiter: NormalizedStringRateLimiter,
    trusted_proxies: aster_forge_utils::net::TrustedProxies,
}

impl WebdavAuthProtection {
    /// The protection of the route limiters.
    pub(crate) fn new(limiters: &RouteLimiters) -> Self {
        Self {
            limiter: limiters.webdav_auth.clone(),
            trusted_proxies: limiters.trusted_proxies.clone(),
        }
    }

    /// The client address of `request` through the trusted proxies (`X-Forwarded-For` counts
    /// only from a trusted peer); a request without a peer address uses the limiter's localhost
    /// bucket.
    pub(super) fn client_ip(&self, request: &HttpRequest) -> IpAddr {
        let peer = request
            .peer_addr()
            .map_or(IpAddr::V4(Ipv4Addr::LOCALHOST), |address| address.ip());
        aster_forge_middleware::actix::client_ip::real_ip_from_headers(
            request.headers(),
            peer,
            &self.trusted_proxies,
        )
    }

    /// Admits one password check from `client_ip`, or the seconds to wait.
    pub(super) async fn check(&self, client_ip: IpAddr) -> Result<(), u64> {
        match self.limiter.check(&client_ip.to_string()).await {
            None => Ok(()),
            Some(rejection) => Err(rejection.retry_after_seconds().max(1)),
        }
    }
}

/// A protection on an in-process limiter with `tier`'s quota, for tests.
#[cfg(test)]
pub(crate) async fn test_protection(
    enabled: bool,
    tier: crate::config::RateLimitTier,
    trusted_proxies: aster_forge_utils::net::TrustedProxies,
) -> WebdavAuthProtection {
    let limiters = RouteLimiters::new(
        &crate::runtime::test_support::memory_rate_limiter().await,
        &crate::config::RateLimitConfig {
            enabled,
            auth: tier,
            ..Default::default()
        },
        &crate::config::NetworkTrustConfig { trusted_proxies },
        &aster_forge_middleware::shared::rate_limit::RateLimitMetrics::disabled(),
    )
    .expect("test rate-limit tiers should build");
    WebdavAuthProtection::new(&limiters)
}
