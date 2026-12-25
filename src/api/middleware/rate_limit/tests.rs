use std::num::{NonZeroU32, NonZeroU64};
use std::sync::Arc;

use actix_web::http::StatusCode;
use actix_web::{App, HttpResponse, test, web};
use aster_forge_cache::{
    CacheBackendFailurePolicy, CacheConfig, CacheMetrics, GcraLimiter, RedisEvictionPolicy,
};
use aster_forge_middleware::client_ip::actix::ClientAddressMiddleware;
use aster_forge_middleware::rate_limit::RateLimitMetrics;
use aster_forge_utils::net::TrustedProxies;

use super::{RateLimits, start_rate_limiter};

async fn memory_limiter() -> GcraLimiter {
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
        Arc::new(aster_forge_utils::time::SystemClock),
    )
    .await
    .expect("a memory limiter should start")
}

fn tier(seconds_per_request: u64, burst_size: u32) -> crate::config::RateLimitTier {
    crate::config::RateLimitTier {
        seconds_per_request: NonZeroU64::new(seconds_per_request).unwrap(),
        burst_size: NonZeroU32::new(burst_size).unwrap(),
    }
}

#[actix_web::test]
async fn trusted_proxy_buckets_and_rejection_envelope_are_preserved() {
    let limiter = memory_limiter().await;
    let config = crate::config::RateLimitConfig {
        enabled: true,
        api: tier(3600, 2),
        ..Default::default()
    };
    let limits = RateLimits::new(&limiter, &config, &RateLimitMetrics::disabled()).unwrap();
    let trusted = TrustedProxies::parse(&["10.0.0.0/8"]).unwrap();
    let app = test::init_service(
        App::new().wrap(ClientAddressMiddleware::new(trusted)).service(
            web::resource("/probe")
                .wrap(limits.api())
                .route(web::post().to(HttpResponse::Ok)),
        ),
    )
    .await;
    // Trusted peers share client buckets; untrusted peers ignore forwarded headers.
    for (peer, forwarded, expected) in [
        (Some("10.0.0.1:1234"), "192.0.2.10, 10.1.0.1", 200),
        (Some("10.0.0.2:1234"), "192.0.2.10", 200),
        (Some("10.0.0.1:1234"), "192.0.2.10", 429),
        (Some("10.0.0.1:1234"), "192.0.2.11", 200),
        (Some("192.0.2.10:1234"), "192.0.2.11", 429),
        (None, "192.0.2.10", 500),
    ] {
        let mut request = test::TestRequest::post()
            .uri("/probe")
            .insert_header(("X-Forwarded-For", forwarded));
        if let Some(peer) = peer {
            request = request.peer_addr(peer.parse().unwrap());
        }
        let response = test::call_service(&app, request.to_request()).await;
        assert_eq!(
            response.status(),
            StatusCode::from_u16(expected).unwrap(),
            "peer={peer:?}, xff={forwarded}"
        );
        if response.status() == StatusCode::TOO_MANY_REQUESTS {
            let retry_after = response.headers().get("Retry-After").unwrap();
            assert_eq!(
                response.headers().get("X-RateLimit-After"),
                Some(retry_after)
            );
            let delay: u64 = retry_after.to_str().unwrap().parse().unwrap();
            assert!((1..=3600).contains(&delay));
            let payload: serde_json::Value = test::read_body_json(response).await;
            assert_eq!(
                payload["code"],
                crate::api::api_error_code::ApiErrorCode::RateLimited.as_str()
            );
            assert_eq!(
                payload["msg"],
                format!("Too Many Requests, retry after {delay}s")
            );
        } else {
            assert!(!response.headers().contains_key("Retry-After"));
            assert!(!response.headers().contains_key("X-RateLimit-After"));
        }
    }
}

#[actix_web::test]
async fn independent_worker_apps_consume_the_same_auth_allowance_and_disabled_passes() {
    let limiter = memory_limiter().await;
    let config = crate::config::RateLimitConfig {
        enabled: true,
        auth: tier(3600, 1),
        ..Default::default()
    };
    let shared = RateLimits::new(&limiter, &config, &RateLimitMetrics::disabled()).unwrap();
    let app_one = test::init_service(
        App::new().wrap(ClientAddressMiddleware::new(TrustedProxies::default())).service(
            web::resource("/probe")
                .wrap(shared.auth())
                .route(web::post().to(|| async { HttpResponse::Ok().finish() })),
        ),
    )
    .await;
    let app_two = test::init_service(
        App::new().wrap(ClientAddressMiddleware::new(TrustedProxies::default())).service(
            web::resource("/probe")
                .wrap(shared.auth())
                .route(web::post().to(|| async { HttpResponse::Ok().finish() })),
        ),
    )
    .await;
    let peer = "192.0.2.10:1234".parse().unwrap();
    assert_eq!(
        test::call_service(
            &app_one,
            test::TestRequest::post()
                .uri("/probe")
                .peer_addr(peer)
                .to_request()
        )
        .await
        .status(),
        200
    );
    assert_eq!(
        test::call_service(
            &app_two,
            test::TestRequest::post()
                .uri("/probe")
                .peer_addr(peer)
                .to_request()
        )
        .await
        .status(),
        429
    );

    let disabled = crate::config::RateLimitConfig {
        enabled: false,
        ..config
    };
    let disabled_limits = RateLimits::new(&limiter, &disabled, &RateLimitMetrics::disabled()).unwrap();
    let app_disabled = test::init_service(
        App::new().wrap(ClientAddressMiddleware::new(TrustedProxies::default())).service(
            web::resource("/probe")
                .wrap(disabled_limits.auth())
                .route(web::post().to(|| async { HttpResponse::Ok().finish() })),
        ),
    )
    .await;
    assert_eq!(
        test::call_service(
            &app_disabled,
            test::TestRequest::post()
                .uri("/probe")
                .peer_addr(peer)
                .to_request()
        )
        .await
        .status(),
        200
    );
}

#[tokio::test]
async fn out_of_span_tier_is_rejected_at_startup() {
    let limiter = memory_limiter().await;
    let config = crate::config::RateLimitConfig {
        enabled: true,
        api: tier(u64::MAX, u32::MAX),
        ..Default::default()
    };
    assert!(RateLimits::new(&limiter, &config, &RateLimitMetrics::disabled()).is_err());
}
