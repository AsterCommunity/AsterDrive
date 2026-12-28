#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]
use std::num::{NonZeroU32, NonZeroU64};

use actix_web::http::StatusCode;
use actix_web::{App, HttpResponse, test, web};
use aster_forge_middleware::client_ip::actix::ClientAddressMiddleware;
use aster_forge_middleware::rate_limit::RateLimitMetrics;
use aster_forge_utils::net::TrustedProxies;

use super::RateLimits;
use super::test_support::{limits as test_limits, memory_limiter};

fn tier(seconds_per_request: u64, burst_size: u32) -> crate::config::RateLimitTier {
    crate::config::RateLimitTier {
        enabled: true,
        seconds_per_request: NonZeroU64::new(seconds_per_request).unwrap(),
        burst_size: NonZeroU32::new(burst_size).unwrap(),
    }
}

#[actix_web::test]
async fn trusted_proxy_buckets_and_rejection_envelope_are_preserved() {
    let config = crate::config::RateLimitConfig {
        api: tier(3600, 2),
        ..Default::default()
    };
    let limits = test_limits(&config).await;
    let trusted = TrustedProxies::parse(&["10.0.0.0/8"]).unwrap();
    let app = test::init_service(
        App::new()
            .wrap(ClientAddressMiddleware::new(trusted))
            .service(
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
            .insert_header(("Host", "localhost"))
            .insert_header(("X-Forwarded-For", forwarded));
        if let Some(peer) = peer {
            request = request.peer_addr(peer.parse().unwrap());
        }
        let response = match test::try_call_service(&app, request.to_request()).await {
            Ok(response) => response,
            Err(error) => {
                assert_eq!(expected, 500, "peer={peer:?}, xff={forwarded}: {error}");
                assert!(error.to_string().contains("no connection peer"));
                continue;
            }
        };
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
    let config = crate::config::RateLimitConfig {
        auth: tier(3600, 1),
        ..Default::default()
    };
    let shared = test_limits(&config).await;
    let app_one = test::init_service(
        App::new()
            .wrap(ClientAddressMiddleware::new(TrustedProxies::default()))
            .service(
                web::resource("/probe")
                    .wrap(shared.auth())
                    .route(web::post().to(|| async { HttpResponse::Ok().finish() })),
            ),
    )
    .await;
    let app_two = test::init_service(
        App::new()
            .wrap(ClientAddressMiddleware::new(TrustedProxies::default()))
            .service(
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
                .insert_header(("Host", "localhost"))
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
                .insert_header(("Host", "localhost"))
                .peer_addr(peer)
                .to_request()
        )
        .await
        .status(),
        429
    );

    let disabled = crate::config::RateLimitConfig {
        auth: crate::config::RateLimitTier {
            enabled: false,
            ..config.auth.clone()
        },
        ..config
    };
    let disabled_limits = test_limits(&disabled).await;
    let app_disabled = test::init_service(
        App::new()
            .wrap(ClientAddressMiddleware::new(TrustedProxies::default()))
            .service(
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
                .insert_header(("Host", "localhost"))
                .peer_addr(peer)
                .to_request()
        )
        .await
        .status(),
        200
    );
}

#[actix_web::test]
async fn default_private_trusted_proxies_apply_to_rate_limit_buckets() {
    let config = crate::config::RateLimitConfig {
        api: tier(3600, 1),
        ..Default::default()
    };
    let limits = test_limits(&config).await;
    let trusted = crate::config::NetworkTrustConfig::default().trusted_proxies;
    let app = test::init_service(
        App::new()
            .wrap(ClientAddressMiddleware::new(trusted))
            .service(
                web::resource("/probe")
                    .wrap(limits.api())
                    .route(web::post().to(HttpResponse::Ok)),
            ),
    )
    .await;
    for (peer, forwarded, expected) in [
        ("10.0.0.5:1234", "203.0.113.10", 200),
        ("10.0.0.5:1234", "203.0.113.10", 429),
        ("10.0.0.5:1234", "203.0.113.11", 200),
        ("203.0.113.9:1234", "203.0.113.10", 200),
        ("203.0.113.9:1234", "203.0.113.11", 429),
    ] {
        let response = test::call_service(
            &app,
            test::TestRequest::post()
                .uri("/probe")
                .insert_header(("Host", "localhost"))
                .insert_header(("X-Forwarded-For", forwarded))
                .peer_addr(peer.parse().unwrap())
                .to_request(),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::from_u16(expected).unwrap(),
            "peer={peer}, xff={forwarded}"
        );
    }
}

#[actix_web::test]
async fn missing_client_address_middleware_returns_drive_internal_error_envelope() {
    let config = crate::config::RateLimitConfig {
        api: tier(3600, 2),
        ..Default::default()
    };
    let limits = test_limits(&config).await;
    let app = test::init_service(
        App::new().service(
            web::resource("/probe")
                .wrap(limits.api())
                .route(web::post().to(HttpResponse::Ok)),
        ),
    )
    .await;
    let error = test::try_call_service(
        &app,
        test::TestRequest::post()
            .uri("/probe")
            .insert_header(("Host", "localhost"))
            .peer_addr("192.0.2.10:1234".parse().unwrap())
            .to_request(),
    )
    .await
    .expect_err("a limited route without ClientAddressMiddleware is refused");
    let response = error.as_response_error().error_response();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        response
            .headers()
            .get(actix_web::http::header::CONTENT_TYPE)
            .unwrap(),
        "application/json"
    );
    assert!(!response.headers().contains_key("Retry-After"));
    assert!(!response.headers().contains_key("X-RateLimit-After"));
    let body = actix_web::body::to_bytes(response.into_body())
        .await
        .unwrap();
    let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        payload,
        serde_json::json!({
            "code": crate::api::api_error_code::ApiErrorCode::InternalServerError.as_str(),
            "msg": "Internal Server Error",
            "error": {"retryable": false},
        })
    );
}

#[actix_web::test]
async fn disabled_tier_passes_without_client_address_middleware() {
    let config = crate::config::RateLimitConfig {
        auth: crate::config::RateLimitTier {
            enabled: false,
            ..tier(3600, 1)
        },
        ..Default::default()
    };
    let limits = test_limits(&config).await;
    let app = test::init_service(
        App::new().service(
            web::resource("/probe")
                .wrap(limits.auth())
                .route(web::post().to(HttpResponse::Ok)),
        ),
    )
    .await;
    for _ in 0..2 {
        let response = test::try_call_service(
            &app,
            test::TestRequest::post()
                .uri("/probe")
                .insert_header(("Host", "localhost"))
                .peer_addr("192.0.2.10:1234".parse().unwrap())
                .to_request(),
        )
        .await
        .expect("a disabled tier must not extract a client address");
        assert_eq!(response.status(), StatusCode::OK);
    }
}

#[tokio::test]
async fn out_of_span_tier_is_rejected_at_startup() {
    let limiter = memory_limiter().await;
    let config = crate::config::RateLimitConfig {
        api: tier(u64::MAX, u32::MAX),
        ..Default::default()
    };
    assert!(RateLimits::new(&limiter, &config, &RateLimitMetrics::disabled()).is_err());
}
