use aster_forge_cache::{
    CacheBackend, CacheBackendFailurePolicy, CacheConfig, CacheExt, CacheGroup, CacheMetrics,
    CacheScope, FillOutcome, SetIfAbsent, create_cache,
};
use aster_forge_utils::url::CredentialedUrl;
use std::sync::Arc;
use testcontainers::{
    GenericImage,
    core::{IntoContainerPort, WaitFor},
    runners::AsyncRunner,
};

async fn configured_cache(config: &CacheConfig) -> Arc<dyn CacheBackend> {
    create_cache(
        config,
        CacheBackendFailurePolicy::ReturnError,
        CacheMetrics::disabled(),
    )
    .await
    .expect("the configured cache builds")
}

fn cache_config(backend: &str, default_ttl: u64) -> CacheConfig {
    CacheConfig {
        backend: backend.to_string(),
        endpoint: CredentialedUrl::default(),
        default_ttl,
    }
}

#[tokio::test]
async fn test_create_cache_memory_backend_preserves_runtime_semantics() {
    let cache = configured_cache(&cache_config("memory", 60)).await;

    assert_eq!(cache.backend_name(), "memory");
    cache.health_check().await.unwrap();
    cache.set_bytes("stored", b"value".to_vec(), Some(60)).await;
    assert_eq!(cache.get_bytes("stored").await, Some(b"value".to_vec()));
    assert_eq!(cache.take_bytes("stored").await, Some(b"value".to_vec()));
    assert_eq!(cache.take_bytes("stored").await, None);
    assert_eq!(
        cache
            .set_bytes_if_absent("reservation", b"first".to_vec(), Some(60))
            .await,
        SetIfAbsent::Claimed
    );
    assert_eq!(
        cache
            .set_bytes_if_absent("reservation", b"second".to_vec(), Some(60))
            .await,
        SetIfAbsent::NotClaimed
    );

    cache.delete("reservation").await;
    assert_eq!(
        cache
            .set_bytes_if_absent("reservation", b"third".to_vec(), Some(60))
            .await,
        SetIfAbsent::Claimed
    );
}

#[tokio::test]
async fn test_memory_cache_round_trips_json_and_ignores_invalid_json() {
    let cache = configured_cache(&cache_config("memory", 60)).await;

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
async fn test_memory_cache_delete_and_delete_many_remove_entries_and_reservations() {
    let cache = configured_cache(&cache_config("memory", 60)).await;

    cache.set_bytes("folder:1", b"one".to_vec(), Some(60)).await;
    cache.set_bytes("folder:2", b"two".to_vec(), Some(60)).await;
    cache
        .set_bytes("other:1", b"three".to_vec(), Some(60))
        .await;
    assert_eq!(
        cache
            .set_bytes_if_absent("folder:reserved", b"reserved".to_vec(), Some(60))
            .await,
        SetIfAbsent::Claimed
    );

    cache
        .delete_many(&[
            "folder:1".to_string(),
            "folder:2".to_string(),
            "folder:reserved".to_string(),
        ])
        .await;

    assert_eq!(cache.get_bytes("folder:1").await, None);
    assert_eq!(cache.get_bytes("folder:2").await, None);
    assert_eq!(cache.get_bytes("other:1").await, Some(b"three".to_vec()));
    assert_eq!(
        cache
            .set_bytes_if_absent("folder:reserved", b"new".to_vec(), Some(60))
            .await,
        SetIfAbsent::Claimed
    );

    cache.delete("other:1").await;
    assert_eq!(cache.get_bytes("other:1").await, None);
}

#[tokio::test]
async fn test_memory_cache_invalidate_group_removes_only_its_entries() {
    let cache = configured_cache(&cache_config("memory", 60)).await;
    let group = CacheGroup::new("folder");
    for (leaf, value) in [("1", "one"), ("2", "two")] {
        let lookup = cache.lookup::<String>(&group, leaf).await;
        assert_eq!(lookup.value, None);
        assert_eq!(
            cache.fill(lookup.fill, &value, Some(60)).await,
            FillOutcome::Stored
        );
    }
    cache
        .set_bytes("other:1", b"three".to_vec(), Some(60))
        .await;

    cache.invalidate_group(&group).await;

    assert_eq!(cache.lookup::<String>(&group, "1").await.value, None);
    assert_eq!(cache.lookup::<String>(&group, "2").await.value, None);
    assert_eq!(cache.get_bytes("other:1").await, Some(b"three".to_vec()));
}

#[tokio::test]
async fn test_memory_cache_set_if_absent_is_atomic_for_concurrent_callers() {
    let cache = configured_cache(&cache_config("memory", 60)).await;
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
        .filter(|value| *value == SetIfAbsent::Claimed)
        .count();

    assert_eq!(inserted, 1);
    assert!(cache.get_bytes("nonce").await.is_some());
}

#[tokio::test]
async fn test_memory_cache_zero_ttl_entries_expire_immediately() {
    let cache = configured_cache(&cache_config("memory", 60)).await;

    cache.set_bytes("expired", b"value".to_vec(), Some(0)).await;
    assert_eq!(cache.get_bytes("expired").await, None);

    assert_eq!(
        cache
            .set_bytes_if_absent("zero-reservation", b"first".to_vec(), Some(0))
            .await,
        SetIfAbsent::Claimed
    );
    assert_eq!(cache.get_bytes("zero-reservation").await, None);
    assert_eq!(
        cache
            .set_bytes_if_absent("zero-reservation", b"second".to_vec(), Some(0))
            .await,
        SetIfAbsent::Claimed
    );
}

#[tokio::test]
async fn test_redis_backend_with_invalid_url_can_return_the_construction_error() {
    let Err(error) = create_cache(
        &CacheConfig {
            backend: "redis".to_string(),
            endpoint: "not a redis url".into(),
            default_ttl: 60,
        },
        CacheBackendFailurePolicy::ReturnError,
        CacheMetrics::disabled(),
    )
    .await
    else {
        panic!("explicit error policy should preserve Redis construction failure");
    };

    assert!(
        matches!(error, aster_forge_cache::CacheError::RedisClient(_)),
        "{error:?}"
    );
    assert!(!error.is_unavailable(), "{error:?}");
}

#[tokio::test]
async fn test_redis_backend_with_unreachable_url_falls_back_to_memory() {
    let cache = create_cache(
        &CacheConfig {
            backend: "redis".to_string(),
            endpoint: "redis://127.0.0.1:1".into(),
            default_ttl: 60,
        },
        CacheBackendFailurePolicy::FallbackToMemory,
        CacheMetrics::disabled(),
    )
    .await
    .expect("fallback policy starts the Redis cache on its local memory fallback");

    assert_eq!(cache.backend_name(), "redis");
    assert_eq!(cache.scope(), CacheScope::Shared);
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
    let cache = configured_cache(&CacheConfig {
        backend: "redis".to_string(),
        endpoint: format!("redis://127.0.0.1:{port}/0").into(),
        default_ttl: 60,
    })
    .await;

    assert_eq!(cache.backend_name(), "redis");
    cache.health_check().await.unwrap();

    cache.set("json", &vec!["alpha", "beta"], Some(60)).await;
    assert_eq!(
        cache.get::<Vec<String>>("json").await.unwrap(),
        vec!["alpha".to_string(), "beta".to_string()]
    );

    cache.set_bytes("bytes", b"value".to_vec(), Some(60)).await;
    assert_eq!(cache.get_bytes("bytes").await, Some(b"value".to_vec()));

    assert_eq!(
        cache
            .set_bytes_if_absent("nonce", b"first".to_vec(), Some(60))
            .await,
        SetIfAbsent::Claimed
    );
    assert_eq!(
        cache
            .set_bytes_if_absent("nonce", b"second".to_vec(), Some(60))
            .await,
        SetIfAbsent::NotClaimed
    );
    assert_eq!(cache.get_bytes("nonce").await, Some(b"first".to_vec()));

    let folders = CacheGroup::new("folder");
    for (leaf, value) in [("1", "one"), ("2", "two")] {
        let lookup = cache.lookup::<String>(&folders, leaf).await;
        assert_eq!(lookup.value, None);
        assert_eq!(
            cache.fill(lookup.fill, &value, Some(60)).await,
            FillOutcome::Stored
        );
    }
    cache
        .set_bytes("other:1", b"three".to_vec(), Some(60))
        .await;
    assert_eq!(
        cache.lookup::<String>(&folders, "1").await.value.as_deref(),
        Some("one")
    );

    cache.invalidate_group(&folders).await;
    assert_eq!(cache.lookup::<String>(&folders, "1").await.value, None);
    assert_eq!(cache.lookup::<String>(&folders, "2").await.value, None);
    assert_eq!(cache.get_bytes("other:1").await, Some(b"three".to_vec()));

    cache.delete("other:1").await;
    assert_eq!(cache.get_bytes("other:1").await, None);
}
