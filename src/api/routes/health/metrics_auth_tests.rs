//! Product wiring of the `/health/metrics` scrape authentication: the Forge middleware owns the
//! request parsing and response contract; these tests pin the realm, the route on both roles and
//! the pass-through of a disabled credential.

use actix_web::http::{StatusCode, header};
use actix_web::{App, test, web};
use aster_forge_crypto::{
    PasswordHashPolicy, PasswordHashVerificationLimits, PasswordHashWorkFactor,
    hash_password_with_policy,
};
use aster_forge_metrics::{MetricsBasicAuthConfig, MetricsProvider, ObservabilityConfig};
use base64::{Engine, prelude::BASE64_STANDARD};

fn observability(basic_auth_enabled: bool) -> ObservabilityConfig {
    let policy = PasswordHashPolicy::new(
        PasswordHashWorkFactor::new(8, 1, 1, 32).expect("test work factor"),
        PasswordHashVerificationLimits::default(),
    )
    .expect("test password policy");
    let mut config = ObservabilityConfig::default();
    config.prometheus.enabled = true;
    config.prometheus.basic_auth = Some(MetricsBasicAuthConfig {
        enabled: basic_auth_enabled,
        username: "prometheus".into(),
        password_hash: hash_password_with_policy("pass:with:colons", &policy)
            .expect("test password hash"),
    });
    config
}

fn basic(credentials: &str) -> (header::HeaderName, String) {
    (
        header::AUTHORIZATION,
        format!("Basic {}", BASE64_STANDARD.encode(credentials)),
    )
}

#[actix_web::test]
async fn scrape_route_on_both_roles_challenges_with_the_product_realm() {
    let provider = MetricsProvider::builder()
        .with_prometheus()
        .expect("prometheus exporter")
        .build()
        .expect("metrics provider");
    let recorder = aster_drive_metrics::create_metrics_recorder(provider.clone())
        .expect("metrics recorder");
    recorder.record_file_upload("stream", "success");
    let config = observability(true);
    let auth = super::metrics_basic_auth(&config).expect("product realm is a valid challenge");
    for routes in [super::primary_routes, super::follower_routes] {
        let app = test::init_service(
            App::new()
                .app_data(auth.clone())
                .app_data(web::Data::new(provider.clone()))
                .service(routes(&config)),
        )
        .await;
        for request in [
            test::TestRequest::get().uri("/health/metrics"),
            test::TestRequest::get()
                .uri("/health/metrics")
                .insert_header(basic("prometheus:wrong")),
        ] {
            let response = test::call_service(&app, request.to_request()).await;
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
            assert_eq!(
                response.headers().get(header::WWW_AUTHENTICATE).unwrap(),
                "Basic realm=\"AsterDrive metrics\""
            );
            assert_eq!(
                response.headers().get(header::CACHE_CONTROL).unwrap(),
                "no-store"
            );
            assert!(test::read_body(response).await.is_empty());
        }
        let response = test::call_service(
            &app,
            test::TestRequest::get()
                .uri("/health/metrics")
                .insert_header(basic("prometheus:pass:with:colons"))
                .to_request(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
        assert!(!test::read_body(response).await.is_empty());
        let health =
            test::call_service(&app, test::TestRequest::get().uri("/health").to_request()).await;
        assert_eq!(health.status(), StatusCode::OK);
    }
}

#[actix_web::test]
async fn disabled_or_missing_credential_passes_scrapes_through() {
    let provider = MetricsProvider::builder()
        .with_prometheus()
        .expect("prometheus exporter")
        .build()
        .expect("metrics provider");
    let mut missing = observability(false);
    missing.prometheus.basic_auth = None;
    for config in [observability(false), missing] {
        let auth = super::metrics_basic_auth(&config).expect("product realm is a valid challenge");
        assert!(!auth.enabled());
        let app = test::init_service(
            App::new()
                .app_data(auth)
                .app_data(web::Data::new(provider.clone()))
                .service(super::primary_routes(&config)),
        )
        .await;
        let response = test::call_service(
            &app,
            test::TestRequest::get().uri("/health/metrics").to_request(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
    }
}
