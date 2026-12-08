use aster_forge_cache::CacheConfig;
use aster_forge_cache::{CacheExt, CacheMetrics, CacheScope, RedisEvictionPolicy};
use testcontainers::{
    GenericImage, ImageExt,
    core::{IntoContainerPort, WaitFor},
    runners::AsyncRunner,
};

fn cache_config(backend: &str, default_ttl: u64) -> CacheConfig {
    CacheConfig {
        backend: backend.to_string(),
        endpoint: Default::default(),
        default_ttl,
    }
}

#[tokio::test]
async fn test_create_cache_memory_backend_preserves_runtime_semantics() {
    let cache = aster_forge_cache::create_cache(
        &cache_config("memory", 60),
        aster_forge_cache::CacheBackendFailurePolicy::ReturnError,
        CacheMetrics::disabled(),
    )
    .await
    .expect("the test cache should build");

    assert_eq!(cache.backend_name(), "memory");
    cache.health_check().await.unwrap();
    cache.set_bytes("stored", b"value".to_vec(), Some(60)).await;
    assert_eq!(cache.get_bytes("stored").await, Some(b"value".to_vec()));
    assert_eq!(cache.take_bytes("stored").await, Some(b"value".to_vec()));
    assert_eq!(cache.take_bytes("stored").await, None);
    assert!(
        cache
            .set_bytes_if_absent("reservation", b"first".to_vec(), Some(60))
            .await
    );
    assert!(
        !cache
            .set_bytes_if_absent("reservation", b"second".to_vec(), Some(60))
            .await
    );

    cache.delete("reservation").await;
    assert!(
        cache
            .set_bytes_if_absent("reservation", b"third".to_vec(), Some(60))
            .await
    );
}

#[tokio::test]
async fn test_memory_cache_round_trips_json_and_ignores_invalid_json() {
    let cache = aster_forge_cache::create_cache(
        &cache_config("memory", 60),
        aster_forge_cache::CacheBackendFailurePolicy::ReturnError,
        CacheMetrics::disabled(),
    )
    .await
    .expect("the test cache should build");

    assert_eq!(cache.backend_name(), "memory");
    cache.set("json", &vec!["alpha", "beta"], Some(60)).await;
    let stored = cache.get::<Vec<String>>("json").await.unwrap();
    assert_eq!(stored, vec!["alpha".to_string(), "beta".to_string()]);

    cache
        .set_bytes("json", b"not-json".to_vec(), Some(60))
        .await;
    assert_eq!(cache.get::<Vec<String>>("json").await, None);
}

#[tokio::test]
async fn test_unknown_cache_backend_is_a_configuration_error() {
    // A configuration error never falls back to memory, whatever the availability policy.
    for policy in [
        aster_forge_cache::CacheBackendFailurePolicy::ReturnError,
        aster_forge_cache::CacheBackendFailurePolicy::FallbackToMemory,
    ] {
        let refused = aster_forge_cache::create_cache(
            &cache_config("unknown-backend", 60),
            policy,
            CacheMetrics::disabled(),
        )
        .await;

        assert!(matches!(
            refused,
            Err(aster_forge_cache::CacheError::InvalidConfiguration { .. })
        ));
    }
}

#[tokio::test]
async fn test_memory_cache_delete_and_invalidate_prefix_remove_entries_and_reservations() {
    let cache = aster_forge_cache::create_cache(
        &cache_config("memory", 60),
        aster_forge_cache::CacheBackendFailurePolicy::ReturnError,
        CacheMetrics::disabled(),
    )
    .await
    .expect("the test cache should build");

    cache.set_bytes("folder:1", b"one".to_vec(), Some(60)).await;
    cache.set_bytes("folder:2", b"two".to_vec(), Some(60)).await;
    cache
        .set_bytes("other:1", b"three".to_vec(), Some(60))
        .await;
    assert!(
        cache
            .set_bytes_if_absent("folder:reserved", b"reserved".to_vec(), Some(60))
            .await
    );

    cache.invalidate_prefix("folder:").await;

    assert_eq!(cache.get_bytes("folder:1").await, None);
    assert_eq!(cache.get_bytes("folder:2").await, None);
    assert_eq!(cache.get_bytes("other:1").await, Some(b"three".to_vec()));
    assert!(
        cache
            .set_bytes_if_absent("folder:reserved", b"new".to_vec(), Some(60))
            .await
    );

    cache.delete("other:1").await;
    assert_eq!(cache.get_bytes("other:1").await, None);
}

#[tokio::test]
async fn test_memory_cache_set_if_absent_is_atomic_for_concurrent_callers() {
    let cache = aster_forge_cache::create_cache(
        &cache_config("memory", 60),
        aster_forge_cache::CacheBackendFailurePolicy::ReturnError,
        CacheMetrics::disabled(),
    )
    .await
    .expect("the test cache should build");
    let mut tasks = Vec::new();

    for i in 0..24 {
        let cache = cache.clone();
        tasks.push(tokio::spawn(async move {
            cache
                .set_bytes_if_absent("nonce", format!("value-{i}").into_bytes(), Some(60))
                .await
        }));
    }

    let inserted = futures::future::join_all(tasks)
        .await
        .into_iter()
        .map(|result| result.expect("cache reservation task should not panic"))
        .filter(|value| *value)
        .count();

    assert_eq!(inserted, 1);
    assert!(cache.get_bytes("nonce").await.is_some());
}

#[tokio::test]
async fn test_memory_cache_zero_ttl_entries_expire_immediately() {
    let cache = aster_forge_cache::create_cache(
        &cache_config("memory", 60),
        aster_forge_cache::CacheBackendFailurePolicy::ReturnError,
        CacheMetrics::disabled(),
    )
    .await
    .expect("the test cache should build");

    cache.set_bytes("expired", b"value".to_vec(), Some(0)).await;
    assert_eq!(cache.get_bytes("expired").await, None);

    assert!(
        cache
            .set_bytes_if_absent("zero-reservation", b"first".to_vec(), Some(0))
            .await
    );
    assert_eq!(cache.get_bytes("zero-reservation").await, None);
    assert!(
        cache
            .set_bytes_if_absent("zero-reservation", b"second".to_vec(), Some(0))
            .await
    );
}

#[tokio::test]
async fn test_unreachable_redis_falls_back_to_memory_under_the_fallback_policy() {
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
    cache
        .set_bytes("fallback", b"value".to_vec(), Some(60))
        .await;
    assert_eq!(cache.get_bytes("fallback").await, Some(b"value".to_vec()));
}

#[tokio::test]
async fn test_redis_cache_round_trips_against_real_redis_container() {
    let container = GenericImage::new("redis", "7-alpine")
        .with_exposed_port(IntoContainerPort::tcp(6379))
        .with_wait_for(WaitFor::message_on_stdout("Ready to accept connections"))
        .start()
        .await
        .expect("failed to start Redis test container");
    let port = container
        .get_host_port_ipv4(IntoContainerPort::tcp(6379))
        .await
        .expect("resolve mapped Redis port");
    let cache = aster_forge_cache::create_cache(
        &CacheConfig {
            backend: "redis".to_string(),
            endpoint: format!("redis://127.0.0.1:{port}/0").into(),
            default_ttl: 60,
        },
        aster_forge_cache::CacheBackendFailurePolicy::ReturnError,
        CacheMetrics::disabled(),
    )
    .await
    .expect("the test cache should build");

    assert_eq!(cache.backend_name(), "redis");
    cache.health_check().await.unwrap();

    cache.set("json", &vec!["alpha", "beta"], Some(60)).await;
    assert_eq!(
        cache.get::<Vec<String>>("json").await.unwrap(),
        vec!["alpha".to_string(), "beta".to_string()]
    );

    cache.set_bytes("bytes", b"value".to_vec(), Some(60)).await;
    assert_eq!(cache.get_bytes("bytes").await, Some(b"value".to_vec()));

    assert!(
        cache
            .set_bytes_if_absent("nonce", b"first".to_vec(), Some(60))
            .await
    );
    assert!(
        !cache
            .set_bytes_if_absent("nonce", b"second".to_vec(), Some(60))
            .await
    );
    assert_eq!(cache.get_bytes("nonce").await, Some(b"first".to_vec()));

    cache.set_bytes("folder:1", b"one".to_vec(), Some(60)).await;
    cache.set_bytes("folder:2", b"two".to_vec(), Some(60)).await;
    cache
        .set_bytes("other:1", b"three".to_vec(), Some(60))
        .await;
    cache.invalidate_prefix("folder:").await;
    assert_eq!(cache.get_bytes("folder:1").await, None);
    assert_eq!(cache.get_bytes("folder:2").await, None);
    assert_eq!(cache.get_bytes("other:1").await, Some(b"three".to_vec()));

    cache.delete("other:1").await;
    assert_eq!(cache.get_bytes("other:1").await, None);
}

async fn start_redis(
    tag: &str,
    args: &[&str],
) -> (testcontainers::ContainerAsync<GenericImage>, CacheConfig) {
    let mut cmd = vec!["redis-server".to_string()];
    cmd.extend(args.iter().map(|arg| (*arg).to_string()));
    let container = GenericImage::new("redis", tag)
        .with_exposed_port(IntoContainerPort::tcp(6379))
        .with_wait_for(WaitFor::message_on_stdout("Ready to accept connections"))
        .with_cmd(cmd)
        .start()
        .await
        .expect("failed to start Redis test container");
    let port = container
        .get_host_port_ipv4(IntoContainerPort::tcp(6379))
        .await
        .expect("resolve mapped Redis port");
    let config = CacheConfig {
        backend: "redis".to_string(),
        endpoint: format!("redis://127.0.0.1:{port}/0").into(),
        default_ttl: 60,
    };
    (container, config)
}

fn rate_limit_config(redis_eviction: RedisEvictionPolicy) -> aster_drive::config::RateLimitConfig {
    aster_drive::config::RateLimitConfig {
        redis_eviction,
        ..Default::default()
    }
}

#[tokio::test]
async fn rate_limiting_refuses_to_start_on_an_evicting_redis_unless_accepted() {
    let (_container, config) = start_redis(
        "7-alpine",
        &["--maxmemory", "64mb", "--maxmemory-policy", "allkeys-lru"],
    )
    .await;
    let cache = aster_forge_cache::create_cache(
        &config,
        aster_forge_cache::CacheBackendFailurePolicy::ReturnError,
        CacheMetrics::disabled(),
    )
    .await
    .expect("the test cache should build");
    assert_eq!(cache.backend_name(), "redis");

    // The checks guard the shared limiter itself, so disabling the route tiers does not skip them.
    let refused = aster_drive::api::middleware::rate_limit::start_rate_limiter(
        cache.clone(),
        &aster_drive::config::RateLimitConfig {
            enabled: false,
            ..rate_limit_config(RedisEvictionPolicy::RequireNoEviction)
        },
        std::sync::Arc::new(aster_forge_utils::time::SystemClock),
    )
    .await;
    let error = refused
        .err()
        .expect("an evicting Redis must refuse startup");
    match &error {
        aster_forge_cache::GcraStartupError::RedisEvictionUnsafe { policy, .. } => {
            assert_eq!(policy, "allkeys-lru");
        }
        other => panic!("expected the eviction refusal, got {other:?}"),
    }
    // Startup reports it as a configuration error that says the checks ignore `enabled`.
    let startup = aster_drive::errors::AsterError::from(error);
    assert!(
        matches!(startup, aster_drive::errors::AsterError::ConfigError(_)),
        "{startup:?}"
    );
    assert!(
        startup.message().contains("[rate_limit] enabled = false"),
        "{startup}"
    );

    let accepted = aster_drive::api::middleware::rate_limit::start_rate_limiter(
        cache,
        &rate_limit_config(RedisEvictionPolicy::AcceptEvictionRisk),
        std::sync::Arc::new(aster_forge_utils::time::SystemClock),
    )
    .await
    .expect("an accepted eviction risk starts");
    assert_eq!(accepted.scope(), CacheScope::Shared);
}

#[tokio::test]
async fn rate_limiting_refuses_to_start_on_redis_before_5() {
    let (_container, config) = start_redis("4-alpine", &[]).await;
    let cache = aster_forge_cache::create_cache(
        &config,
        aster_forge_cache::CacheBackendFailurePolicy::ReturnError,
        CacheMetrics::disabled(),
    )
    .await
    .expect("the test cache should build");
    assert_eq!(cache.backend_name(), "redis");

    let refused = aster_drive::api::middleware::rate_limit::start_rate_limiter(
        cache,
        &rate_limit_config(RedisEvictionPolicy::AcceptEvictionRisk),
        std::sync::Arc::new(aster_forge_utils::time::SystemClock),
    )
    .await;
    match refused
        .err()
        .expect("Redis 4 has no GCRA support Forge accepts")
    {
        aster_forge_cache::GcraStartupError::RedisVersionUnsupported { found, required } => {
            assert!(found.starts_with("4."), "{found}");
            assert_eq!(required, "5.0");
        }
        other => panic!("expected the version refusal, got {other:?}"),
    }
}

#[actix_web::test]
async fn instances_on_one_redis_share_the_auth_allowance() {
    use actix_web::{App, HttpResponse, test, web};
    use aster_drive::api::middleware::rate_limit::{RouteLimiters, start_rate_limiter};
    use aster_forge_middleware::actix::rate_limit::RateLimit;
    use aster_forge_middleware::shared::rate_limit::RateLimitMetrics;

    let (_container, cache_config) = start_redis("7-alpine", &[]).await;
    let config = aster_drive::config::RateLimitConfig {
        enabled: true,
        auth: aster_drive::config::RateLimitTier {
            seconds_per_request: std::num::NonZeroU64::new(3600).unwrap(),
            burst_size: std::num::NonZeroU32::new(1).unwrap(),
        },
        ..rate_limit_config(RedisEvictionPolicy::RequireNoEviction)
    };
    // Two instances: each builds its own cache connection and limiter, as a process would.
    let mut instances = Vec::new();
    for _ in 0..2 {
        let cache = aster_forge_cache::create_cache(
            &cache_config,
            aster_forge_cache::CacheBackendFailurePolicy::ReturnError,
            CacheMetrics::disabled(),
        )
        .await
        .expect("the test cache should build");
        let limiter = start_rate_limiter(
            cache,
            &config,
            std::sync::Arc::new(aster_forge_utils::time::SystemClock),
        )
        .await
        .unwrap();
        assert_eq!(limiter.scope(), CacheScope::Shared);
        let limiters = RouteLimiters::new(
            &limiter,
            &config,
            &aster_drive::config::NetworkTrustConfig::default(),
            &RateLimitMetrics::disabled(),
        )
        .unwrap();
        instances.push(
            test::init_service(
                App::new().service(
                    web::resource("/probe")
                        .wrap(RateLimit::new(&limiters.auth))
                        .route(web::post().to(|| async { HttpResponse::Ok().finish() })),
                ),
            )
            .await,
        );
    }
    let request = || {
        test::TestRequest::post()
            .uri("/probe")
            .peer_addr("192.0.2.10:1234".parse().unwrap())
            .to_request()
    };

    assert_eq!(
        test::call_service(&instances[0], request()).await.status(),
        200
    );
    assert_eq!(
        test::call_service(&instances[1], request()).await.status(),
        429
    );
}
