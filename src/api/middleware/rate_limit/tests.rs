use super::{ApiErrorCode, RouteLimiters, start_rate_limiter};
use actix_web::{App, HttpResponse, http::StatusCode, middleware::Condition, test, web};
use aster_forge_cache::{CacheConfig, CacheMetrics, CacheScope};
use aster_forge_middleware::actix::rate_limit::RateLimit;
use aster_forge_middleware::shared::rate_limit::RateLimitMetrics;
use aster_forge_utils::net::TrustedProxies;
use std::num::{NonZeroU32, NonZeroU64};

fn tier(seconds_per_request: u64, burst_size: u32) -> crate::config::RateLimitTier {
    crate::config::RateLimitTier {
        seconds_per_request: NonZeroU64::new(seconds_per_request).unwrap(),
        burst_size: NonZeroU32::new(burst_size).unwrap(),
    }
}

async fn memory_limiters(
    config: &crate::config::RateLimitConfig,
    trusted_proxies: &[&str],
) -> RouteLimiters {
    let cache = aster_forge_cache::create_cache(
        &CacheConfig::default(),
        aster_forge_cache::CacheBackendFailurePolicy::ReturnError,
        CacheMetrics::disabled(),
    )
    .await
    .expect("the test cache should build");
    let limiter = start_rate_limiter(
        cache,
        config,
        std::sync::Arc::new(aster_forge_utils::time::SystemClock),
    )
    .await
    .unwrap();
    let trust = crate::config::NetworkTrustConfig {
        trusted_proxies: TrustedProxies::parse(trusted_proxies).unwrap(),
    };
    RouteLimiters::new(&limiter, config, &trust, &RateLimitMetrics::disabled()).unwrap()
}

#[actix_web::test]
async fn limiter_preserves_burst_and_trusted_proxy_ip_buckets() {
    let config = crate::config::RateLimitConfig {
        enabled: true,
        api: tier(3600, 2),
        ..Default::default()
    };
    let limiters = memory_limiters(&config, &["10.0.0.0/8"]).await;
    let app = test::init_service(
        App::new().service(
            web::resource("/probe")
                .wrap(RateLimit::new(&limiters.api))
                .route(web::post().to(HttpResponse::Ok)),
        ),
    )
    .await;
    // Trusted peers share client buckets; untrusted or absent peers ignore forwarded headers.
    for (peer, forwarded, expected) in [
        (Some("10.0.0.1:1234"), "192.0.2.10, 10.1.0.1", 200),
        (Some("10.0.0.2:1234"), "192.0.2.10", 200),
        (Some("10.0.0.1:1234"), "192.0.2.10", 429),
        (Some("10.0.0.1:1234"), "192.0.2.11", 200),
        (Some("192.0.2.10:1234"), "192.0.2.11", 429),
        (None, "192.0.2.10", 200),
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
            expected,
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
            assert_eq!(payload["code"], ApiErrorCode::RateLimited.as_str());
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
async fn independent_worker_apps_consume_the_same_auth_allowance() {
    let config = crate::config::RateLimitConfig {
        enabled: true,
        auth: tier(3600, 1),
        ..Default::default()
    };
    let shared = memory_limiters(&config, &[]).await;
    let probe = |limiters: RouteLimiters, enabled: bool| {
        App::new().service(
            web::resource("/probe")
                .wrap(Condition::new(enabled, RateLimit::new(&limiters.auth)))
                .route(web::post().to(|| async { HttpResponse::Ok().finish() })),
        )
    };
    let app_one = test::init_service(probe(shared.clone(), config.enabled)).await;
    let app_two = test::init_service(probe(shared.clone(), config.enabled)).await;
    let disabled = test::init_service(probe(shared, false)).await;
    let peer = "192.0.2.10:1234".parse().unwrap();
    let request = || {
        test::TestRequest::post()
            .uri("/probe")
            .peer_addr(peer)
            .to_request()
    };
    assert_eq!(test::call_service(&app_one, request()).await.status(), 200);
    assert_eq!(test::call_service(&app_two, request()).await.status(), 429);
    assert_eq!(test::call_service(&disabled, request()).await.status(), 200);
}

#[actix_web::test]
async fn redis_configuration_that_fell_back_to_memory_limits_in_process() {
    // An unreachable Redis makes the cache fall back to memory at startup (outside cluster
    // deployments). The limiter is then per instance, and the auth tier's
    // `GcraFallback::Refuse` does not refuse: an in-process store is never unavailable.
    // A free local port: the Redis endpoint is valid but nothing answers (an availability
    // failure; a configuration error never falls back).
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("reserve a local port");
    let endpoint = format!("redis://{}/0", listener.local_addr().expect("local port"));
    drop(listener);
    let cache = aster_forge_cache::create_cache(
        &CacheConfig {
            backend: "redis".to_string(),
            endpoint: endpoint.into(),
            default_ttl: 60,
        },
        aster_forge_cache::CacheBackendFailurePolicy::FallbackToMemory,
        CacheMetrics::disabled(),
    )
    .await
    .expect("an unreachable Redis falls back to memory");
    assert_eq!(cache.backend_name(), "memory");
    let config = crate::config::RateLimitConfig {
        enabled: true,
        auth: tier(3600, 1),
        ..Default::default()
    };
    let limiter = start_rate_limiter(
        cache,
        &config,
        std::sync::Arc::new(aster_forge_utils::time::SystemClock),
    )
    .await
    .unwrap();
    assert_eq!(limiter.scope(), CacheScope::Process);

    let limiters = RouteLimiters::new(
        &limiter,
        &config,
        &Default::default(),
        &RateLimitMetrics::disabled(),
    )
    .unwrap();
    let app = test::init_service(
        App::new().service(
            web::resource("/probe")
                .wrap(RateLimit::new(&limiters.auth))
                .route(web::post().to(|| async { HttpResponse::Ok().finish() })),
        ),
    )
    .await;
    let peer = "192.0.2.10:1234".parse().unwrap();
    let request = || {
        test::TestRequest::post()
            .uri("/probe")
            .peer_addr(peer)
            .to_request()
    };
    assert_eq!(test::call_service(&app, request()).await.status(), 200);
    assert_eq!(test::call_service(&app, request()).await.status(), 429);
}
