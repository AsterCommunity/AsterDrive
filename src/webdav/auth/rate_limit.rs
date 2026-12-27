//! WebDAV Basic Auth 的 IP 限流。

use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;

use actix_web::HttpRequest;
use aster_forge_cache::{
    CacheBackend, GcraFallback, GcraLimitConfig, GcraLimiter, RedisEvictionPolicy,
};
use aster_forge_middleware::rate_limit::{
    NormalizedStringRateLimiter, RateLimitEnforcement, RateLimitMetrics, RateLimitTier,
};
use aster_forge_utils::net::TrustedProxies;
use aster_forge_utils::reverse_dns::ReverseDns;
use aster_forge_utils::time::{SystemClock, TimeSource};
use tokio::sync::OnceCell;

use crate::config::RateLimitTier as DriveRateLimitTier;

const IP_TIER_ID: ReverseDns = ReverseDns::new("com.astercosm.drive.rate-limit.webdav-auth");

type IpLimiter = NormalizedStringRateLimiter;

#[derive(Clone)]
pub(crate) struct WebdavAuthProtection {
    enabled: bool,
    tier: Option<GcraLimitConfig>,
    trusted_proxies: TrustedProxies,
    ip_limiter: Arc<OnceCell<IpLimiter>>,
}

impl WebdavAuthProtection {
    pub(crate) fn new(tier: &DriveRateLimitTier, trusted_proxies: TrustedProxies) -> Self {
        let enabled = tier.enabled;
        let tier = match GcraLimitConfig::new(tier.seconds_per_request, tier.burst_size) {
            Ok(limit) => Some(limit),
            Err(error) => {
                tracing::error!(error = %error, "invalid WebDAV auth rate-limit tier");
                None
            }
        };
        Self {
            enabled,
            tier,
            trusted_proxies,
            ip_limiter: Arc::new(OnceCell::new()),
        }
    }

    pub(super) async fn client_address(
        &self,
        request: &HttpRequest,
    ) -> aster_forge_utils::net::ClientAddress {
        let peer = request
            .peer_addr()
            .map(|address| address.ip())
            .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
        self.trusted_proxies.client_address(
            peer,
            request
                .headers()
                .get_all("x-forwarded-for")
                .map(|value| value.to_str().ok()),
        )
    }

    async fn client_ip(&self, request: &HttpRequest) -> IpAddr {
        self.client_address(request).await.ip()
    }

    pub(super) async fn check_ip(
        &self,
        request: &HttpRequest,
        cache: Arc<dyn CacheBackend>,
    ) -> Result<(), u64> {
        if !self.enabled {
            return Ok(());
        }
        let Some(tier) = self.tier else {
            return Ok(());
        };
        let limiter = match self
            .ip_limiter
            .get_or_try_init(|| async {
                let gcra = GcraLimiter::new(
                    cache,
                    RedisEvictionPolicy::RequireNoEviction,
                    Arc::new(SystemClock) as Arc<dyn TimeSource>,
                )
                .await
                .map_err(|error| {
                    tracing::error!(error = %error, "WebDAV auth limiter could not start");
                })?;
                Ok::<_, ()>(NormalizedStringRateLimiter::new(
                    RateLimitEnforcement::Enforced,
                    &gcra,
                    RateLimitTier::new(
                        IP_TIER_ID,
                        tier,
                        GcraFallback::Refuse,
                        RateLimitMetrics::disabled(),
                    ),
                ))
            })
            .await
        {
            Ok(limiter) => limiter,
            Err(()) => return Ok(()),
        };
        let client_ip = self.client_ip(request).await;
        limiter
            .check(&client_ip.to_string())
            .await
            .map_or(Ok(()), |rejection| {
                Err(rejection.retry_after_seconds().max(1))
            })
    }
}
